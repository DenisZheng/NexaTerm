//! One-shot reviewed SSH PTY channel write receipts. Local queue admission is
//! never proof of channel acceptance or remote command execution.
use crate::{macro_protocol::WriteOutcome, multi_exec::CommandText};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicU8, Ordering},
};
use tokio::sync::{mpsc, oneshot};

const PENDING: u8 = 0;
const CANCELLED: u8 = 1;
const ADMITTED: u8 = 2;

/// Exactly the three explicit Tauri-compatible control bytes. No arbitrary raw input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpecialKey {
    Interrupt,
    Suspend,
    Eof,
}
impl SpecialKey {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Interrupt => 0x03,
            Self::Suspend => 0x1a,
            Self::Eof => 0x04,
        }
    }
}
enum Payload {
    Command(CommandText),
    Special(SpecialKey),
}
impl Payload {
    fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Command(command) => command.into_bytes(),
            Self::Special(key) => vec![key.byte()],
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Stale,
    Unsupported,
    NotConnected,
    Busy,
    Closed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    /// Nonsecret identity distinguishing even equal generation/id in other panes.
    pub lane: u128,
    pub id: u64,
    pub generation: u64,
    pub outcome: WriteOutcome,
}
struct Attempt {
    lane: u128,
    id: u64,
    generation: u64,
    phase: AtomicU8,
}
impl Attempt {
    fn cancel_pending(&self) -> bool {
        self.phase
            .compare_exchange(PENDING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn claim(&self) -> bool {
        self.phase
            .compare_exchange(PENDING, ADMITTED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn unconfirmed(&self) -> WriteOutcome {
        if self.phase.load(Ordering::Acquire) == ADMITTED {
            WriteOutcome::PotentiallyWritten
        } else {
            WriteOutcome::NotAdmitted
        }
    }
    fn receipt(&self, outcome: WriteOutcome) -> Receipt {
        Receipt {
            lane: self.lane,
            id: self.id,
            generation: self.generation,
            outcome,
        }
    }
}
/// Move-only receipt owner. Slot remains occupied until both the worker job
/// and this handle have released it (even after a write completes).
pub struct Task {
    attempt: Option<Arc<Attempt>>,
    reply: Option<oneshot::Receiver<Receipt>>,
    lane: u128,
    id: u64,
    generation: u64,
}
impl Task {
    pub fn lane(&self) -> u128 {
        self.lane
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// True only if cancellation won before worker claim; an admitted write
    /// cannot be retracted. Still poll the definitive receipt.
    pub fn cancel(&self) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| attempt.cancel_pending())
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        let reply = self.reply.as_mut()?;
        let result = match reply.try_recv() {
            Ok(receipt) => receipt,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => {
                let attempt = self.attempt.as_ref().expect("pending receipt attempt");
                attempt.receipt(attempt.unconfirmed())
            }
        };
        self.reply = None;
        self.attempt = None;
        Some(result)
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel();
    }
}
struct State {
    lane: u128,
    closed: bool,
    next_id: u64,
    active: Weak<Attempt>,
}
pub(crate) struct Client {
    send: mpsc::Sender<Job>,
    state: Mutex<State>,
}
pub(crate) struct Worker {
    receive: mpsc::Receiver<Job>,
}
pub(crate) fn pair() -> (Client, Worker) {
    let (send, receive) = mpsc::channel(1);
    (
        Client {
            send,
            state: Mutex::new(State {
                lane: rand::random(),
                closed: false,
                next_id: 0,
                active: Weak::new(),
            }),
        },
        Worker { receive },
    )
}
impl Client {
    pub(crate) fn request(&self, generation: u64, command: CommandText) -> Result<Task, Admission> {
        self.request_payload(generation, Payload::Command(command))
    }
    pub(crate) fn request_special(
        &self,
        generation: u64,
        key: SpecialKey,
    ) -> Result<Task, Admission> {
        self.request_payload(generation, Payload::Special(key))
    }
    fn request_payload(&self, generation: u64, payload: Payload) -> Result<Task, Admission> {
        let mut state = self.state.lock().map_err(|_| Admission::Closed)?;
        if state.closed || self.send.is_closed() {
            return Err(Admission::Closed);
        }
        if state.active.upgrade().is_some() {
            return Err(Admission::Busy);
        }
        let id = state.next_id.checked_add(1).ok_or(Admission::Closed)?;
        let lane = state.lane;
        let attempt = Arc::new(Attempt {
            lane,
            id,
            generation,
            phase: AtomicU8::new(PENDING),
        });
        let (reply, receive) = oneshot::channel();
        let job = Job {
            attempt: attempt.clone(),
            payload: Some(payload),
            reply: Some(reply),
        };
        self.send.try_send(job).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => Admission::Busy,
            mpsc::error::TrySendError::Closed(_) => Admission::Closed,
        })?;
        state.next_id = id;
        state.active = Arc::downgrade(&attempt);
        Ok(Task {
            attempt: Some(attempt),
            reply: Some(receive),
            lane,
            id,
            generation,
        })
    }
    /// Called before the connection's own cancellation signal. Pending claim
    /// and close use the same atomic transition; no replay after closure.
    pub(crate) fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            if let Some(attempt) = state.active.upgrade() {
                attempt.cancel_pending();
            }
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}
impl Worker {
    pub(crate) async fn recv(&mut self) -> Option<Job> {
        self.receive.recv().await
    }
}
pub(crate) struct Job {
    attempt: Arc<Attempt>,
    payload: Option<Payload>,
    reply: Option<oneshot::Sender<Receipt>>,
}
impl Job {
    /// This is the sole worker-side point at which writing becomes possible.
    pub(crate) fn claim(&mut self) -> Option<Vec<u8>> {
        if !self.attempt.claim() {
            return None;
        }
        Some(self.payload.take().expect("claim once").into_bytes())
    }
    /// Only call after existing bounded SSH channel.data_bytes returns Ok.
    pub(crate) fn channel_accepted(mut self) {
        let outcome = if self.attempt.phase.load(Ordering::Acquire) == ADMITTED {
            WriteOutcome::ChannelAccepted
        } else {
            WriteOutcome::NotAdmitted
        };
        self.emit(outcome);
    }
    fn emit(&mut self, outcome: WriteOutcome) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(self.attempt.receipt(outcome));
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.emit(self.attempt.unconfirmed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn command() -> CommandText {
        CommandText::new("echo 雪", true).unwrap()
    }
    #[tokio::test]
    async fn special_key_preclaim_cancel_is_zero_bytes_and_shared_lane_is_exclusive() {
        let (client, mut worker) = pair();
        let mut task = client.request_special(9, SpecialKey::Suspend).unwrap();
        assert!(matches!(client.request(9, command()), Err(Admission::Busy)));
        assert!(task.cancel());
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_none());
        drop(job);
        assert_eq!(task.poll().unwrap().outcome, WriteOutcome::NotAdmitted);
        let mut admitted = client.request_special(9, SpecialKey::Eof).unwrap();
        let mut job = worker.recv().await.unwrap();
        assert_eq!(job.claim(), Some(vec![4]));
        assert!(!admitted.cancel());
        drop(job);
        assert_eq!(
            admitted.poll().unwrap().outcome,
            WriteOutcome::PotentiallyWritten
        );
        assert!(admitted.poll().is_none());
    }
    #[tokio::test]
    async fn cancellation_before_claim_zero_bytes_and_slot_retained_until_receipt() {
        let (client, mut worker) = pair();
        let mut task = client
            .request(7, command())
            .unwrap_or_else(|_| panic!("admit"));
        assert!(task.cancel());
        assert!(matches!(client.request(7, command()), Err(Admission::Busy)));
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_none());
        drop(job);
        assert!(matches!(client.request(7, command()), Err(Admission::Busy)));
        assert_eq!(
            task.poll(),
            Some(Receipt {
                lane: task.lane(),
                id: 1,
                generation: 7,
                outcome: WriteOutcome::NotAdmitted
            })
        );
        assert!(task.poll().is_none());
        assert!(client.request(7, command()).is_ok());
    }
    #[tokio::test]
    async fn admitted_drop_is_unknown_and_late_receipt_keeps_generation() {
        let (client, mut worker) = pair();
        let mut task = client.request(3, command()).ok().unwrap();
        let mut job = worker.recv().await.unwrap();
        assert_eq!(job.claim().unwrap(), "echo 雪\r".as_bytes());
        assert!(!task.cancel());
        drop(job);
        assert_eq!(
            task.poll(),
            Some(Receipt {
                lane: task.lane(),
                id: 1,
                generation: 3,
                outcome: WriteOutcome::PotentiallyWritten
            })
        );
        let mut next = client.request(4, command()).ok().unwrap();
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_some());
        job.channel_accepted();
        assert!(matches!(client.request(4, command()), Err(Admission::Busy)));
        assert_eq!(
            next.poll(),
            Some(Receipt {
                lane: next.lane(),
                id: 2,
                generation: 4,
                outcome: WriteOutcome::ChannelAccepted
            })
        );
    }
    #[tokio::test]
    async fn close_and_worker_drop_before_claim_are_not_admitted() {
        let (client, mut worker) = pair();
        let mut first = client.request(1, command()).ok().unwrap();
        client.close();
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_none());
        drop(job);
        assert_eq!(first.poll().unwrap().outcome, WriteOutcome::NotAdmitted);
        assert!(matches!(
            client.request(1, command()),
            Err(Admission::Closed)
        ));
        let (client, worker) = pair();
        let mut second = client.request(2, command()).ok().unwrap();
        drop(worker);
        assert_eq!(second.poll().unwrap().outcome, WriteOutcome::NotAdmitted);
    }
    #[tokio::test]
    async fn task_drop_cancels_pending_and_cannot_replay_into_new_slot() {
        let (client, mut worker) = pair();
        let task = client.request(2, command()).ok().unwrap();
        drop(task);
        assert!(matches!(client.request(2, command()), Err(Admission::Busy)));
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_none());
        drop(job);
        assert!(client.request(2, command()).is_ok());
    }
}
