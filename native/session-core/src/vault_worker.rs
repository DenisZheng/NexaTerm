//! Dedicated bounded worker for the native master vault. KDF and filesystem
//! operations never run in a UI callback. No SSH, profile or OS-key access;
//! results contain metadata/reference identities, never raw secret values.
use crate::vault::{
    MasterPassword, SecretKind, SecretMetadata, SecretRef, SecretValue, Vault, VaultError,
    VaultLease,
};
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::Duration,
};

pub enum Operation {
    Create(MasterPassword),
    Unlock(MasterPassword),
    List,
    Insert {
        kind: SecretKind,
        label: String,
        value: SecretValue,
    },
    Replace {
        reference: SecretRef,
        label: String,
        value: SecretValue,
    },
    Remove(SecretRef),
    Rekey {
        old: MasterPassword,
        new: MasterPassword,
    },
}
impl Operation {
    fn allowed(&self, status: Status) -> bool {
        match self {
            Self::Create(_) | Self::Unlock(_) => status == Status::Locked,
            _ => status == Status::Unlocked,
        }
    }
    fn mutates(&self) -> bool {
        matches!(
            self,
            Self::Create(_)
                | Self::Insert { .. }
                | Self::Replace { .. }
                | Self::Remove(_)
                | Self::Rekey { .. }
        )
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Initializing,
    Locked,
    Unlocked,
    Locking,
    Unavailable(VaultError),
    Closed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub epoch: u64,
    pub status: Status,
    pub busy: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Stale,
    Busy,
    InvalidState,
    Closed,
}
pub enum Applied {
    Created,
    Unlocked,
    Listed(Vec<SecretMetadata>),
    Inserted(SecretRef),
    Replaced(SecretRef),
    Removed,
    Rekeyed,
}
pub enum Outcome {
    Completed(Applied),
    Failed(VaultError),
    CancelledBeforeExecution,
    /// User cancelled/locked or owner retired after admission. The result is
    /// not delivered as a current UI success. A completed persistent mutation
    /// cannot be undone by cancellation; this records that fact.
    Retired {
        committed: bool,
    },
    /// Worker disappeared before a receipt; do not claim no mutation occurred.
    WorkerStopped,
}
pub struct Receipt {
    pub id: u64,
    pub epoch: u64,
    pub outcome: Outcome,
}
pub struct Task {
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    reply: Option<Receiver<Receipt>>,
}
impl Task {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
    pub fn poll(&mut self) -> Option<Receipt> {
        match self.reply.as_ref()?.try_recv() {
            Ok(receipt) => {
                self.reply = None;
                Some(receipt)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.reply = None;
                Some(Receipt {
                    id: self.id,
                    epoch: self.epoch,
                    outcome: Outcome::WorkerStopped,
                })
            }
        }
    }
}
impl Drop for Task {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Active {
    id: u64,
    epoch: u64,
    cancel: Arc<AtomicBool>,
}
struct State {
    epoch: u64,
    next_id: u64,
    status: Status,
    active: Option<Active>,
}
struct Control {
    state: Mutex<State>,
    stop: AtomicBool,
}
struct Job {
    id: u64,
    epoch: u64,
    op: Operation,
    cancel: Arc<AtomicBool>,
    reply: mpsc::Sender<Receipt>,
}
enum Message {
    Job(Job),
    Wake,
}
/// Unique owner. Drop retires all pending input and requests lock/worker
/// shutdown without blocking the render thread on KDF/IO.
pub struct VaultWorker {
    send: SyncSender<Message>,
    control: Arc<Control>,
}

impl VaultWorker {
    pub fn start(directory: PathBuf) -> io::Result<Self> {
        Self::start_inner(directory, None)
    }
    fn start_inner(
        directory: PathBuf,
        after_operation: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        let (send, receive) = mpsc::sync_channel(1);
        let control = Arc::new(Control {
            state: Mutex::new(State {
                epoch: 1,
                next_id: 0,
                status: Status::Initializing,
                active: None,
            }),
            stop: AtomicBool::new(false),
        });
        let worker = control.clone();
        thread::Builder::new()
            .name("nexaterm-native-vault".into())
            .spawn(move || run(directory, receive, worker, after_operation))?;
        Ok(Self { send, control })
    }
    pub fn snapshot(&self) -> Snapshot {
        match self.control.state.lock() {
            Ok(s) => Snapshot {
                epoch: s.epoch,
                status: s.status,
                busy: s.active.is_some(),
            },
            Err(_) => Snapshot {
                epoch: u64::MAX,
                status: Status::Closed,
                busy: false,
            },
        }
    }
    pub fn submit(&self, expected_epoch: u64, op: Operation) -> Result<Task, Admission> {
        let mut state = self.control.state.lock().map_err(|_| Admission::Closed)?;
        if self.control.stop.load(Ordering::Acquire)
            || matches!(state.status, Status::Closed | Status::Unavailable(_))
        {
            return Err(Admission::Closed);
        }
        if state.epoch != expected_epoch {
            return Err(Admission::Stale);
        }
        if state.active.is_some() {
            return Err(Admission::Busy);
        }
        if !op.allowed(state.status) {
            return Err(Admission::InvalidState);
        }
        let id = state.next_id.checked_add(1).ok_or(Admission::Closed)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply, receive) = mpsc::channel();
        let job = Job {
            id,
            epoch: expected_epoch,
            op,
            cancel: cancel.clone(),
            reply,
        };
        // State guard prevents another UI admission/lock until enqueue is
        // linearized; try_send cannot block on the worker.
        match self.send.try_send(Message::Job(job)) {
            Ok(()) => {
                state.next_id = id;
                state.active = Some(Active {
                    id,
                    epoch: expected_epoch,
                    cancel: cancel.clone(),
                });
            }
            Err(mpsc::TrySendError::Full(_)) => return Err(Admission::Busy),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                state.status = Status::Closed;
                return Err(Admission::Closed);
            }
        }
        Ok(Task {
            id,
            epoch: expected_epoch,
            cancel,
            reply: Some(receive),
        })
    }
    /// Logical revocation is immediate under the state mutex: no new review
    /// using the old epoch can be admitted. Await snapshot Locked for worker
    /// acknowledgement; an in-flight KDF cannot be forcibly interrupted.
    pub fn request_lock(&self) {
        if let Ok(mut state) = self.control.state.lock() {
            if matches!(state.status, Status::Closed | Status::Unavailable(_)) {
                return;
            }
            retire(&mut state, &self.control);
            if state.status != Status::Closed {
                state.status = Status::Locking;
            }
        }
        let _ = self.send.try_send(Message::Wake);
    }
}
impl Drop for VaultWorker {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Release);
        if let Ok(mut s) = self.control.state.lock() {
            retire(&mut s, &self.control);
            s.status = Status::Closed;
        }
        let _ = self.send.try_send(Message::Wake);
    }
}
fn retire(state: &mut State, control: &Control) {
    if let Some(active) = &state.active {
        active.cancel.store(true, Ordering::Release);
    }
    if let Some(epoch) = state.epoch.checked_add(1) {
        state.epoch = epoch;
    } else {
        // Never reuse an authorization epoch after overflow.
        state.status = Status::Closed;
        control.stop.store(true, Ordering::Release);
    }
}
fn current(state: &State, job: &Job, control: &Control) -> bool {
    !control.stop.load(Ordering::Acquire)
        && state.epoch == job.epoch
        && !job.cancel.load(Ordering::Acquire)
        && state.active.as_ref().is_some_and(|a| {
            a.id == job.id && a.epoch == job.epoch && Arc::ptr_eq(&a.cancel, &job.cancel)
        })
}
fn execute(
    vault: &Vault,
    lease: &mut Option<VaultLease>,
    op: Operation,
) -> Result<Applied, VaultError> {
    match op {
        Operation::Create(master) => {
            *lease = Some(vault.create(master)?);
            Ok(Applied::Created)
        }
        Operation::Unlock(master) => {
            *lease = Some(vault.unlock(master)?);
            Ok(Applied::Unlocked)
        }
        Operation::List => Ok(Applied::Listed(
            lease.as_ref().ok_or(VaultError::Locked)?.list()?,
        )),
        Operation::Insert { kind, label, value } => Ok(Applied::Inserted(
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .insert(kind, label, value)?,
        )),
        Operation::Replace {
            reference,
            label,
            value,
        } => Ok(Applied::Replaced(
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .replace(reference, label, value)?,
        )),
        Operation::Remove(reference) => {
            lease
                .as_ref()
                .ok_or(VaultError::Locked)?
                .remove(reference)?;
            Ok(Applied::Removed)
        }
        Operation::Rekey { old, new } => {
            lease.as_ref().ok_or(VaultError::Locked)?.rekey(old, new)?;
            *lease = None;
            Ok(Applied::Rekeyed)
        }
    }
}
fn revoke(vault: &Vault, lease: &mut Option<VaultLease>) -> Status {
    *lease = None;
    match vault.lock() {
        Ok(()) => Status::Locked,
        Err(e) => Status::Unavailable(e),
    }
}
struct WorkerExit(Arc<Control>);
impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Release);
        if let Ok(mut s) = self.0.state.lock() {
            if !matches!(s.status, Status::Unavailable(_)) {
                s.status = Status::Closed;
            }
            s.active = None;
        }
    }
}
fn run(
    directory: PathBuf,
    receive: Receiver<Message>,
    control: Arc<Control>,
    after_operation: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let _exit = WorkerExit(control.clone());
    let vault = match Vault::at(directory) {
        Ok(vault) => vault,
        Err(error) => {
            if let Ok(mut s) = control.state.lock()
                && s.status != Status::Closed
            {
                s.status = Status::Unavailable(error);
            }
            return;
        }
    };
    let mut lease = None;
    if let Ok(mut s) = control.state.lock()
        && s.status == Status::Initializing
    {
        s.status = Status::Locked;
    }
    loop {
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        // Worker acknowledges an idle lock request promptly, before accepting
        // any further operation. A busy completion handles retirement below.
        if let Ok(mut s) = control.state.lock() {
            if s.status == Status::Locking && s.active.is_none() {
                s.status = revoke(&vault, &mut lease);
            }
        } else {
            break;
        }
        let message = match receive.recv_timeout(Duration::from_millis(30)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let Message::Job(job) = message else {
            continue;
        };
        let admitted = control
            .state
            .lock()
            .is_ok_and(|s| current(&s, &job, &control));
        let mutates = job.op.mutates();
        let outcome = if !admitted {
            // No secret is passed to the vault when retired before admission.
            drop(job.op);
            Outcome::CancelledBeforeExecution
        } else {
            let result = execute(&vault, &mut lease, job.op);
            if let Some(after) = &after_operation {
                after();
            }
            match result {
                Ok(value) => Outcome::Completed(value),
                Err(error) => Outcome::Failed(error),
            }
        };
        let mut outcome = outcome;
        if let Ok(mut state) = control.state.lock() {
            let cancelled = control.stop.load(Ordering::Acquire)
                || state.epoch != job.epoch
                || job.cancel.load(Ordering::Acquire);
            let revoked_error = matches!(
                &outcome,
                Outcome::Failed(
                    VaultError::Stale
                        | VaultError::Revoked
                        | VaultError::Locked
                        | VaultError::InvalidFile
                )
            );
            let rekeyed = matches!(&outcome, Outcome::Completed(Applied::Rekeyed));
            if cancelled || revoked_error {
                let status = revoke(&vault, &mut lease);
                if state.epoch == job.epoch {
                    retire(&mut state, &control);
                }
                if !control.stop.load(Ordering::Acquire) {
                    state.status = status;
                } else {
                    state.status = Status::Closed;
                }
                if cancelled && admitted {
                    outcome = Outcome::Retired {
                        committed: mutates && matches!(outcome, Outcome::Completed(_)),
                    };
                }
            } else if rekeyed {
                retire(&mut state, &control);
                if state.status != Status::Closed {
                    state.status = Status::Locked;
                }
            } else {
                state.status = if lease.is_some() {
                    Status::Unlocked
                } else {
                    Status::Locked
                };
            }
            if state
                .active
                .as_ref()
                .is_some_and(|a| a.id == job.id && a.epoch == job.epoch)
            {
                state.active = None;
            }
            // Publish receipt under the logical state lock, so it cannot race
            // a new admission or a lock into being mistaken for a new epoch.
            let _ = job.reply.send(Receipt {
                id: job.id,
                epoch: job.epoch,
                outcome,
            });
        } else {
            break;
        }
    }
    let _ = revoke(&vault, &mut lease);
    if let Ok(mut s) = control.state.lock() {
        s.active = None;
        s.status = Status::Closed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use zeroize::Zeroizing;
    fn master(v: &str) -> MasterPassword {
        MasterPassword::new(Zeroizing::new(v.as_bytes().to_vec())).unwrap()
    }
    fn secret(v: &str) -> SecretValue {
        SecretValue::new(Zeroizing::new(v.as_bytes().to_vec())).unwrap()
    }
    fn wait_status(w: &VaultWorker, expected: Status) -> Snapshot {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let s = w.snapshot();
            if s.status == expected && !s.busy {
                return s;
            }
            assert!(Instant::now() < until, "last status {:?}", s);
            thread::sleep(Duration::from_millis(2));
        }
    }
    fn receipt(task: &mut Task) -> Receipt {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(r) = task.poll() {
                return r;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    fn one_worker_creates_lists_and_retires_without_returning_secret() {
        let dir = tempfile::tempdir().unwrap();
        let w = VaultWorker::start(dir.path().to_owned()).unwrap();
        let before = wait_status(&w, Status::Locked);
        let mut create = w
            .submit(before.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut create).outcome,
            Outcome::Completed(Applied::Created)
        ));
        let unlocked = wait_status(&w, Status::Unlocked);
        let mut add = w
            .submit(
                unlocked.epoch,
                Operation::Insert {
                    kind: SecretKind::SshPassword,
                    label: "fixture label".into(),
                    value: secret("local synthetic only"),
                },
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut add).outcome,
            Outcome::Completed(Applied::Inserted(_))
        ));
        let mut list = w.submit(unlocked.epoch, Operation::List).ok().unwrap();
        match receipt(&mut list).outcome {
            Outcome::Completed(Applied::Listed(rows)) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].label, "fixture label");
            }
            _ => panic!("metadata receipt missing"),
        }
        w.request_lock();
        assert!(matches!(
            w.submit(unlocked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        let locked = wait_status(&w, Status::Locked);
        assert!(locked.epoch > unlocked.epoch);
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::InvalidState)
        ));
        let mut wrong = w
            .submit(locked.epoch, Operation::Unlock(master("wrong")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut wrong).outcome,
            Outcome::Failed(VaultError::AuthenticationFailed)
        ));
        wait_status(&w, Status::Locked);
    }
    #[test]
    fn lock_while_kdf_operation_finishes_revokes_and_reports_committed_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let (after_tx, after_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = after_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        });
        let w = VaultWorker::start_inner(dir.path().to_owned(), Some(hook)).unwrap();
        let locked = wait_status(&w, Status::Locked);
        let mut task = w
            .submit(locked.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        after_rx.recv_timeout(Duration::from_secs(30)).unwrap(); // committed, not published
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::Busy)
        ));
        w.request_lock();
        assert!(matches!(
            w.submit(locked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        release_tx.send(()).unwrap();
        assert!(matches!(
            receipt(&mut task).outcome,
            Outcome::Retired { committed: true }
        ));
        let locked2 = wait_status(&w, Status::Locked);
        assert!(locked2.epoch > locked.epoch);
        assert!(Vault::at(dir.path().to_owned()).unwrap().exists().unwrap());
        assert!(task.poll().is_none());
    }
    #[test]
    fn rekey_revokes_old_epoch_and_requires_fresh_master_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let w = VaultWorker::start(dir.path().to_owned()).unwrap();
        let locked = wait_status(&w, Status::Locked);
        let mut create = w
            .submit(locked.epoch, Operation::Create(master("fixture-master")))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut create).outcome,
            Outcome::Completed(Applied::Created)
        ));
        let unlocked = wait_status(&w, Status::Unlocked);
        let mut rekey = w
            .submit(
                unlocked.epoch,
                Operation::Rekey {
                    old: master("fixture-master"),
                    new: master("fixture-new-master"),
                },
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut rekey).outcome,
            Outcome::Completed(Applied::Rekeyed)
        ));
        let locked = wait_status(&w, Status::Locked);
        assert!(locked.epoch > unlocked.epoch);
        assert!(matches!(
            w.submit(unlocked.epoch, Operation::List),
            Err(Admission::Stale)
        ));
        let mut fresh = w
            .submit(
                locked.epoch,
                Operation::Unlock(master("fixture-new-master")),
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut fresh).outcome,
            Outcome::Completed(Applied::Unlocked)
        ));
        wait_status(&w, Status::Unlocked);
        w.request_lock();
        wait_status(&w, Status::Locked);
    }
}
