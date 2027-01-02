//! Dedicated runtime owner for a single explicitly reviewed metadata-only
//! MCP service. No automatic startup, persistent settings, GUI or ordinary
//! token storage. The caller receives only a move-only BearerSecret after
//! requesting one exact reviewed disclosure; it must still check live UI
//! origin before making a deliberate disclosure.
use super::{
    BearerSecret, ManagedReview, PolicyError,
    bound::{BoundPresentation, BoundService, StartError, StoppedReceipt},
    deferred_monitor::{MonitorGrant, MonitorRequest, live_controller::LiveController},
};
use crate::{
    PaneSession,
    profiles::{
        SavedProfile,
        mcp_export::{LiveReviewError, ManagedCatalogReview},
    },
};
use std::{
    net::SocketAddrV4,
    sync::{
        Arc, OnceLock,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use tokio::sync::mpsc as async_mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskId(u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestId(u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Busy,
    Declined,
    WrongTask,
    WrongGeneration,
    Unavailable,
    Exhausted,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ready {
    pub endpoint: SocketAddrV4,
    pub generation: u64,
    pub deadline: Instant,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Denied {
    StaleGeneration,
    AlreadyDisclosed,
    Policy(PolicyError),
}
/// Move-only: a secret receipt may not be formatted, cloned, persisted or
/// disclosed unless the exact current user action/UI owner still authorizes it.
pub enum Event {
    Ready(Ready),
    Token {
        request: RequestId,
        ready: Ready,
        secret: BearerSecret,
    },
    Rotated {
        request: RequestId,
        ready: Ready,
    },
    Denied {
        request: RequestId,
        reason: Denied,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Requested,
    Retired,
    CatalogChanged,
    UiUnavailable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Final {
    ReviewFailed(LiveReviewError),
    StartFailed(StartError),
    CancelledBeforeReady,
    RuntimeUnavailable,
    Stopped {
        reason: StopReason,
        receipt: StoppedReceipt,
    },
    StopUnverified(StopReason),
    WorkerLost,
}
enum CommandKind {
    Copy,
    Rotate,
}
struct Command {
    request: RequestId,
    generation: u64,
    kind: CommandKind,
}
struct Active {
    id: TaskId,
    cancel: CancellationToken,
    commands: async_mpsc::Sender<Command>,
    events: Receiver<Event>,
    thread: JoinHandle<Final>,
    ready: Option<Ready>,
    pending: Option<RequestId>,
    monitor: Option<MonitorInbox>,
}

struct MonitorInbox {
    requests: async_mpsc::Receiver<MonitorRequest>,
    verifier: Arc<OnceLock<(Verifier, Option<CatalogLocker>)>>,
}

#[derive(Default)]
pub struct Worker {
    active: Option<Active>,
    next_task: u64,
    next_request: u64,
}
type Verifier = Arc<dyn Fn() -> Result<(), LiveReviewError> + Send + Sync>;
type CatalogLocker =
    Arc<dyn Fn() -> Result<crate::profiles::WriterGuard, LiveReviewError> + Send + Sync>;
type Prepared = (ManagedReview, Verifier, Option<CatalogLocker>);
type Checker = tokio::task::JoinHandle<Result<(), LiveReviewError>>;

/// Sealed one-shot request accepted by the exact current worker/task/generation.
/// No public constructor or grant installation. The default worker has no inbox.
pub struct PendingMonitor {
    request: Option<MonitorRequest>,
    verifier: Verifier,
    catalog_locker: Option<CatalogLocker>,
}
impl PendingMonitor {
    pub fn selected(&self) -> &str {
        self.request
            .as_ref()
            .expect("unconsumed monitor request")
            .selected()
    }
    /// The proof is revoke-only, never an authority to create a grant. A
    /// single immutable owner snapshot must survive until the writer retires.
    pub fn bind(
        mut self,
        pane: &PaneSession,
        row: &SavedProfile,
        proof: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Option<MonitorSession> {
        let locker = self.catalog_locker.clone()?;
        if !self.request.as_ref()?.install_scope(proof) || (self.verifier)().is_err() {
            return None;
        }
        let request = self.request.take()?;
        let live = LiveController::begin(request, pane, row)?;
        Some(MonitorSession {
            live,
            verifier: self.verifier.clone(),
            catalog_locker: locker,
        })
    }
}
impl Drop for PendingMonitor {
    fn drop(&mut self) {
        if let Some(request) = &self.request {
            request.cancellation().cancel();
        }
    }
}

/// A move-only revocation handle for the exact original request. The pane
/// may keep it across layout callbacks; dropping it cancels only that request.
pub struct MonitorRevocation(CancellationToken);
impl Drop for MonitorRevocation {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Owns the real fixed operation and the exact transport writer retirement.
/// Catalog is reverified at both human approval boundaries. The Workspace must
/// synchronously retire this request on owner loss and retain it until retired.
pub struct MonitorSession {
    live: LiveController,
    verifier: Verifier,
    catalog_locker: CatalogLocker,
}
impl MonitorSession {
    pub fn is_live(&self, pane: &PaneSession, row: &SavedProfile) -> bool {
        self.live.current(pane, row)
    }
    pub fn revocation(&self) -> MonitorRevocation {
        MonitorRevocation(self.live.cancellation())
    }
    pub fn script(&mut self, pane: &PaneSession, row: &SavedProfile) -> Option<&'static str> {
        self.live.script(pane, row)
    }
    pub fn dispatch(&mut self, confirmed: bool, pane: &PaneSession, row: &SavedProfile) -> bool {
        if (self.verifier)().is_err() {
            self.cancel();
            return false;
        }
        self.live.dispatch(confirmed, pane, row)
    }
    pub fn poll_task(&mut self, pane: &PaneSession, row: &SavedProfile) -> Option<bool> {
        self.live.poll_task(pane, row)
    }
    pub fn preview(&mut self, pane: &PaneSession, row: &SavedProfile) -> Option<&str> {
        self.live.preview(pane, row)
    }
    pub fn approve(&mut self, confirmed: bool, pane: &PaneSession, row: &SavedProfile) -> bool {
        if !confirmed {
            return self.live.approve_with_catalog(false, pane, row, None);
        }
        if !self.live.current(pane, row) {
            self.cancel();
            return false;
        }
        // Reverify the exact catalog and transfer the cooperative lock to the
        // original request's actual writer, never into metadata-only RPCs.
        let Ok(catalog_guard) = (self.catalog_locker)() else {
            self.cancel();
            return false;
        };
        self.live
            .approve_with_catalog(true, pane, row, Some(catalog_guard))
    }
    pub fn cancel(&mut self) {
        self.live.cancel();
    }
    /// Poll the retained terminal execution and writer even after the pane
    /// has closed. No substitute pane can satisfy this cancellation path.
    pub fn retire_without_owner(&mut self) -> bool {
        self.live.retire_without_owner()
    }
    pub fn retired(&mut self, pane: &PaneSession, row: &SavedProfile) -> bool {
        self.live.retired(pane, row)
    }
}

impl Worker {
    pub fn task(&self) -> Option<TaskId> {
        self.active.as_ref().map(|a| a.id)
    }

    pub fn start(
        &mut self,
        review: ManagedCatalogReview,
        confirmed: bool,
    ) -> Result<TaskId, Admission> {
        self.start_with(confirmed, move || {
            let (review, witness) = review.prepare(true)?;
            let witness = Arc::new(witness);
            let verify = witness.clone();
            Ok((
                review,
                Arc::new(move || verify.verify()),
                Some(Arc::new(move || witness.lock_for_transport())),
            ))
        })
    }

    fn start_with(
        &mut self,
        confirmed: bool,
        prepare: impl FnOnce() -> Result<Prepared, LiveReviewError> + Send + 'static,
    ) -> Result<TaskId, Admission> {
        self.start_with_monitor(confirmed, prepare, None)
    }

    // Private lane only: actual worker transports a reviewed grant, but no
    // public production constructor or caller can install one yet.
    fn start_with_monitor(
        &mut self,
        confirmed: bool,
        prepare: impl FnOnce() -> Result<Prepared, LiveReviewError> + Send + 'static,
        monitor: Option<(Arc<MonitorGrant>, async_mpsc::Receiver<MonitorRequest>)>,
    ) -> Result<TaskId, Admission> {
        if !confirmed {
            return Err(Admission::Declined);
        }
        if self.active.is_some() {
            return Err(Admission::Busy);
        }
        let next = self.next_task.checked_add(1).ok_or(Admission::Exhausted)?;
        let id = TaskId(next);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (commands, receive) = async_mpsc::channel(1);
        let (send, events) = mpsc::sync_channel(1);
        let (monitor, inbox) = match monitor {
            Some((grant, requests)) => {
                let verifier = Arc::new(OnceLock::new());
                (Some(grant), Some(MonitorInbox { requests, verifier }))
            }
            None => (None, None),
        };
        let monitor_verifier = inbox.as_ref().map(|i| i.verifier.clone());
        let thread = thread::Builder::new()
            .name("nexaterm-mcp-review".into())
            .spawn(move || {
                if worker_cancel.is_cancelled() {
                    return Final::CancelledBeforeReady;
                }
                // Synchronous catalog CAS is before bind, on this dedicated
                // thread, not on the UI or a driven listener runtime.
                let prepared = match prepare() {
                    Ok(p) => p,
                    Err(error) => return Final::ReviewFailed(error),
                };
                if worker_cancel.is_cancelled() {
                    return Final::CancelledBeforeReady;
                }
                if let Some(slot) = monitor_verifier
                    && slot.set((prepared.1.clone(), prepared.2.clone())).is_err()
                {
                    return Final::RuntimeUnavailable;
                }
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return Final::RuntimeUnavailable;
                };
                let final_receipt =
                    runtime.block_on(run(prepared, worker_cancel, receive, send, monitor));
                // The worker is not finished until its actual runtime has
                // retired, including a canceled pre-ready startup actor.
                drop(runtime);
                final_receipt
            })
            .map_err(|_| Admission::Unavailable)?;
        self.next_task = next;
        self.active = Some(Active {
            id,
            cancel,
            commands,
            events,
            thread,
            ready: None,
            pending: None,
            monitor: inbox,
        });
        Ok(id)
    }

    pub fn copy(&mut self, id: TaskId, generation: u64) -> Result<RequestId, Admission> {
        self.command(id, generation, CommandKind::Copy)
    }
    pub fn rotate(&mut self, id: TaskId, generation: u64) -> Result<RequestId, Admission> {
        self.command(id, generation, CommandKind::Rotate)
    }
    fn command(
        &mut self,
        id: TaskId,
        generation: u64,
        kind: CommandKind,
    ) -> Result<RequestId, Admission> {
        let Some(active) = self.active.as_mut().filter(|a| a.id == id) else {
            return Err(Admission::WrongTask);
        };
        if active.cancel.is_cancelled() || active.thread.is_finished() {
            return Err(Admission::Unavailable);
        }
        if active.pending.is_some() {
            return Err(Admission::Busy);
        }
        if !active.ready.is_some_and(|r| r.generation == generation) {
            return Err(Admission::WrongGeneration);
        }
        let next = self
            .next_request
            .checked_add(1)
            .ok_or(Admission::Exhausted)?;
        let request = RequestId(next);
        active
            .commands
            .try_send(Command {
                request,
                generation,
                kind,
            })
            .map_err(|_| Admission::Unavailable)?;
        self.next_request = next;
        active.pending = Some(request);
        Ok(request)
    }

    pub fn cancel(&self, id: TaskId) -> bool {
        if let Some(active) = self.active.as_ref().filter(|a| a.id == id) {
            active.cancel.cancel();
            true
        } else {
            false
        }
    }

    pub fn take_event(&mut self, id: TaskId) -> Option<Event> {
        let active = self.active.as_mut().filter(|a| a.id == id)?;
        // Terminal receipt takes precedence: never resurrect a dead or
        // locally canceled worker with its already-queued ready/token.
        if active.cancel.is_cancelled() || active.thread.is_finished() {
            return None;
        }
        let event = active.events.try_recv().ok()?;
        match &event {
            Event::Ready(ready) if active.ready.is_none() => active.ready = Some(*ready),
            Event::Token { request, ready, .. } | Event::Rotated { request, ready }
                if active.pending == Some(*request) =>
            {
                active.pending = None;
                active.ready = Some(*ready);
            }
            Event::Denied { request, .. } if active.pending == Some(*request) => {
                active.pending = None
            }
            _ => {
                active.cancel.cancel();
                return None;
            }
        }
        Some(event)
    }

    /// Move one accepted private request out of the exact worker epoch.
    /// None for every ordinary metadata worker, or if a token action is pending.
    pub fn take_monitor_request(&mut self, id: TaskId, generation: u64) -> Option<PendingMonitor> {
        let active = self.active.as_mut().filter(|a| a.id == id)?;
        if active.cancel.is_cancelled()
            || active.thread.is_finished()
            || active.pending.is_some()
            || !active
                .ready
                .is_some_and(|r| r.generation == generation && r.deadline > Instant::now())
        {
            return None;
        }
        let inbox = active.monitor.as_mut()?;
        let request = inbox.requests.try_recv().ok()?;
        let verifier = inbox.verifier.get().cloned();
        if request.generation() != generation
            || request.cancellation().is_cancelled()
            || verifier.is_none()
        {
            request.cancellation().cancel();
            return None;
        }
        let (verifier, catalog_locker) = verifier?;
        Some(PendingMonitor {
            request: Some(request),
            verifier,
            catalog_locker,
        })
    }

    /// Nonblocking: actual thread join only after is_finished. Taking the
    /// terminal receipt drops any unconsumed private token event.
    pub fn take_finished(&mut self, id: TaskId) -> Option<Final> {
        if !self
            .active
            .as_ref()
            .is_some_and(|a| a.id == id && a.thread.is_finished())
        {
            return None;
        }
        let active = self.active.take()?;
        Some(active.thread.join().unwrap_or(Final::WorkerLost))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancel.cancel();
        }
    }
}

fn ready(service: &BoundService) -> Result<Ready, PolicyError> {
    let status = service.status()?;
    if !status.authorized || !status.transport_bound {
        return Err(PolicyError::Retired);
    }
    Ok(Ready {
        endpoint: service.endpoint(),
        generation: status.generation,
        deadline: service.deadline(),
    })
}

struct CheckFailure {
    reason: StopReason,
    pending: Option<Checker>,
}

/// Never block the driven listener runtime on catalog IO. On canceled/stale
/// check stop the listener first, then join the checker before final worker
/// receipt. OS file IO itself has no promised cancellation deadline.
async fn check_current(
    service: &BoundService,
    verifier: &Verifier,
    cancel: &CancellationToken,
) -> Result<(), CheckFailure> {
    let verify = verifier.clone();
    let mut check = tokio::task::spawn_blocking(move || verify());
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(CheckFailure{reason:StopReason::Requested,pending:Some(check)}),
        _ = service.wait_retired() => Err(CheckFailure{reason:StopReason::Retired,pending:Some(check)}),
        result = &mut check => match result {
            Ok(Ok(())) => Ok(()),
            _ => Err(CheckFailure{reason:StopReason::CatalogChanged,pending:None}),
        }
    }
}

async fn finish(service: BoundService, reason: StopReason, pending: Option<Checker>) -> Final {
    let stopped = service.stop().await;
    if let Some(check) = pending {
        let _ = check.await;
    }
    match stopped {
        Ok(receipt) => Final::Stopped { reason, receipt },
        Err(_) => Final::StopUnverified(reason),
    }
}

async fn run(
    (review, verifier, _catalog_locker): Prepared,
    cancel: CancellationToken,
    mut commands: async_mpsc::Receiver<Command>,
    events: SyncSender<Event>,
    monitor: Option<Arc<MonitorGrant>>,
) -> Final {
    let started = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Final::CancelledBeforeReady,
        result = BoundService::start_worker(review,true,monitor) => result,
    };
    let (service, presentation) = match started {
        Ok(s) => s,
        Err(error) => return Final::StartFailed(error),
    };
    let mut presentation: Option<BoundPresentation> = Some(presentation);
    if let Err(failure) = check_current(&service, &verifier, &cancel).await {
        return finish(service, failure.reason, failure.pending).await;
    }
    let Ok(initial) = ready(&service) else {
        return finish(service, StopReason::Retired, None).await;
    };
    if cancel.is_cancelled() || events.try_send(Event::Ready(initial)).is_err() {
        return finish(service, StopReason::UiUnavailable, None).await;
    }
    let reason = loop {
        let cmd = tokio::select! {
            biased;
            _ = cancel.cancelled() => break StopReason::Requested,
            _ = service.wait_retired() => break StopReason::Retired,
            command = commands.recv() => match command { Some(c)=>c, None=>break StopReason::UiUnavailable },
        };
        let Ok(before) = ready(&service) else {
            break StopReason::Retired;
        };
        if cmd.generation != before.generation {
            if events
                .try_send(Event::Denied {
                    request: cmd.request,
                    reason: Denied::StaleGeneration,
                })
                .is_err()
            {
                break StopReason::UiUnavailable;
            }
            continue;
        }
        if let Err(failure) = check_current(&service, &verifier, &cancel).await {
            return finish(service, failure.reason, failure.pending).await;
        }
        if cancel.is_cancelled() {
            break StopReason::Requested;
        }
        let Ok(current) = ready(&service) else {
            break StopReason::Retired;
        };
        if current.generation != cmd.generation {
            break StopReason::Retired;
        }
        let event = match cmd.kind {
            CommandKind::Copy => match presentation.take() {
                None => Event::Denied {
                    request: cmd.request,
                    reason: Denied::AlreadyDisclosed,
                },
                Some(p) => match p.reveal(&service) {
                    Ok(secret) => Event::Token {
                        request: cmd.request,
                        ready: current,
                        secret,
                    },
                    Err(error) => Event::Denied {
                        request: cmd.request,
                        reason: Denied::Policy(error),
                    },
                },
            },
            CommandKind::Rotate => match service.rotate(cmd.generation, true) {
                Ok(p) => {
                    presentation = Some(p);
                    let Ok(rotated) = ready(&service) else {
                        break StopReason::Retired;
                    };
                    Event::Rotated {
                        request: cmd.request,
                        ready: rotated,
                    }
                }
                Err(error) => Event::Denied {
                    request: cmd.request,
                    reason: Denied::Policy(error),
                },
            },
        };
        // A queued token remains in private move-only receipt state. No
        // raw bearer disclosed by this worker; full/disconnected queue
        // cancels instead of blocking the currently driven runtime.
        if cancel.is_cancelled() || events.try_send(event).is_err() {
            break StopReason::UiUnavailable;
        }
    };
    finish(service, reason, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_protocol::{ConnectionProjection, SnapshotReview};
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        num::NonZeroU16,
        sync::{
            Condvar, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Duration,
    };
    const WAIT: Duration = Duration::from_secs(8);
    fn synthetic(port: NonZeroU16) -> ManagedReview {
        let row = ConnectionProjection::new(
            "fixture-a".into(),
            "Synthetic A".into(),
            "fixture.invalid".into(),
            22,
            "fixture".into(),
        )
        .unwrap();
        ManagedReview::new(
            port,
            "synthetic client".into(),
            SnapshotReview::new(vec![row]).unwrap(),
        )
        .unwrap()
    }
    fn port() -> NonZeroU16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        NonZeroU16::new(listener.local_addr().unwrap().port()).unwrap()
    }
    fn wait_event(w: &mut Worker, id: TaskId) -> Event {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(e) = w.take_event(id) {
                return e;
            }
            assert!(
                w.take_finished(id).is_none(),
                "worker retired before expected event"
            );
            assert!(Instant::now() < end, "event timeout");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn wait_final(w: &mut Worker, id: TaskId) -> Final {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(f) = w.take_finished(id) {
                return f;
            }
            assert!(Instant::now() < end, "join timeout");
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn fixture(verifier: Verifier) -> (Worker, TaskId, Ready) {
        for _ in 0..4 {
            let mut w = Worker::default();
            let p = port();
            let v = verifier.clone();
            let id = w
                .start_with(true, move || Ok((synthetic(p), v, None)))
                .unwrap();
            let end = Instant::now() + WAIT;
            loop {
                if let Some(e) = w.take_event(id) {
                    let Event::Ready(r) = e else {
                        panic!("unexpected starting event")
                    };
                    return (w, id, r);
                }
                if let Some(f) = w.take_finished(id) {
                    assert!(matches!(f, Final::StartFailed(StartError::BindFailed)));
                    break;
                }
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(5));
            }
        }
        panic!("fixture bind race exhausted")
    }
    fn health(r: Ready, token: &str) -> Vec<u8> {
        let mut stream = TcpStream::connect(r.endpoint).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let head = zeroize::Zeroizing::new(format!(
            "GET /health HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
            r.endpoint, token
        ));
        stream.write_all(head.as_bytes()).unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).unwrap();
        out
    }
    #[test]
    fn private_worker_monitor_lane_is_cap_one_and_rotation_retires_request() {
        let (mut worker, id, ready) = {
            let mut found = None;
            for _ in 0..4 {
                let mut worker = Worker::default();
                let p = port();
                let (grant, inbox) = MonitorGrant::fixture("fixture-a".into(), WAIT);
                let id = worker
                    .start_with_monitor(
                        true,
                        move || Ok((synthetic(p), Arc::new(|| Ok(())), None)),
                        Some((grant, inbox)),
                    )
                    .unwrap();
                let end = Instant::now() + WAIT;
                loop {
                    if let Some(Event::Ready(ready)) = worker.take_event(id) {
                        found = Some((worker, id, ready));
                        break;
                    }
                    if let Some(final_receipt) = worker.take_finished(id) {
                        assert!(matches!(
                            final_receipt,
                            Final::StartFailed(StartError::BindFailed)
                        ));
                        break;
                    }
                    assert!(Instant::now() < end);
                    thread::sleep(Duration::from_millis(5));
                }
                if found.is_some() {
                    break;
                }
            }
            found.expect("fixture bind")
        };
        worker.copy(id, ready.generation).unwrap();
        let Event::Token { secret, .. } = wait_event(&mut worker, id) else {
            panic!("missing token");
        };
        secret.disclose(|token| {
            let rpc = |session: Option<&str>, body: &[u8]| {
                let mut stream = TcpStream::connect(ready.endpoint).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let mut head = zeroize::Zeroizing::new(format!(
                    "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\n",
                    ready.endpoint, token, body.len()
                ));
                if let Some(session) = session {
                    head.push_str(&format!("MCP-Session-Id: {session}\r\n"));
                }
                head.push_str("\r\n");
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
                stream
            };
            let mut init = rpc(None, &serde_json::to_vec(&serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":crate::mcp_protocol::PROTOCOL_VERSION,
                    "capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}
                }
            })).unwrap());
            let read = |stream: &mut TcpStream| {
                let mut bytes = Vec::new();
                if let Err(error) = stream.read_to_end(&mut bytes) {
                    assert!(matches!(error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe));
                }
                bytes
            };
            let init = String::from_utf8(read(&mut init)).unwrap();
            let session = init.lines().find_map(|line| line.strip_prefix("MCP-Session-Id: ")).unwrap();
            let mut notice = rpc(Some(session), br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
            assert!(read(&mut notice).starts_with(b"HTTP/1.1 202 "));
            let mut listed = rpc(Some(session), br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#);
            assert!(!String::from_utf8_lossy(&read(&mut listed)).contains("server_monitor"));
            let mut pending = rpc(Some(session), br#"{"jsonrpc":"2.0","id":"live","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#);
            let end = Instant::now() + WAIT;
            assert!(worker.take_monitor_request(TaskId(id.0 + 1), ready.generation).is_none());
            assert!(worker.take_monitor_request(id, ready.generation + 1).is_none());
            let request = loop {
                if let Some(request) = worker.take_monitor_request(id, ready.generation) {
                    break request;
                }
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(request.selected(), "fixture-a");
            let raw = request.request.as_ref().unwrap();
            assert_eq!(raw.fixture_identity().0, ready.generation);
            assert_eq!(raw.fixture_identity().2, session);
            let cancellation = raw.cancellation();
            assert!(!cancellation.is_cancelled());
            assert!(worker.take_monitor_request(id, ready.generation).is_none());
            worker.rotate(id, ready.generation).unwrap();
            assert!(matches!(wait_event(&mut worker, id), Event::Rotated { .. }));
            let bytes = read(&mut pending);
            assert!(!String::from_utf8_lossy(&bytes).contains("hostname"));
            assert!(cancellation.is_cancelled());
            drop(request);
        }).unwrap();
        assert!(worker.cancel(id));
        assert!(matches!(wait_final(&mut worker, id), Final::Stopped { .. }));
        assert!(TcpStream::connect(ready.endpoint).is_err());
    }
    #[test]
    fn worker_exact_ready_copy_rotation_generation_and_join() {
        let (mut worker, id, first) = fixture(Arc::new(|| Ok(())));
        assert_eq!(
            worker.copy(TaskId(id.0 + 1), first.generation),
            Err(Admission::WrongTask)
        );
        assert_eq!(
            worker.copy(id, first.generation + 1),
            Err(Admission::WrongGeneration)
        );
        let copy = worker.copy(id, first.generation).unwrap();
        assert_eq!(worker.rotate(id, first.generation), Err(Admission::Busy));
        let Event::Token {
            request,
            ready,
            secret,
        } = wait_event(&mut worker, id)
        else {
            panic!("token event")
        };
        assert_eq!(request, copy);
        assert_eq!(ready, first);
        let rotate = worker.rotate(id, first.generation).unwrap();
        let Event::Rotated {
            request,
            ready: second,
        } = wait_event(&mut worker, id)
        else {
            panic!("rotate event")
        };
        assert_eq!(request, rotate);
        assert_eq!(second.endpoint, first.endpoint);
        assert_eq!(second.deadline, first.deadline);
        assert_eq!(second.generation, first.generation + 1);
        assert!(matches!(
            secret.disclose(|_| panic!("stale secret disclosed")),
            Err(PolicyError::Retired)
        ));
        let copy = worker.copy(id, second.generation).unwrap();
        let Event::Token {
            request,
            ready,
            secret,
        } = wait_event(&mut worker, id)
        else {
            panic!("token event")
        };
        assert_eq!(request, copy);
        assert_eq!(ready, second);
        secret
            .disclose(|token| {
                let bytes = health(second, token);
                assert!(
                    String::from_utf8(bytes)
                        .unwrap()
                        .contains("\"transport_bound\":true")
                );
            })
            .unwrap();
        let duplicate = worker.copy(id, second.generation).unwrap();
        assert!(
            matches!(wait_event(&mut worker,id),Event::Denied{request,reason:Denied::AlreadyDisclosed} if request==duplicate)
        );
        assert!(worker.cancel(id));
        let Final::Stopped { receipt, .. } = wait_final(&mut worker, id) else {
            panic!("joined stop receipt")
        };
        assert_eq!(receipt.endpoint(), second.endpoint);
        assert!(TcpStream::connect(second.endpoint).is_err());
    }
    #[test]
    fn stale_catalog_before_copy_retires_and_returns_no_token() {
        let fresh = Arc::new(AtomicBool::new(true));
        let flag = fresh.clone();
        let (mut worker, id, ready) = fixture(Arc::new(move || {
            if flag.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(LiveReviewError::Stale)
            }
        }));
        fresh.store(false, Ordering::Release);
        worker.copy(id, ready.generation).unwrap();
        assert!(matches!(
            wait_final(&mut worker, id),
            Final::Stopped {
                reason: StopReason::CatalogChanged,
                ..
            }
        ));
        assert!(worker.take_event(id).is_none());
        assert!(TcpStream::connect(ready.endpoint).is_err());
    }
    #[test]
    fn cancel_stops_listener_while_catalog_check_still_blocked() {
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let n = calls.clone();
        let g = gate.clone();
        let (mut worker, id, ready) = fixture(Arc::new(move || {
            if n.fetch_add(1, Ordering::AcqRel) > 0 {
                let (lock, wake) = &*g;
                let guard = lock.lock().unwrap();
                let _ = wake
                    .wait_timeout_while(guard, WAIT, |released| !*released)
                    .unwrap();
            }
            Ok(())
        }));
        worker.copy(id, ready.generation).unwrap();
        let end = Instant::now() + WAIT;
        while calls.load(Ordering::Acquire) < 2 {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(5));
        }
        worker.cancel(id);
        let end = Instant::now() + Duration::from_secs(3);
        while TcpStream::connect(ready.endpoint).is_ok() {
            assert!(
                Instant::now() < end,
                "listener stalled behind catalog check"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            worker.take_finished(id).is_none(),
            "blocking verifier unexpectedly joined"
        );
        let (lock, wake) = &*gate;
        *lock.lock().unwrap() = true;
        wake.notify_all();
        assert!(matches!(
            wait_final(&mut worker, id),
            Final::Stopped {
                reason: StopReason::Requested,
                ..
            }
        ));
        assert!(worker.take_event(id).is_none());
    }
}
