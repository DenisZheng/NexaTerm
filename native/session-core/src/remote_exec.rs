//! One bounded, independent exec channel on the live authenticated SSH
//! connection. Never use PTY keystrokes, reauthenticate, or replay a command.
use russh::{Channel, ChannelMsg, client};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

const MAX_COMMAND: usize = 16 * 1024;
pub const MAX_OUTPUT: usize = 256 * 1024;
const LIMIT: Duration = Duration::from_secs(10);
const CLOSE_LIMIT: Duration = Duration::from_millis(500);

/// The caller must present/review the intended command and exact recipient.
/// This is not a shell quoting helper or an assertion that a command is safe.
pub struct ReviewedCommand(String);
impl ReviewedCommand {
    pub fn new(text: String) -> Option<Self> {
        (!text.trim().is_empty() && text.len() <= MAX_COMMAND && !text.contains('\0'))
            .then_some(Self(text))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Admission {
    Stale,
    NotConnected,
    Busy,
    Closed,
}

#[derive(Debug, Eq, PartialEq)]
pub enum IncompleteReason {
    Cancelled,
    TimedOut,
    ChannelOpen,
    Transport,
    Protocol,
    OutputLimit,
    ExitSignal,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Real channel success acknowledgement, exit status and complete output.
    Completed {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        exit_status: u32,
    },
    Rejected,
    /// No output is treated as a complete result; never implicitly retry.
    Incomplete {
        reason: IncompleteReason,
        may_have_run: bool,
    },
}

struct Permit(Arc<AtomicBool>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Read-only owner revocation, installed at most once on a single exact
/// monitor request. A stale proof cancels its original token and never rearms.
pub(crate) struct OperationScope {
    proof: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
    cancel: CancellationToken,
}
impl OperationScope {
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self {
            proof: OnceLock::new(),
            cancel,
        }
    }
    pub(crate) fn install(&self, proof: impl Fn() -> bool + Send + Sync + 'static) -> bool {
        if self.proof.set(Box::new(proof)).is_err() {
            self.cancel.cancel();
            return false;
        }
        self.current()
    }
    pub(crate) fn installed(&self) -> bool {
        self.proof.get().is_some()
    }
    pub(crate) fn current(&self) -> bool {
        if self.proof.get().is_some_and(|proof| !proof()) {
            self.cancel.cancel();
        }
        !self.cancel.is_cancelled()
    }
}
fn scope_current(scope: Option<&OperationScope>) -> bool {
    scope.is_none_or(OperationScope::current)
}
pub(crate) async fn watch_scope(scope: Option<&OperationScope>) {
    let Some(scope) = scope else {
        std::future::pending::<()>().await;
        return;
    };
    while scope.current() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
/// Check again whenever a previously pending actual submission resumes.
async fn scoped<F: Future>(future: F, scope: Option<&OperationScope>) -> Option<F::Output> {
    tokio::pin!(future);
    std::future::poll_fn(|cx| {
        if !scope_current(scope) {
            return std::task::Poll::Ready(None);
        }
        future.as_mut().poll(cx).map(Some)
    })
    .await
}

struct Job {
    command: ReviewedCommand,
    result: oneshot::Sender<Outcome>,
    cancel: CancellationToken,
    deadline: Option<Instant>,
    scope: Option<Arc<OperationScope>>,
    may_have_run: Arc<AtomicBool>,
    _permit: Permit,
}

pub struct ExecTask {
    result: Option<oneshot::Receiver<Outcome>>,
    cancel: CancellationToken,
    may_have_run: Arc<AtomicBool>,
}

impl ExecTask {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub fn poll(&mut self) -> Option<Outcome> {
        match self.result.as_mut()?.try_recv() {
            Ok(result) => {
                self.result = None;
                Some(result)
            }
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.result = None;
                Some(Outcome::Incomplete {
                    reason: IncompleteReason::Transport,
                    may_have_run: self.may_have_run.load(Ordering::Acquire),
                })
            }
        }
    }
}
impl Drop for ExecTask {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(crate) struct Client {
    requests: mpsc::Sender<Job>,
    busy: Arc<AtomicBool>,
    stop: CancellationToken,
}
pub(crate) struct Worker {
    requests: mpsc::Receiver<Job>,
    pub(crate) stop: CancellationToken,
}

pub(crate) fn pair() -> (Client, Worker) {
    let (requests, rx) = mpsc::channel(1);
    let stop = CancellationToken::new();
    (
        Client {
            requests,
            busy: Arc::new(AtomicBool::new(false)),
            stop: stop.clone(),
        },
        Worker { requests: rx, stop },
    )
}

impl Client {
    pub(crate) fn request(&self, command: ReviewedCommand) -> Result<ExecTask, Admission> {
        self.request_inner(command, CancellationToken::new(), None, None)
    }

    // The fixed monitor path carries the original request's cancellation
    // and deadline all the way to the existing exec worker. A child token
    // lets abandoning one task cancel it without cancelling its parent.
    pub(crate) fn request_with_lease(
        &self,
        command: ReviewedCommand,
        parent: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<ExecTask, Admission> {
        self.request_inner(
            command,
            parent.child_token(),
            Some(Instant::from_std(deadline)),
            None,
        )
    }

    pub(crate) fn request_with_scope(
        &self,
        command: ReviewedCommand,
        parent: &CancellationToken,
        deadline: std::time::Instant,
        scope: Arc<OperationScope>,
    ) -> Result<ExecTask, Admission> {
        self.request_inner(
            command,
            parent.child_token(),
            Some(Instant::from_std(deadline)),
            Some(scope),
        )
    }

    fn request_inner(
        &self,
        command: ReviewedCommand,
        cancel: CancellationToken,
        deadline: Option<Instant>,
        scope: Option<Arc<OperationScope>>,
    ) -> Result<ExecTask, Admission> {
        if self.stop.is_cancelled() {
            return Err(Admission::Closed);
        }
        if !scope_current(scope.as_deref())
            || cancel.is_cancelled()
            || deadline.is_some_and(|limit| Instant::now() >= limit)
        {
            return Err(Admission::Stale);
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(Admission::Busy);
        }
        let permit = Permit(self.busy.clone());
        let (result, rx) = oneshot::channel();
        let may_have_run = Arc::new(AtomicBool::new(false));
        let task = ExecTask {
            result: Some(rx),
            cancel: cancel.clone(),
            may_have_run: may_have_run.clone(),
        };
        self.requests
            .try_send(Job {
                command,
                result,
                cancel,
                deadline,
                scope,
                may_have_run,
                _permit: permit,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => Admission::Busy,
                mpsc::error::TrySendError::Closed(_) => Admission::Closed,
            })?;
        Ok(task)
    }
    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }
}

fn incomplete(reason: IncompleteReason, may_have_run: bool) -> Outcome {
    Outcome::Incomplete {
        reason,
        may_have_run,
    }
}

impl Worker {
    pub(crate) async fn run<H: client::Handler>(mut self, ssh: &client::Handle<H>) {
        while let Some(job) = tokio::select! {
            biased;
            _ = self.stop.cancelled() => None,
            job = self.requests.recv() => job,
        } {
            self.run_one(ssh, job).await;
        }
    }

    async fn run_one<H: client::Handler>(&self, ssh: &client::Handle<H>, job: Job) {
        let Job {
            command,
            result,
            cancel,
            deadline,
            scope,
            may_have_run,
            _permit,
        } = job;
        if !scope_current(scope.as_deref())
            || cancel.is_cancelled()
            || self.stop.is_cancelled()
            || result.is_closed()
        {
            let _ = result.send(incomplete(IncompleteReason::Cancelled, false));
            return;
        }
        let now = Instant::now();
        let deadline = deadline.map_or(now + LIMIT, |limit| limit.min(now + LIMIT));
        if now >= deadline {
            let _ = result.send(incomplete(IncompleteReason::TimedOut, false));
            return;
        }
        let opening_polled = AtomicBool::new(false);
        let open = async {
            opening_polled.store(true, Ordering::Release);
            ssh.channel_open_session().await
        };
        tokio::pin!(open);
        let channel = tokio::select! {
            biased;
            _ = self.stop.cancelled() => { let _ = result.send(incomplete(IncompleteReason::Cancelled, false)); return; }
            _ = cancel.cancelled() => {
                let _ = result.send(incomplete(IncompleteReason::Cancelled, false));
                // Drain a possibly submitted channel open; hold the single
                // permit until it is closed or the entire connection stops.
                if opening_polled.load(Ordering::Acquire) { self.drain_open(open).await; }
                return;
            }
            _ = watch_scope(scope.as_deref()) => {
                let _ = result.send(incomplete(IncompleteReason::Cancelled, false));
                if opening_polled.load(Ordering::Acquire) { self.drain_open(open).await; }
                return;
            }
            _ = sleep_until(deadline) => {
                let _ = result.send(incomplete(IncompleteReason::TimedOut, false));
                if opening_polled.load(Ordering::Acquire) { self.drain_open(open).await; }
                return;
            }
            opened = &mut open => match opened {
                Ok(channel) => channel,
                Err(_) => { let _ = result.send(incomplete(IncompleteReason::ChannelOpen, false)); return; }
            }
        };
        let mut channel = channel;
        let mut closed = false;
        let outcome = if !scope_current(scope.as_deref())
            || cancel.is_cancelled()
            || self.stop.is_cancelled()
        {
            incomplete(IncompleteReason::Cancelled, false)
        } else {
            let execution = execute(
                &mut channel,
                command.0,
                &mut closed,
                &may_have_run,
                scope.as_deref(),
            );
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => incomplete(IncompleteReason::Cancelled, may_have_run.load(Ordering::Acquire)),
                _ = cancel.cancelled() => incomplete(IncompleteReason::Cancelled, may_have_run.load(Ordering::Acquire)),
                _ = watch_scope(scope.as_deref()) => incomplete(IncompleteReason::Cancelled, may_have_run.load(Ordering::Acquire)),
                _ = sleep_until(deadline) => incomplete(IncompleteReason::TimedOut, may_have_run.load(Ordering::Acquire)),
                result = execution => result,
            }
        };
        if closed || self.close_confirmed(&mut channel).await {
            drop(_permit);
            let _ = result.send(outcome);
        } else {
            // Do not admit repeated channels after an unconfirmed close. The
            // PTY and SFTP stay live; this exec lane waits for termination.
            let _ = result.send(outcome);
            self.await_close(&mut channel).await;
        }
    }

    async fn drain_open<F>(&self, open: F)
    where
        F: Future<Output = Result<Channel<client::Msg>, russh::Error>>,
    {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => {}
            opened = open => if let Ok(mut channel) = opened
                && !self.close_confirmed(&mut channel).await
            {
                self.await_close(&mut channel).await;
            }
        }
    }
    async fn close_confirmed(&self, channel: &mut Channel<client::Msg>) -> bool {
        if !matches!(timeout(CLOSE_LIMIT, channel.close()).await, Ok(Ok(()))) {
            return false;
        }
        timeout(CLOSE_LIMIT, self.await_close(channel))
            .await
            .is_ok()
    }

    async fn await_close(&self, channel: &mut Channel<client::Msg>) {
        loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return,
                message = channel.wait() => if matches!(message, Some(ChannelMsg::Close) | None) { return; }
            }
        }
    }
}

async fn execute(
    channel: &mut Channel<client::Msg>,
    command: String,
    closed: &mut bool,
    may_have_run: &AtomicBool,
    scope: Option<&OperationScope>,
) -> Outcome {
    if !scope_current(scope) {
        return incomplete(IncompleteReason::Cancelled, false);
    }
    // Only a polled exec submission may have run; uncertainty is sticky.
    may_have_run.store(true, Ordering::Release);
    match scoped(channel.exec(true, command.into_bytes()), scope).await {
        Some(Ok(())) => {}
        Some(Err(_)) => return incomplete(IncompleteReason::Transport, true),
        None => return incomplete(IncompleteReason::Cancelled, true),
    }
    let mut ack = false;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit = None;
    let mut eof = false;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) if !ack => {
                ack = true;
                // This lane sends no remote stdin.
                if channel.eof().await.is_err() {
                    return incomplete(IncompleteReason::Transport, true);
                }
            }
            Some(ChannelMsg::Failure) if !ack => return Outcome::Rejected,
            Some(ChannelMsg::Data { data }) if ack && !eof => {
                if stdout.len() + stderr.len() + data.len() > MAX_OUTPUT {
                    return incomplete(IncompleteReason::OutputLimit, true);
                }
                stdout.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) if ack && !eof => {
                if stdout.len() + stderr.len() + data.len() > MAX_OUTPUT {
                    return incomplete(IncompleteReason::OutputLimit, true);
                }
                stderr.extend_from_slice(&data);
            }
            Some(ChannelMsg::ExitStatus { exit_status }) if ack && exit.is_none() => {
                exit = Some(exit_status)
            }
            Some(ChannelMsg::ExitSignal { .. }) if ack => {
                return incomplete(IncompleteReason::ExitSignal, true);
            }
            Some(ChannelMsg::Eof) if ack && !eof => eof = true,
            Some(ChannelMsg::Close) => {
                *closed = true;
                if let Some(exit_status) = exit.filter(|_| ack) {
                    return Outcome::Completed {
                        stdout,
                        stderr,
                        exit_status,
                    };
                }
                return incomplete(IncompleteReason::Protocol, true);
            }
            Some(ChannelMsg::WindowAdjusted { .. }) => {}
            None => {
                *closed = true;
                return incomplete(IncompleteReason::Transport, true);
            }
            _ => return incomplete(IncompleteReason::Protocol, true),
        }
        if eof && let Some(exit_status) = exit {
            return Outcome::Completed {
                stdout,
                stderr,
                exit_status,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_exec_revocation_is_sticky_across_owner_aba_and_reinstall() {
        let (client, mut worker) = pair();
        let parent = CancellationToken::new();
        let scope = Arc::new(OperationScope::new(parent.clone()));
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let proof = epoch.clone();
        assert!(scope.install(move || proof.load(Ordering::Acquire) == 1));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let cmd = || ReviewedCommand::new("fixture".into()).unwrap();
        let task = client
            .request_with_scope(cmd(), &parent, deadline, scope.clone())
            .unwrap();
        epoch.fetch_add(1, Ordering::AcqRel);
        epoch.fetch_add(1, Ordering::AcqRel); // logical A→B→A, identity not reusable
        let job = worker.requests.try_recv().unwrap();
        assert!(!job.scope.as_ref().unwrap().current());
        assert!(parent.is_cancelled());
        assert!(job.cancel.is_cancelled());
        assert!(!job.may_have_run.load(Ordering::Acquire));
        assert!(!scope.install(|| true));
        assert!(!scope.current());
        drop(task);
        drop(job);
        assert!(matches!(
            client.request_with_scope(cmd(), &parent, deadline, scope),
            Err(Admission::Stale)
        ));
        assert!(worker.requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn scoped_pending_submission_rechecks_before_resumption() {
        let parent = CancellationToken::new();
        let scope = OperationScope::new(parent.clone());
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let proof = epoch.clone();
        assert!(scope.install(move || proof.load(Ordering::Acquire) == 1));
        let polls = std::cell::Cell::new(0);
        let pending_send = std::future::poll_fn(|cx| {
            polls.set(polls.get() + 1);
            cx.waker().wake_by_ref();
            std::task::Poll::Pending::<()>
        });
        let future = scoped(pending_send, Some(&scope));
        tokio::pin!(future);
        tokio::select! {
            biased;
            _ = &mut future => panic!("first submission must remain pending"),
            _ = tokio::task::yield_now() => {}
        }
        let before = polls.get();
        assert!(before > 0);
        epoch.fetch_add(1, Ordering::AcqRel);
        assert!(future.await.is_none());
        assert_eq!(polls.get(), before);
        assert!(parent.is_cancelled());
    }

    #[test]
    fn leased_exec_rejects_expired_or_revoked_and_carries_cancellation_to_queue() {
        let (client, mut worker) = pair();
        let parent = CancellationToken::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let command = || ReviewedCommand::new("fixture".into()).unwrap();
        assert!(matches!(
            client.request_with_lease(command(), &parent, std::time::Instant::now()),
            Err(Admission::Stale)
        ));
        assert!(worker.requests.try_recv().is_err());
        let task = client
            .request_with_lease(command(), &parent, deadline)
            .unwrap();
        parent.cancel();
        let job = worker.requests.try_recv().unwrap();
        assert!(job.cancel.is_cancelled());
        assert_eq!(job.deadline, Some(Instant::from_std(deadline)));
        assert!(!job.may_have_run.load(Ordering::Acquire));
        drop(task);
        drop(job);
        assert!(matches!(
            client.request_with_lease(command(), &parent, deadline),
            Err(Admission::Stale)
        ));
        assert!(worker.requests.try_recv().is_err());

        let parent = CancellationToken::new();
        let task = client
            .request_with_lease(command(), &parent, deadline)
            .unwrap();
        task.cancel();
        assert!(!parent.is_cancelled());
        let job = worker.requests.try_recv().unwrap();
        assert!(job.cancel.is_cancelled());
    }

    #[test]
    fn exec_command_limits_and_one_pending_admission() {
        assert!(ReviewedCommand::new(" ".into()).is_none());
        assert!(ReviewedCommand::new("a\0b".into()).is_none());
        assert!(ReviewedCommand::new("x".repeat(MAX_COMMAND + 1)).is_none());
        let (client, mut worker) = pair();
        let task = client
            .request(ReviewedCommand::new("fixture".into()).unwrap())
            .unwrap();
        assert!(matches!(
            client.request(ReviewedCommand::new("another".into()).unwrap()),
            Err(Admission::Busy)
        ));
        task.cancel();
        let job = worker.requests.try_recv().unwrap();
        assert!(job.cancel.is_cancelled());
        assert!(!job.may_have_run.load(Ordering::Acquire));
        drop(job);
        assert!(
            client
                .request(ReviewedCommand::new("another".into()).unwrap())
                .is_ok()
        );
    }
}
