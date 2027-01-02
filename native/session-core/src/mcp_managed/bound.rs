//! Explicit numeric-loopback bound manager. Only trusted local application
//! code can consume a reviewed grant; no auto-start, UI, default profile
//! access, external process, SSE, or SSH tool capability is implemented here.
use super::{
    BearerPresentation, BearerSecret, Gateway, ManagedReview, PolicyError, PolicyStatus,
    ServiceOwner,
};
use crate::mcp_head_experiment::{HeadCollector, HeadProgress};
use hyper::Request;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    future::Future,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const MAX_CONNECTIONS: usize = 8;
const START_TIMEOUT: Duration = Duration::from_secs(3);
const HEAD_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const STARTING: u8 = 0;
const READY: u8 = 1;
const RETIRED: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartError {
    Policy(PolicyError),
    RuntimeUnavailable,
    BindFailed,
    ReadinessFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerExit {
    Stopped,
    LeaseExpired,
    ListenerFailed,
    TaskFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopError {
    WorkerJoinFailed,
}

/// Non-forgeable receipt: the service's actual actor and all accepted socket
/// tasks joined. Worker failure can still have a verified joined receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoppedReceipt {
    endpoint: SocketAddrV4,
    exit: WorkerExit,
}
impl StoppedReceipt {
    pub fn endpoint(&self) -> SocketAddrV4 {
        self.endpoint
    }
    pub fn exit(&self) -> WorkerExit {
        self.exit
    }
}

/// Private marker created only by the bound manager after successful bind.
/// Arc identity, not any caller-provided bool/nonce, is the proof identity.
pub(super) struct TransportLife {
    endpoint: SocketAddrV4,
    phase: AtomicU8,
    stop: CancellationToken,
}
impl TransportLife {
    fn new(endpoint: SocketAddrV4) -> Self {
        Self {
            endpoint,
            phase: AtomicU8::new(STARTING),
            stop: CancellationToken::new(),
        }
    }
    pub(super) fn matches_endpoint(&self, endpoint: SocketAddrV4) -> bool {
        self.endpoint == endpoint
    }
    fn mark_ready(&self) -> bool {
        self.phase
            .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    pub(super) fn is_ready(&self) -> bool {
        self.phase.load(Ordering::Acquire) == READY && !self.stop.is_cancelled()
    }
    pub(super) fn retire(&self) {
        self.phase.store(RETIRED, Ordering::Release);
        self.stop.cancel();
    }
}

/// The unique local service handle owns policy and the actual worker. It
/// does not expose raw Gateway, ServiceOwner or a caller-set readiness flag.
pub struct BoundService {
    owner: ServiceOwner,
    gateway: Arc<Gateway>,
    life: Arc<TransportLife>,
    join: Option<JoinHandle<WorkerExit>>,
}

/// A bound token presentation is move-only and tied to exact actor/owner.
/// Even a presentation obtained during a successful start cannot disclose
/// after that listener or generation has been retired.
pub struct BoundPresentation {
    inner: BearerPresentation,
    life: Arc<TransportLife>,
}
impl BoundPresentation {
    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }
    pub fn reveal(self, service: &BoundService) -> Result<BearerSecret, PolicyError> {
        if !Arc::ptr_eq(&self.life, &service.life) {
            return Err(PolicyError::WrongOwner);
        }
        if !self.life.is_ready() {
            return Err(PolicyError::Retired);
        }
        self.inner.reveal(&service.owner)
    }
}

/// Called only in an entered Tokio I/O runtime. Dropping the pending start
/// future after bind cancels its own policy/actor; a late ready receipt never
/// releases a token. A future GUI must own a runtime and display the exact
/// reviewed endpoint/client/scope before authorizing this entry.
impl BoundService {
    pub async fn start(
        review: ManagedReview,
        explicitly_approved: bool,
    ) -> Result<(Self, BoundPresentation), StartError> {
        Self::start_worker(review, explicitly_approved, None).await
    }
    // Only a private worker lane may install a reviewed one-shot grant.
    // Public start always passes None; no public schema or GUI activation.
    pub(super) async fn start_worker(
        review: ManagedReview,
        explicitly_approved: bool,
        monitor: Option<Arc<super::deferred_monitor::MonitorGrant>>,
    ) -> Result<(Self, BoundPresentation), StartError> {
        Self::start_inner(
            review,
            explicitly_approved,
            monitor,
            #[cfg(test)]
            Hooks::default(),
        )
        .await
    }
    async fn start_inner(
        review: ManagedReview,
        explicitly_approved: bool,
        monitor: Option<Arc<super::deferred_monitor::MonitorGrant>>,
        #[cfg(test)] hooks: Hooks,
    ) -> Result<(Self, BoundPresentation), StartError> {
        if !explicitly_approved {
            return Err(StartError::Policy(PolicyError::Declined));
        }
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| StartError::RuntimeUnavailable)?;
        // Validate that this caller actually owns a Tokio time driver
        // before any bind, and cap the total start/readiness wait.
        let startup_timer = std::panic::catch_unwind(|| time::sleep(START_TIMEOUT))
            .map_err(|_| StartError::RuntimeUnavailable)?;
        let start_deadline = startup_timer.deadline();
        tokio::pin!(startup_timer);
        let endpoint = review.endpoint();
        let socket = bind_exclusive(endpoint)?;
        // from_std requires a Tokio I/O driver. A caller-supplied runtime
        // without I/O must fail closed; there is no fallback bind/runtime.
        let listener = std::panic::catch_unwind(|| TcpListener::from_std(socket))
            .map_err(|_| StartError::RuntimeUnavailable)?
            .map_err(|_| StartError::BindFailed)?;
        if listener.local_addr().ok() != Some(SocketAddr::V4(endpoint)) {
            return Err(StartError::BindFailed);
        }
        let life = Arc::new(TransportLife::new(endpoint));

        let (owner, gateway, inner) = review
            .approve_inner(true, Some(life.clone()), monitor)
            .map_err(StartError::Policy)?;
        let gateway = Arc::new(gateway);
        let (ready_tx, ready_rx) = oneshot::channel();
        // Guard is constructed before spawn; even if scheduler drops the
        // task before its first poll, the policy becomes retired.
        let guard = ActorGuard {
            gateway: gateway.clone(),
            life: life.clone(),
        };
        let join = runtime.spawn(run_listener(
            listener,
            guard,
            ready_tx,
            #[cfg(test)]
            hooks,
        ));
        let service = Self {
            owner,
            gateway,
            life: life.clone(),
            join: Some(join),
        };
        // On cancellation here, the local service drops and revokes. The
        // actor must own the listener before the one-shot readiness receipt.
        let ready_received = tokio::select! {
            biased;
            _ = &mut startup_timer => false,
            result = ready_rx => result.is_ok(),
        };
        if !ready_received
            || Instant::now() >= start_deadline
            || !service.life.is_ready()
            || !service
                .gateway
                .status()
                .is_ok_and(|s| s.authorized && s.transport_bound)
        {
            // The local service destructor immediately retires it. A start
            // error does not falsely report a joined receipt.
            return Err(StartError::ReadinessFailed);
        }
        Ok((service, BoundPresentation { inner, life }))
    }

    pub fn endpoint(&self) -> SocketAddrV4 {
        self.owner.endpoint()
    }
    pub fn intended_client(&self) -> &str {
        self.owner.intended_client()
    }
    pub fn status(&self) -> Result<PolicyStatus, PolicyError> {
        self.gateway.status()
    }
    /// Exact fixed lease, not extended by token rotation.
    pub fn deadline(&self) -> std::time::Instant {
        self.gateway.deadline()
    }
    /// Observe retirement without exposing a cancellation capability.
    pub async fn wait_retired(&self) {
        self.life.stop.cancelled().await;
    }

    pub fn rotate(
        &self,
        expected_generation: u64,
        explicitly_approved: bool,
    ) -> Result<BoundPresentation, PolicyError> {
        if !self.life.is_ready() {
            return Err(PolicyError::Retired);
        }
        let inner = self
            .owner
            .rotate(expected_generation, explicitly_approved)?;
        Ok(BoundPresentation {
            inner,
            life: self.life.clone(),
        })
    }

    /// Immediate revoke followed by actual asynchronous join. This must
    /// not run as a blocking GUI destructor. A dropped stop future makes
    /// no joined claim; Drop has already revoked the authority.
    pub async fn stop(mut self) -> Result<StoppedReceipt, StopError> {
        self.owner.stop();
        let join = self.join.take().ok_or(StopError::WorkerJoinFailed)?;
        let exit = join.await.map_err(|_| StopError::WorkerJoinFailed)?;
        Ok(StoppedReceipt {
            endpoint: self.endpoint(),
            exit,
        })
    }
}
impl Drop for BoundService {
    fn drop(&mut self) {
        self.owner.stop();
        // The actor observes the separate lifetime cancellation, closes
        // its listener, cancels and joins all child sockets. A destructor
        // does not promise a join receipt; explicit stop() awaits it.
    }
}

fn bind_exclusive(endpoint: SocketAddrV4) -> Result<std::net::TcpListener, StartError> {
    if endpoint.ip() != &Ipv4Addr::LOCALHOST || endpoint.port() == 0 {
        return Err(StartError::BindFailed);
    }
    let bind = || -> std::io::Result<std::net::TcpListener> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        // Windows permits conflicting SO_REUSEADDR binds unless this is
        // explicitly set before bind. No reuse address/port on Unix.
        #[cfg(windows)]
        {
            socket.set_exclusive_address(true)?;
            if !socket.exclusive_address()? {
                return Err(std::io::Error::other("exclusive bind unavailable"));
            }
        }
        socket.bind(&SocketAddr::V4(endpoint).into())?;
        socket.listen(MAX_CONNECTIONS as i32)?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    };
    let listener = bind().map_err(|_| StartError::BindFailed)?;
    if listener.local_addr().ok() != Some(SocketAddr::V4(endpoint)) {
        return Err(StartError::BindFailed);
    }
    Ok(listener)
}

/// Actor-owned readiness guard. Unexpected task loss/panic also retires
/// the bound policy immediately, independent of the local handle's Drop.
struct ActorGuard {
    gateway: Arc<Gateway>,
    life: Arc<TransportLife>,
}
impl Drop for ActorGuard {
    fn drop(&mut self) {
        self.life.retire();
        self.gateway.control.active.store(false, Ordering::Release);
        let mut state = self
            .gateway
            .control
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.retire();
    }
}

fn capture_bound_socket(
    gateway: &Gateway,
    life: &Arc<TransportLife>,
    socket: &TcpStream,
) -> Result<super::ConnectionEpoch, PolicyError> {
    if socket.local_addr().ok() != Some(SocketAddr::V4(life.endpoint)) {
        return Err(PolicyError::WrongOwner);
    }
    let peer = socket.peer_addr().map_err(|_| PolicyError::WrongPeer)?;
    gateway.capture_peer_inner(peer, Some(life.clone()))
}

async fn bounded<T>(
    lifetime: &CancellationToken,
    generation: &CancellationToken,
    deadline: Instant,
    work: impl Future<Output = Option<T>>,
) -> Option<T> {
    if Instant::now() >= deadline || lifetime.is_cancelled() || generation.is_cancelled() {
        return None;
    }
    let result = tokio::select! {
        biased;
        _ = lifetime.cancelled() => None,
        _ = generation.cancelled() => None,
        result = time::timeout_at(deadline, work) => result.ok().flatten(),
    };
    if Instant::now() >= deadline || lifetime.is_cancelled() || generation.is_cancelled() {
        return None;
    }
    result
}

async fn read_head(stream: &mut TcpStream, endpoint: SocketAddrV4) -> Option<Request<()>> {
    let mut collector = HeadCollector::new(endpoint).ok()?;
    loop {
        match collector.push_byte(stream.read_u8().await.ok()?).ok()? {
            HeadProgress::Pending => (),
            HeadProgress::Complete => return Some(collector.finish().ok()?.into_request()),
        }
    }
}

/// Read-only guard before every actual socket write/flush/shutdown poll,
/// including resumptions after backpressure. Accepted bytes cannot be recalled.
struct ScopedWriter<'a> {
    stream: &'a mut TcpStream,
    reply: &'a super::AuthorizedReply,
}
impl AsyncWrite for ScopedWriter<'_> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if !this.reply.monitor_scope_current() {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        std::pin::Pin::new(&mut *this.stream).poll_write(cx, bytes)
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.reply.monitor_scope_current() {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        std::pin::Pin::new(&mut *this.stream).poll_flush(cx)
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.reply.monitor_scope_current() {
            return std::task::Poll::Ready(Err(std::io::ErrorKind::PermissionDenied.into()));
        }
        std::pin::Pin::new(&mut *this.stream).poll_shutdown(cx)
    }
}

async fn write_current(
    stream: &mut TcpStream,
    reply: super::AuthorizedReply,
    life: &TransportLife,
    #[cfg(test)] hooks: &Hooks,
) -> Option<()> {
    let written = tokio::select! {
        biased;
        _ = reply.wait_monitor_scope_revoked() => None,
        written = write_current_guarded(stream, &reply, life, #[cfg(test)] hooks) => written,
    };
    drop(reply); // exact writer retirement releases its catalog guard
    written
}

async fn write_current_guarded(
    stream: &mut TcpStream,
    reply: &super::AuthorizedReply,
    life: &TransportLife,
    #[cfg(test)] hooks: &Hooks,
) -> Option<()> {
    let mut stream = ScopedWriter { stream, reply };
    let generation = reply.cancellation();
    let writer_limit = Instant::now() + WRITE_TIMEOUT;
    let deadline = reply
        .response_deadline()
        .map(Instant::from_std)
        .map_or(writer_limit, |operation| operation.min(writer_limit));
    let status = reply.status();
    let mut head = Zeroizing::new(format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nCache-Control: {}\r\nContent-Length: {}\r\n",
        status.as_u16(),
        status.canonical_reason()?,
        reply.read_only_cache_control(),
        reply.body().ok()?.len(),
    ));
    if let Some(content_type) = reply.content_type() {
        head.push_str("Content-Type: ");
        head.push_str(content_type);
        head.push_str("\r\n");
    }
    if let Some(session) = reply.session_id().ok()? {
        head.push_str("MCP-Session-Id: ");
        head.push_str(session);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    bounded(&life.stop, &generation, deadline, async {
        stream.write_all(head.as_bytes()).await.ok()
    })
    .await?;
    #[cfg(test)]
    if let Some(gate) = if reply.response_deadline().is_some() {
        hooks.deferred_writer.as_ref().or(hooks.writer.as_ref())
    } else {
        hooks.writer.as_ref()
    } {
        bounded(&life.stop, &generation, deadline, async {
            gate.pause().await;
            Some(())
        })
        .await?;
    }
    let body = reply.body().ok()?;
    bounded(&life.stop, &generation, deadline, async {
        stream.write_all(body).await.ok()?;
        stream.flush().await.ok()?;
        stream.shutdown().await.ok()
    })
    .await?;
    Some(())
}

async fn connection(
    mut stream: TcpStream,
    epoch: super::ConnectionEpoch,
    gateway: Arc<Gateway>,
    life: Arc<TransportLife>,
    head_deadline: Instant,
    #[cfg(test)] hooks: Hooks,
) -> Option<()> {
    let generation = epoch.cancellation();
    let request = bounded(
        &life.stop,
        &generation,
        head_deadline,
        read_head(&mut stream, life.endpoint),
    )
    .await?;
    let permit = gateway.admit(epoch, &request).ok()?;
    drop(request);
    let len = permit.expected_body_len();
    let cancel = permit.cancellation();
    let mut body = Zeroizing::new(vec![0; len]);
    if len != 0 {
        bounded(
            &life.stop,
            &cancel,
            Instant::from_std(permit.deadline()),
            async { stream.read_exact(&mut body).await.ok() },
        )
        .await?;
    }
    let prepared = gateway.finish_bound(permit, &body).ok()?;
    drop(body);
    let prepared = match prepared {
        super::BoundFinish::Immediate(reply) => reply,
        super::BoundFinish::Deferred(deferred) => {
            let deadline = Instant::from_std(deferred.deadline());
            let cancel = deferred.cancellation();
            // This strict one-request transport does not support a second
            // request, nor can it distinguish a useful read-side half-close
            // from abandonment. A byte or EOF while awaiting a decision
            // cancels this request; no later request is parsed.
            tokio::select! {
                biased;
                _ = stream.read_u8() => { cancel.cancel(); return None; },
                reply = bounded(&life.stop,&cancel,deadline,async {
                    deferred.finish(&gateway).await.ok()
                }) => reply?,
            }
        }
    };
    let reply = prepared.authorize_write(&gateway).ok()?;
    write_current(
        &mut stream,
        reply,
        &life,
        #[cfg(test)]
        &hooks,
    )
    .await
}

async fn run_listener(
    listener: TcpListener,
    guard: ActorGuard,
    ready: oneshot::Sender<()>,
    #[cfg(test)] hooks: Hooks,
) -> WorkerExit {
    let life = &guard.life;
    let gateway = &guard.gateway;
    let lease = Instant::from_std(gateway.deadline());
    #[cfg(test)]
    let lease = hooks
        .short_lease
        .map_or(lease, |d| lease.min(Instant::now() + d));
    // Construct the absolute lease timer before claiming readiness; a
    // Tokio runtime without its time driver must never disclose a token.
    let lease_timer = time::sleep_until(lease);
    tokio::pin!(lease_timer);
    #[cfg(test)]
    if let Some(gate) = &hooks.start {
        tokio::select! {
            biased;
            _ = life.stop.cancelled() => return WorkerExit::Stopped,
            _ = &mut lease_timer => return WorkerExit::LeaseExpired,
            _ = gate.pause() => (),
        }
    }
    if listener.local_addr().ok() != Some(SocketAddr::V4(life.endpoint))
        || Instant::now() >= lease
        || !life.mark_ready()
        || ready.send(()).is_err()
    {
        return WorkerExit::Stopped;
    }
    let mut tasks = JoinSet::new();
    let mut exit = loop {
        tokio::select! {
            biased;
            _ = life.stop.cancelled() => break WorkerExit::Stopped,
            _ = &mut lease_timer => break WorkerExit::LeaseExpired,
            done = tasks.join_next(), if !tasks.is_empty() => {
                if !done.is_some_and(|x| x.is_ok()) { break WorkerExit::TaskFailed; }
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { break WorkerExit::ListenerFailed; };
                if tasks.len() >= MAX_CONNECTIONS { continue; }
                let Ok(epoch) = capture_bound_socket(gateway, life, &stream) else { continue; };
                let deadline = Instant::now() + HEAD_TIMEOUT;
                #[cfg(test)]
                if let Some(seen) = &hooks.accepted { seen.fetch_add(1, Ordering::Release); }
                tasks.spawn(connection(stream, epoch, gateway.clone(), life.clone(), deadline, #[cfg(test)] hooks.clone()));
            }
        }
    };
    // Set readiness false before releasing socket/child tasks; an old
    // presentation or policy operation cannot survive this boundary.
    life.retire();
    drop(listener);
    while let Some(done) = tasks.join_next().await {
        if done.is_err() {
            exit = WorkerExit::TaskFailed;
        }
    }
    exit
}

#[cfg(test)]
#[derive(Clone, Default)]
struct Hooks {
    start: Option<Arc<Pause>>,
    writer: Option<Arc<Pause>>,
    deferred_writer: Option<Arc<Pause>>,
    accepted: Option<Arc<std::sync::atomic::AtomicUsize>>,
    short_lease: Option<Duration>,
    monitor: Option<Arc<super::deferred_monitor::MonitorGrant>>,
}

#[cfg(test)]
#[derive(Default)]
struct Pause {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[cfg(test)]
impl Pause {
    async fn pause(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_protocol::{ConnectionProjection, SnapshotReview};
    use std::{io::ErrorKind, num::NonZeroU16, sync::atomic::AtomicUsize};

    const TEST_TIMEOUT: Duration = Duration::from_secs(8);

    fn review(endpoint: SocketAddrV4) -> ManagedReview {
        ManagedReview::new(
            NonZeroU16::new(endpoint.port()).unwrap(),
            "synthetic fixture client".into(),
            SnapshotReview::new(vec![
                ConnectionProjection::new(
                    "fixture-a".into(),
                    "Synthetic A".into(),
                    "fixture.invalid".into(),
                    22,
                    "fixture".into(),
                )
                .unwrap()
                .with_organizer("Synthetic Group".into(), true)
                .unwrap(),
            ])
            .unwrap(),
        )
        .unwrap()
    }

    fn pick_endpoint() -> SocketAddrV4 {
        let socket = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(endpoint) = socket.local_addr().unwrap() else {
            panic!("non IPv4 fixture")
        };
        endpoint
    }

    async fn fixture(hooks: Hooks) -> (BoundService, BoundPresentation) {
        // Only choose another synthetic fixture port if another parallel
        // test won the tiny release/bind gap. Production start never retries.
        for _ in 0..4 {
            let endpoint = pick_endpoint();
            match BoundService::start_inner(
                review(endpoint),
                true,
                hooks.monitor.clone(),
                hooks.clone(),
            )
            .await
            {
                Ok(service) => return service,
                Err(StartError::BindFailed) => continue,
                Err(error) => panic!("fixture startup failed: {error:?}"),
            }
        }
        panic!("could not reserve synthetic fixture port")
    }

    async fn paused_start(
        gate: Arc<Pause>,
    ) -> (
        SocketAddrV4,
        JoinHandle<Result<(BoundService, BoundPresentation), StartError>>,
    ) {
        for _ in 0..4 {
            let endpoint = pick_endpoint();
            let hooks = Hooks {
                start: Some(gate.clone()),
                ..Hooks::default()
            };
            let mut start = tokio::spawn(BoundService::start_inner(
                review(endpoint),
                true,
                hooks.monitor.clone(),
                hooks,
            ));
            tokio::select! {
                biased;
                _ = gate.entered.notified() => return (endpoint, start),
                result = &mut start => match result {
                    Ok(Err(StartError::BindFailed)) => continue,
                    _ => panic!("synthetic startup failed before pause"),
                },
                _ = time::sleep(TEST_TIMEOUT) => {
                    start.abort();
                    panic!("synthetic startup pause not reached");
                }
            }
        }
        panic!("synthetic port selection race exhausted")
    }

    fn disclose(p: BoundPresentation, service: &BoundService) -> Zeroizing<String> {
        p.reveal(service)
            .unwrap()
            .disclose(|token| Zeroizing::new(token.to_owned()))
            .unwrap()
    }

    fn head(
        service: &BoundService,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        extra: &str,
    ) -> Zeroizing<String> {
        let mut h = Zeroizing::new(format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n",
            service.endpoint()
        ));
        if let Some(token) = bearer {
            h.push_str("Authorization: Bearer ");
            h.push_str(token);
            h.push_str("\r\n");
        }
        h.push_str(extra);
        h.push_str("\r\n");
        h
    }

    async fn connect(endpoint: SocketAddrV4) -> TcpStream {
        time::timeout(TEST_TIMEOUT, TcpStream::connect(endpoint))
            .await
            .unwrap()
            .unwrap()
    }

    async fn read_closed(stream: &mut TcpStream) -> Vec<u8> {
        let mut out = Vec::new();
        let result = time::timeout(TEST_TIMEOUT, stream.read_to_end(&mut out))
            .await
            .unwrap();
        if let Err(error) = result {
            assert!(matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
            ));
        }
        out
    }

    async fn send(endpoint: SocketAddrV4, request: &[u8]) -> Vec<u8> {
        let mut stream = connect(endpoint).await;
        stream.write_all(request).await.unwrap();
        read_closed(&mut stream).await
    }

    fn response(bytes: &[u8]) -> (&str, &[u8]) {
        let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&bytes[..end]).unwrap();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert_eq!(length, bytes.len() - end);
        assert!(head.contains("Connection: close\r\n"));
        assert!(head.contains("Cache-Control: no-store\r\n"));
        (head, &bytes[end..])
    }

    fn rpc_packet(
        service: &BoundService,
        token: &str,
        session: Option<&str>,
        body: &[u8],
    ) -> Zeroizing<Vec<u8>> {
        let mut extra = format!(
            "Content-Length: {}\r\nContent-Type: application/json\r\n",
            body.len()
        );
        if let Some(id) = session {
            extra.push_str(&format!("MCP-Session-Id: {id}\r\n"));
        }
        let mut bytes = Zeroizing::new(
            head(service, "POST", "/mcp", Some(token), &extra)
                .as_bytes()
                .to_vec(),
        );
        bytes.extend_from_slice(body);
        bytes
    }
    async fn init_rpc(service: &BoundService, token: &str) -> String {
        let init=serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":crate::mcp_protocol::PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}
        }})).unwrap();
        let bytes = send(service.endpoint(), &rpc_packet(service, token, None, &init)).await;
        let (h, _) = response(&bytes);
        let id = h
            .lines()
            .find_map(|line| line.strip_prefix("MCP-Session-Id: "))
            .unwrap()
            .to_owned();
        let notice = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let bytes = send(
            service.endpoint(),
            &rpc_packet(service, token, Some(&id), notice),
        )
        .await;
        assert!(response(&bytes).0.starts_with("HTTP/1.1 202 "));
        id
    }
    fn synthetic_monitor() -> crate::remote_monitor::mcp_probe::ApprovedSnapshot {
        use crate::{remote_exec::Outcome, remote_monitor::mcp_probe::ProbeReview};
        let (_, pending) = ProbeReview::new().approve(true).unwrap();
        let result=pending.finish(Outcome::Completed{
            stdout:b"MXBEGIN\thost\nhostname\tsynthetic-host\nuptime\t123\nMXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMXEND\tmeminfo\nMXBEGIN\tdf\nMXDFSTATUS\t1\nMXEND\tdf\n".to_vec(),
            stderr:vec![],exit_status:0
        }).unwrap();
        result.approve(true).unwrap()
    }
    const MONITOR_CALL:&[u8]=br#"{"jsonrpc":"2.0","id":"monitor-1","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#;
    async fn wait_not_busy(service: &BoundService) {
        time::timeout(TEST_TIMEOUT, async {
            while service.status().unwrap().busy {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_counter(counter: &AtomicUsize, n: usize) {
        time::timeout(TEST_TIMEOUT, async {
            while counter.load(Ordering::Acquire) < n {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn wait_closed(endpoint: SocketAddrV4) {
        time::timeout(TEST_TIMEOUT, async {
            loop {
                if TcpStream::connect(endpoint).await.is_err() {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    // Only for listener with no accepted connections; TCP TIME_WAIT may
    // legitimately delay rebinding a port where a real connection closed.
    async fn wait_rebind(endpoint: SocketAddrV4) {
        time::timeout(TEST_TIMEOUT, async {
            loop {
                if let Ok(listener) = bind_exclusive(endpoint) {
                    drop(listener);
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn explicit_decline_and_exact_bind_conflict_never_return_bearer() {
        let occupied = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(endpoint) = occupied.local_addr().unwrap() else {
            panic!("non IPv4")
        };
        assert!(matches!(
            BoundService::start(review(endpoint), false).await,
            Err(StartError::Policy(PolicyError::Declined))
        ));
        assert!(matches!(
            BoundService::start(review(endpoint), true).await,
            Err(StartError::BindFailed)
        ));
        assert_eq!(occupied.local_addr().unwrap(), SocketAddr::V4(endpoint));
    }

    #[tokio::test]
    async fn public_start_bound_health_exact_host_auth_and_join() {
        let endpoint = pick_endpoint();
        let (service, presentation) = match BoundService::start(review(endpoint), true).await {
            Ok(s) => s,
            Err(StartError::BindFailed) => fixture(Hooks::default()).await,
            Err(e) => panic!("{e:?}"),
        };
        let endpoint = service.endpoint();
        assert!(service.status().unwrap().transport_bound);
        assert!(matches!(
            service
                .gateway
                .capture_peer(SocketAddr::from(([127, 0, 0, 1], 40000))),
            Err(PolicyError::WrongOwner)
        ));
        // A competing socket must not bind the same endpoint, including
        // Windows SO_REUSEADDR attempts.
        let competing = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        competing.set_reuse_address(true).unwrap();
        assert!(competing.bind(&SocketAddr::V4(endpoint).into()).is_err());

        let token = disclose(presentation, &service);
        let unauth = head(&service, "GET", "/health", None, "");
        assert!(send(endpoint, unauth.as_bytes()).await.is_empty());
        let wrong_host = Zeroizing::new(format!(
            "GET /health HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {}\r\n\r\n",
            endpoint.port(),
            token.as_str()
        ));
        assert!(send(endpoint, wrong_host.as_bytes()).await.is_empty());
        let origin = head(
            &service,
            "GET",
            "/health",
            Some(&token),
            "Origin: http://127.0.0.1\r\n",
        );
        assert!(send(endpoint, origin.as_bytes()).await.is_empty());
        let raw = head(
            &service,
            "GET",
            "/health",
            Some(&token),
            "Connection: keep-alive\r\n",
        );
        let mut pipelined = Zeroizing::new(raw.as_bytes().to_vec());
        pipelined.extend_from_slice(raw.as_bytes());
        let actual = send(endpoint, &pipelined).await;
        let (response_head, body) = response(&actual);
        assert!(response_head.starts_with("HTTP/1.1 200 "));
        let json: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(json["transport_bound"], true);
        assert_eq!(json["generation"], 1);
        assert_eq!(
            service.stop().await.unwrap(),
            StoppedReceipt {
                endpoint,
                exit: WorkerExit::Stopped
            }
        );
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn bound_presentations_cannot_cross_owner_or_survive_rotation_and_drop() {
        let (a, a_p) = fixture(Hooks::default()).await;
        let (b, b_p) = fixture(Hooks::default()).await;
        assert!(matches!(a_p.reveal(&b), Err(PolicyError::WrongOwner)));
        let secret = b_p.reveal(&b).unwrap();
        let newer = b.rotate(1, true).unwrap();
        assert!(matches!(
            secret.disclose(|_| panic!("old secret disclosed")),
            Err(PolicyError::Retired)
        ));
        let token = disclose(newer, &b);
        let raw = head(&b, "GET", "/health", Some(&token), "");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                response(&send(b.endpoint(), raw.as_bytes()).await).1
            )
            .unwrap()["generation"],
            2
        );
        let held = a.rotate(1, true).unwrap();
        let endpoint = a.endpoint();
        let mut idle = connect(endpoint).await;
        drop(a);
        assert!(read_closed(&mut idle).await.is_empty());
        // An unrelated owner cannot authorize the old presentation.
        let (replacement, _) = fixture(Hooks::default()).await;
        assert!(matches!(
            held.reveal(&replacement),
            Err(PolicyError::WrongOwner)
        ));
        wait_closed(endpoint).await;
        replacement.stop().await.unwrap();
        b.stop().await.unwrap();
    }

    #[tokio::test]
    async fn pending_start_cancel_revokes_late_ready_and_releases_socket() {
        let gate = Arc::new(Pause::default());
        let (endpoint, start) = paused_start(gate.clone()).await;
        let mut idle = connect(endpoint).await;
        start.abort();
        match start.await {
            Err(e) => assert!(e.is_cancelled()),
            Ok(_) => panic!("cancelled start returned a token"),
        }
        gate.release.notify_one();
        assert!(read_closed(&mut idle).await.is_empty());
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn real_old_accepted_socket_and_partial_body_do_not_cross_rotation() {
        let seen = Arc::new(AtomicUsize::new(0));
        let (service, presentation) = fixture(Hooks {
            accepted: Some(seen.clone()),
            ..Hooks::default()
        })
        .await;
        let old = disclose(presentation, &service);
        let mut held = connect(service.endpoint()).await;
        held.write_all(b"G").await.unwrap();
        wait_counter(&seen, 1).await;
        let mut short_body = connect(service.endpoint()).await;
        let header = head(
            &service,
            "POST",
            "/mcp",
            Some(&old),
            "Content-Length: 100\r\nContent-Type: application/json\r\n",
        );
        short_body.write_all(header.as_bytes()).await.unwrap();
        short_body.write_all(b"{").await.unwrap();
        time::timeout(TEST_TIMEOUT, async {
            while !service.status().unwrap().busy {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let new = disclose(service.rotate(1, true).unwrap(), &service);
        let current = head(&service, "GET", "/health", Some(&new), "");
        let _ = held.write_all(&current.as_bytes()[1..]).await;
        assert!(read_closed(&mut held).await.is_empty());
        assert!(read_closed(&mut short_body).await.is_empty());
        assert!(!service.status().unwrap().session_present);
        let stale = head(&service, "GET", "/health", Some(&old), "");
        assert!(send(service.endpoint(), stale.as_bytes()).await.is_empty());
        let bytes = send(service.endpoint(), current.as_bytes()).await;
        let json: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
        assert_eq!(json["generation"], 2);
        assert_eq!(json["transport_bound"], true);
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn actual_bound_stop_joins_partial_writer() {
        let gate = Arc::new(Pause::default());
        let (service, presentation) = fixture(Hooks {
            writer: Some(gate.clone()),
            ..Hooks::default()
        })
        .await;
        let endpoint = service.endpoint();
        let token = disclose(presentation, &service);
        let raw = head(&service, "GET", "/health", Some(&token), "");
        let mut writer = connect(endpoint).await;
        writer.write_all(raw.as_bytes()).await.unwrap();
        time::timeout(TEST_TIMEOUT, gate.entered.notified())
            .await
            .unwrap();
        assert!(service.status().unwrap().busy);
        assert!(send(endpoint, raw.as_bytes()).await.is_empty());
        let receipt = service.stop().await.unwrap();
        assert_eq!(receipt.exit(), WorkerExit::Stopped);
        let bytes = read_closed(&mut writer).await;
        assert!(bytes.starts_with(b"HTTP/1.1 200 "));
        assert!(bytes.ends_with(b"\r\n\r\n"));
        assert!(
            !std::str::from_utf8(&bytes)
                .unwrap()
                .contains("transport_bound")
        );
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn lease_timer_retires_listener_without_poll_or_disclosure() {
        // Shorten only the test actor's deadline, not the actual policy
        // grant lifetime. Proves the real deadline branch owns shutdown.
        let (service, presentation) = fixture(Hooks {
            short_lease: Some(Duration::from_secs(2)),
            ..Hooks::default()
        })
        .await;
        let endpoint = service.endpoint();
        let secret = presentation.reveal(&service).unwrap();
        let mut idle = connect(endpoint).await;
        assert!(read_closed(&mut idle).await.is_empty());
        time::timeout(TEST_TIMEOUT, async {
            while service.status().unwrap().transport_bound {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            secret.disclose(|_| panic!("expired listener secret disclosed")),
            Err(PolicyError::Retired)
        ));
        let receipt = service.stop().await.unwrap();
        assert_eq!(receipt.exit(), WorkerExit::LeaseExpired);
        wait_closed(endpoint).await;
    }
    #[tokio::test]
    async fn stopped_idle_listener_rebinds_exact_port_and_old_owner_cannot_reveal() {
        let (service, presentation) = fixture(Hooks::default()).await;
        let endpoint = service.endpoint();
        assert_eq!(service.stop().await.unwrap().endpoint(), endpoint);
        wait_rebind(endpoint).await;
        let (replacement, fresh) = BoundService::start(review(endpoint), true).await.unwrap();
        assert_eq!(replacement.endpoint(), endpoint);
        assert!(matches!(
            presentation.reveal(&replacement),
            Err(PolicyError::WrongOwner)
        ));
        assert!(replacement.status().unwrap().transport_bound);
        let _ = disclose(fresh, &replacement);
        replacement.stop().await.unwrap();
    }
    #[tokio::test]
    async fn startup_deadline_never_yields_late_presentation() {
        let gate = Arc::new(Pause::default());
        let (endpoint, start) = paused_start(gate.clone()).await;
        assert!(matches!(
            time::timeout(TEST_TIMEOUT, start).await.unwrap().unwrap(),
            Err(StartError::ReadinessFailed)
        ));
        gate.release.notify_one();
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn unexpected_actor_abort_retires_readiness_and_does_not_fake_join() {
        let (service, presentation) = fixture(Hooks::default()).await;
        let endpoint = service.endpoint();
        let secret = presentation.reveal(&service).unwrap();
        service.join.as_ref().unwrap().abort();
        time::timeout(TEST_TIMEOUT, async {
            while service.status().unwrap().transport_bound {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            secret.disclose(|_| panic!("retired actor token disclosed")),
            Err(PolicyError::Retired)
        ));
        assert!(matches!(
            service.stop().await,
            Err(StopError::WorkerJoinFailed)
        ));
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn actual_bound_metadata_rpc_and_auth_before_body() {
        let (service, presentation) = fixture(Hooks::default()).await;
        let endpoint = service.endpoint();
        let token = disclose(presentation, &service);
        let unauthed = head(
            &service,
            "POST",
            "/mcp",
            None,
            "Content-Length: 100\r\nContent-Type: application/json\r\n",
        );
        let mut denied = connect(endpoint).await;
        denied.write_all(unauthed.as_bytes()).await.unwrap();
        // Never send body. A pre-auth read would stall until the 3s body
        // deadline instead of promptly closing the denied connection.
        assert!(
            time::timeout(Duration::from_secs(2), read_closed(&mut denied))
                .await
                .unwrap()
                .is_empty()
        );
        let rpc = |session: Option<&str>, body: &[u8]| {
            let mut extra = format!(
                "Content-Length: {}\r\nContent-Type: application/json\r\n",
                body.len()
            );
            if let Some(id) = session {
                extra.push_str(&format!("MCP-Session-Id: {id}\r\n"));
            }
            let mut bytes = Zeroizing::new(
                head(&service, "POST", "/mcp", Some(&token), &extra)
                    .as_bytes()
                    .to_vec(),
            );
            bytes.extend_from_slice(body);
            bytes
        };
        let init = serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":crate::mcp_protocol::PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"synthetic","version":"1"}}})).unwrap();
        let initial = send(endpoint, &rpc(None, &init)).await;
        let (response_head, body) = response(&initial);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(body).unwrap()["result"]["serverInfo"]["name"],
            "nexaterm-native-mcp-loopback"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(body).unwrap()["result"]["protocolVersion"],
            crate::mcp_protocol::PROTOCOL_VERSION
        );
        let id = response_head
            .lines()
            .find_map(|l| l.strip_prefix("MCP-Session-Id: "))
            .unwrap()
            .to_owned();
        let notice = send(
            endpoint,
            &rpc(
                Some(&id),
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            ),
        )
        .await;
        assert!(response(&notice).0.starts_with("HTTP/1.1 202 "));
        let list = send(endpoint, &rpc(Some(&id), br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_connections","arguments":{}}}"#)).await;
        let payload = std::str::from_utf8(response(&list).1).unwrap();
        assert!(payload.contains("fixture-a"));
        assert!(payload.contains("fixture.invalid"));
        assert!(!payload.contains("private_key"));
        assert!(!payload.contains("UNSELECTED"));
        let row: serde_json::Value =
            serde_json::from_str(
                serde_json::from_str::<serde_json::Value>(payload).unwrap()["result"]["content"][0]
                    ["text"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(row["connections"][0]["group"], "Synthetic Group");
        assert_eq!(row["connections"][0]["is_favorite"], true);
        let status = send(endpoint, &rpc(Some(&id), br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_nexaterm_mcp_status","arguments":{}}}"#)).await;
        let value: serde_json::Value = serde_json::from_slice(response(&status).1).unwrap();
        let content: serde_json::Value =
            serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(content["status"]["transport_bound"], true);
        assert_eq!(content["status"]["listener_enabled"], true);
        assert_eq!(content["status"]["loopback_only"], true);
        assert_eq!(content["status"]["fixture_scope"], false);
        assert_eq!(content["status"]["offline_snapshot"], false);
        assert_eq!(content["status"]["remote_enabled"], false);
        assert_eq!(content["status"]["ssh_operations_enabled"], false);
        let search = send(endpoint, &rpc(Some(&id), br#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"search_connections","arguments":{"query":"synthetic group"}}}"#)).await;
        let value: serde_json::Value = serde_json::from_slice(response(&search).1).unwrap();
        let content: serde_json::Value =
            serde_json::from_str(value["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(content["connections"], row["connections"]);
        let tools = send(
            endpoint,
            &rpc(
                Some(&id),
                br#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#,
            ),
        )
        .await;
        let payload = std::str::from_utf8(response(&tools).1).unwrap();
        assert!(payload.contains("list_connections"));
        assert!(!payload.contains("execute_command"));
        for forbidden in [
            "test_connection",
            "server_monitor",
            "execute_command",
            "upload_file",
            "download_file",
            "upload_directory",
            "download_directory",
            "execute_script",
        ] {
            assert!(!payload.contains(forbidden));
            let body = serde_json::to_vec(&serde_json::json!({"jsonrpc":"2.0","id":forbidden,"method":"tools/call","params":{"name":forbidden,"arguments":{"connection_id":"fixture-a"}}})).unwrap();
            let denied = send(endpoint, &rpc(Some(&id), &body)).await;
            let denied: serde_json::Value = serde_json::from_slice(response(&denied).1).unwrap();
            assert_eq!(denied["result"]["isError"], true);
        }
        // Revocation cannot return cached status even to a previously
        // admitted/initialized old bearer.
        let successor = service.rotate(1, true).unwrap();
        let stale = send(endpoint, &rpc(Some(&id), br#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_nexaterm_mcp_status","arguments":{}}}"#)).await;
        assert!(stale.is_empty());
        drop(successor);
        service.stop().await.unwrap();
    }
    #[tokio::test]
    async fn synthetic_private_deferred_codec_exact_id_and_one_approved_result() {
        use super::super::deferred_monitor::MonitorGrant;
        let (grant, mut requests) =
            MonitorGrant::fixture("fixture-a".into(), Duration::from_secs(5));
        let (service, presentation) = fixture(Hooks {
            monitor: Some(grant),
            ..Hooks::default()
        })
        .await;
        let token = disclose(presentation, &service);
        let session = init_rpc(&service, &token).await;
        let endpoint = service.endpoint();
        let schema = send(
            endpoint,
            &rpc_packet(
                &service,
                &token,
                Some(&session),
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            ),
        )
        .await;
        assert!(!String::from_utf8_lossy(response(&schema).1).contains("server_monitor"));
        // Invalid calls are not queued; their valid typed RPC ids are
        // consumed by the same strict Session codec exactly once.
        for raw in [
            br#"{"jsonrpc":"2.0","id":"wrong-row","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"hidden"}}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":"extra","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a","command":"not-authorized"}}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":"duplicate","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a","connection_id":"fixture-a"}}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":"extra","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#.as_slice(),
        ] {
            let bytes=send(endpoint,&rpc_packet(&service,&token,Some(&session),raw)).await;
            let value:serde_json::Value=serde_json::from_slice(response(&bytes).1).unwrap();
            assert!(value.get("error").is_some()||value["result"]["isError"]==true);
            assert!(matches!(requests.try_recv(),Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        }
        let notice=br#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#;
        let bytes = send(
            endpoint,
            &rpc_packet(&service, &token, Some(&session), notice),
        )
        .await;
        assert!(response(&bytes).0.starts_with("HTTP/1.1 202 "));
        assert!(matches!(
            requests.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        let mut stream = connect(endpoint).await;
        stream
            .write_all(&rpc_packet(&service, &token, Some(&session), MONITOR_CALL))
            .await
            .unwrap();
        let request = time::timeout(TEST_TIMEOUT, requests.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request.selected(), "fixture-a");
        assert!(service.status().unwrap().busy);
        let approved = synthetic_monitor();
        let shown = approved.json().to_owned();
        assert!(request.fixture_approved_snapshot(approved));
        let bytes = read_closed(&mut stream).await;
        let value: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
        assert_eq!(value["id"], "monitor-1");
        assert_eq!(value["result"]["content"][0]["text"], shown);
        assert_eq!(value["result"]["isError"], false);
        let newest=br#"{"jsonrpc":"2.0","id":"monitor-2","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#;
        let bytes = send(
            endpoint,
            &rpc_packet(&service, &token, Some(&session), newest),
        )
        .await;
        let value: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
        assert_eq!(value["result"]["isError"], true);
        assert!(matches!(
            requests.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        service.stop().await.unwrap();
    }

    #[tokio::test]
    async fn synthetic_deferred_disconnect_rotation_local_cancel_and_deadline_revoke_late_decision()
    {
        use super::super::deferred_monitor::MonitorGrant;
        for mode in 0..4 {
            let (grant, mut requests) = MonitorGrant::fixture(
                "fixture-a".into(),
                if mode == 3 {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(5)
                },
            );
            let (service, presentation) = fixture(Hooks {
                monitor: Some(grant),
                ..Hooks::default()
            })
            .await;
            let token = disclose(presentation, &service);
            let session = init_rpc(&service, &token).await;
            let mut stream = connect(service.endpoint()).await;
            stream
                .write_all(&rpc_packet(&service, &token, Some(&session), MONITOR_CALL))
                .await
                .unwrap();
            let request = time::timeout(TEST_TIMEOUT, requests.recv())
                .await
                .unwrap()
                .unwrap();
            let cancel = request.cancellation();
            if mode == 0 {
                drop(stream);
            } else {
                match mode {
                    1 => {
                        let _new = service.rotate(1, true).unwrap();
                    }
                    2 => cancel.cancel(),
                    _ => {}
                }
                assert!(read_closed(&mut stream).await.is_empty());
            }
            time::timeout(TEST_TIMEOUT, cancel.cancelled())
                .await
                .unwrap();
            assert!(!request.fixture_approved_snapshot(synthetic_monitor()));
            wait_not_busy(&service).await;
            service.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn synthetic_deferred_actual_writer_cancel_rotation_and_deadline_suppress_body_after_headers()
     {
        use super::super::deferred_monitor::MonitorGrant;
        for mode in 0..3 {
            let limit = if mode == 0 {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(5)
            };
            let (grant, mut requests) = MonitorGrant::fixture("fixture-a".into(), limit);
            let gate = Arc::new(Pause::default());
            let (service, presentation) = fixture(Hooks {
                monitor: Some(grant),
                deferred_writer: Some(gate.clone()),
                ..Hooks::default()
            })
            .await;
            let token = disclose(presentation, &service);
            let session = init_rpc(&service, &token).await;
            let mut stream = connect(service.endpoint()).await;
            stream
                .write_all(&rpc_packet(&service, &token, Some(&session), MONITOR_CALL))
                .await
                .unwrap();
            let request = time::timeout(TEST_TIMEOUT, requests.recv())
                .await
                .unwrap()
                .unwrap();
            let cancel = request.cancellation();
            assert!(request.fixture_approved_snapshot(synthetic_monitor()));
            time::timeout(TEST_TIMEOUT, gate.entered.notified())
                .await
                .unwrap();
            assert!(service.status().unwrap().busy);
            if mode == 1 {
                cancel.cancel();
            }
            if mode == 2 {
                let _new = service.rotate(1, true).unwrap();
            }
            let bytes = read_closed(&mut stream).await;
            let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            assert_eq!(bytes.len(), end);
            assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-host"));
            time::timeout(TEST_TIMEOUT, cancel.cancelled())
                .await
                .unwrap();
            wait_not_busy(&service).await;
            service.stop().await.unwrap();
        }
    }

    #[tokio::test]
    async fn synthetic_private_deferred_abandoned_local_review_returns_unavailable_without_retry() {
        use super::super::deferred_monitor::MonitorGrant;
        let (grant, mut requests) =
            MonitorGrant::fixture("fixture-a".into(), Duration::from_secs(5));
        let (service, presentation) = fixture(Hooks {
            monitor: Some(grant),
            ..Hooks::default()
        })
        .await;
        let token = disclose(presentation, &service);
        let session = init_rpc(&service, &token).await;
        let endpoint = service.endpoint();
        let mut stream = connect(endpoint).await;
        stream
            .write_all(&rpc_packet(&service, &token, Some(&session), MONITOR_CALL))
            .await
            .unwrap();
        let request = time::timeout(TEST_TIMEOUT, requests.recv())
            .await
            .unwrap()
            .unwrap();
        drop(request);
        let bytes = read_closed(&mut stream).await;
        let value: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
        assert_eq!(value["id"], "monitor-1");
        assert_eq!(value["result"]["isError"], true);
        let retry=br#"{"jsonrpc":"2.0","id":"retry-2","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"fixture-a"}}}"#;
        let bytes = send(
            endpoint,
            &rpc_packet(&service, &token, Some(&session), retry),
        )
        .await;
        let value: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
        assert_eq!(value["result"]["isError"], true);
        assert!(matches!(
            requests.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        service.stop().await.unwrap();
    }

    // All three transports here are real: numeric-loopback HTTP, the
    // bounded local decision lane, and a pinned loopback SSH exec channel.
    // The SSH fixture only compares exact request bytes and returns a
    // constant sample; it never invokes a shell or accesses host metrics.
    #[tokio::test]
    async fn actual_monitor_end_to_end_explicit_local_reviews_and_retirement() {
        use super::super::deferred_monitor::MonitorGrant;
        use crate::{
            MonitorError, MonitorLease, MonitorTask, PaneSession, PaneStatus, SshPassword, Target,
            TargetAuth,
            profiles::{Profile, ProfileAuth, ProfileStore},
            remote_monitor::mcp_probe::{MAX_DISCLOSURE_BYTES, ProbeReview},
        };
        use russh::{
            Channel, ChannelId, Pty,
            keys::{Algorithm, HashAlg, PrivateKey},
            server::{self, Auth, Msg, Session},
        };
        use std::collections::HashMap;
        use terminal_runtime::Viewport;
        use tokio::sync::mpsc;

        const PASSWORD: &str = "isolated-monitor-test-sentinel";
        const HOST: &str = "mcp-e2e-fixture-host";
        const SAMPLE: &[u8] = b"MXBEGIN\thost\nhostname\tmcp-e2e-fixture-host\nuptime\t123.75\nMXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\n0.10 0.20 0.30\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMemTotal: 1024 kB\nMemAvailable: 256 kB\nSwapTotal: 512 kB\nSwapFree: 128 kB\nMXEND\tmeminfo\nMXBEGIN\tdf\nFilesystem 1-blocks Used Available Capacity Mounted on\n//UNEXPORTED-source 100 40 60 40% /fixture mount\nMXDFSTATUS\t0\nMXEND\tdf\n";

        struct Peer {
            seen: mpsc::UnboundedSender<Vec<u8>>,
            fixed: Arc<Vec<u8>>,
            pending: HashMap<ChannelId, Channel<Msg>>,
            shell: Option<ChannelId>,
        }
        impl server::Handler for Peer {
            type Error = russh::Error;
            async fn auth_password(
                &mut self,
                user: &str,
                password: &str,
            ) -> Result<Auth, Self::Error> {
                Ok(if user == "fixture" && password == PASSWORD {
                    Auth::Accept
                } else {
                    Auth::reject()
                })
            }
            async fn channel_open_session(
                &mut self,
                channel: Channel<Msg>,
                reply: server::ChannelOpenHandle,
                _: &mut Session,
            ) -> Result<(), Self::Error> {
                self.pending.insert(channel.id(), channel);
                reply.accept().await;
                Ok(())
            }
            async fn pty_request(
                &mut self,
                id: ChannelId,
                _: &str,
                _: u32,
                _: u32,
                _: u32,
                _: u32,
                _: &[(Pty, u32)],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.shell = Some(id);
                self.pending.remove(&id);
                session.channel_success(id)
            }
            async fn shell_request(
                &mut self,
                id: ChannelId,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                assert_eq!(self.shell, Some(id));
                session.channel_success(id)
            }
            async fn exec_request(
                &mut self,
                id: ChannelId,
                data: &[u8],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                assert_ne!(self.shell, Some(id));
                assert!(self.pending.remove(&id).is_some());
                let _ = self.seen.send(data.to_vec());
                if data != self.fixed.as_slice() {
                    session.channel_failure(id)?;
                    return session.close(id);
                }
                session.channel_success(id)?;
                session.data(id, SAMPLE)?;
                session.exit_status_request(id, 0)?;
                session.eof(id)?;
                session.close(id)
            }
        }

        async fn wait_pane(pane: &mut PaneSession, want: PaneStatus) {
            time::timeout(TEST_TIMEOUT, async {
                while pane.status() != &want {
                    pane.poll(Some(Viewport::new(40, 12)));
                    time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
        }
        async fn connect_pane(pane: &mut PaneSession) {
            wait_pane(pane, PaneStatus::PasswordRequired).await;
            assert!(pane.retry_with_password(
                pane.generation(),
                SshPassword::new(PASSWORD.into()).unwrap()
            ));
            wait_pane(pane, PaneStatus::Connected).await;
        }
        async fn await_sample(
            task: &mut MonitorTask,
            pane: &PaneSession,
            row: &crate::profiles::SavedProfile,
        ) -> crate::MonitorDisclosure {
            time::timeout(TEST_TIMEOUT, async {
                loop {
                    if let Some(result) = task.poll(Some((pane, row))) {
                        return result.unwrap();
                    }
                    time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap()
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Case {
            Success,
            DeclineDispatch,
            StaleRow,
            Revoke,
            Expire,
            Reconnect,
            DeclineDisclosure,
            Rotate,
            Stop,
            WriterRetirement,
        }

        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: host_key.public_key().fingerprint(HashAlg::Sha256),
            proxy: None,
        };
        let mut cfg = server::Config::default();
        cfg.keys = vec![host_key];
        let cfg = Arc::new(cfg);
        let fixed = Arc::new(
            format!(
                "sh -c '{}'",
                ProbeReview::new().script().replace('\'', "'\\''")
            )
            .into_bytes(),
        );
        let (seen, mut events) = mpsc::unbounded_channel();
        let server_fixed = fixed.clone();
        // The task only owns this ephemeral listener. Abort-on-drop also
        // cleans it up on an assertion panic; no unbounded detached fixture.
        struct FixtureTask(JoinHandle<()>);
        impl Drop for FixtureTask {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let ssh = FixtureTask(tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                if let Ok(session) = server::run_stream(
                    cfg.clone(),
                    stream,
                    Peer {
                        seen: seen.clone(),
                        fixed: server_fixed.clone(),
                        pending: HashMap::new(),
                        shell: None,
                    },
                )
                .await
                {
                    let _ = session.await;
                }
            }
        }));

        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = tmp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = tmp.path().to_path_buf();
        let mut store = ProfileStore::at(root.join("profiles.json")).unwrap();
        let id = store
            .insert_with_id(Profile {
                label: "MCP e2e exact local row".into(),
                address: target.address.clone(),
                user: target.user.clone(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: target.host_key.to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        let mut wrong_row = row.clone();
        wrong_row.profile.label = "changed row".into();
        let mut pane = PaneSession::new(target);
        connect_pane(&mut pane).await;

        for case in [
            Case::Success,
            Case::DeclineDispatch,
            Case::StaleRow,
            Case::Revoke,
            Case::Expire,
            Case::Reconnect,
            Case::DeclineDisclosure,
            Case::Rotate,
            Case::Stop,
            Case::WriterRetirement,
        ] {
            let (grant, mut requests) = MonitorGrant::fixture(
                id.as_str().into(),
                if case == Case::Expire {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(30)
                },
            );
            let gate = Arc::new(Pause::default());
            let hooks = Hooks {
                monitor: Some(grant),
                deferred_writer: (case == Case::WriterRetirement).then(|| gate.clone()),
                ..Hooks::default()
            };
            // Real selected-row projection and exact persisted catalog witness,
            // not a hand-constructed connection_id unrelated to the pane.
            let mut started = None;
            for _ in 0..4 {
                let draft = store
                    .draft_mcp_live(
                        std::slice::from_ref(&row),
                        "synthetic E2E client".into(),
                        NonZeroU16::new(pick_endpoint().port()).unwrap(),
                    )
                    .unwrap();
                let (review, witness) = draft.prepare(true).unwrap();
                match BoundService::start_inner(review, true, hooks.monitor.clone(), hooks.clone())
                    .await
                {
                    Ok((service, presentation)) => {
                        started = Some((service, presentation, witness));
                        break;
                    }
                    Err(StartError::BindFailed) => continue,
                    Err(error) => panic!("bound monitor E2E start: {error:?}"),
                }
            }
            let (service, presentation, witness) = started.expect("fixture bind");
            let token = disclose(presentation, &service);
            let session = init_rpc(&service, &token).await;
            let endpoint = service.endpoint();
            let call = |rpc_id: &str, selected: &str| {
                serde_json::to_vec(&serde_json::json!({
                "jsonrpc":"2.0","id":rpc_id,"method":"tools/call","params":{
                    "name":"server_monitor","arguments":{"connection_id":selected}}}))
                .unwrap()
            };
            let listed = send(
                endpoint,
                &rpc_packet(
                    &service,
                    &token,
                    Some(&session),
                    br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                ),
            )
            .await;
            assert!(!String::from_utf8_lossy(response(&listed).1).contains("server_monitor"));
            let rejected = send(
                endpoint,
                &rpc_packet(
                    &service,
                    &token,
                    Some(&session),
                    &call("wrong", "unselected"),
                ),
            )
            .await;
            let rejected: serde_json::Value =
                serde_json::from_slice(response(&rejected).1).unwrap();
            assert!(rejected.get("error").is_some() || rejected["result"]["isError"] == true);
            assert!(matches!(
                requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                events.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));

            let mut stream = connect(endpoint).await;
            stream
                .write_all(&rpc_packet(
                    &service,
                    &token,
                    Some(&session),
                    &call("actual", id.as_str()),
                ))
                .await
                .unwrap();
            let request = time::timeout(TEST_TIMEOUT, requests.recv())
                .await
                .unwrap()
                .unwrap();
            let (generation, nonce, session_id, selected, deadline) = request.fixture_identity();
            assert_eq!(
                (generation, session_id, selected),
                (1, session.as_str(), id.as_str())
            );
            {
                let state = service.gateway.control.lock().unwrap();
                assert_eq!((state.generation, state.pending), (generation, Some(nonce)));
                assert_eq!(state.session.as_ref().unwrap().id, session);
            }
            assert!(deadline <= service.deadline());
            let cancel = request.cancellation();
            assert!(service.status().unwrap().busy);
            witness.verify().unwrap();
            store.verify_records(std::slice::from_ref(&row)).unwrap();
            if matches!(case, Case::Success | Case::WriterRetirement) {
                use super::super::deferred_monitor::live_controller::LiveController;
                let owner_epoch = Arc::new(AtomicUsize::new(1));
                let worker_epoch = owner_epoch.clone();
                assert!(request.install_scope(move || worker_epoch.load(Ordering::Acquire) == 1));
                let mut controller = LiveController::begin(request, &pane, &row).unwrap();
                assert_eq!(
                    controller.script(&pane, &row),
                    Some(ProbeReview::new().script())
                );
                assert!(controller.dispatch(true, &pane, &row));
                assert_eq!(
                    time::timeout(TEST_TIMEOUT, events.recv())
                        .await
                        .unwrap()
                        .unwrap(),
                    *fixed
                );
                time::timeout(TEST_TIMEOUT, async {
                    loop {
                        if let Some(result) = controller.poll_task(&pane, &row) {
                            assert!(result);
                            break;
                        }
                        time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await
                .unwrap();
                let shown = controller.preview(&pane, &row).unwrap().to_owned();
                assert!(shown.contains(HOST));
                assert!(!shown.contains("UNEXPORTED-source"));
                assert!(shown.len() <= MAX_DISCLOSURE_BYTES);
                assert!(!controller.retired(&pane, &row));
                let mut byte = [0u8; 1];
                assert!(
                    time::timeout(Duration::from_millis(30), stream.read(&mut byte))
                        .await
                        .is_err()
                );
                witness.verify().unwrap();
                store.verify_records(std::slice::from_ref(&row)).unwrap();
                let catalog_guard = witness.lock_for_transport().unwrap();
                assert!(controller.approve_with_catalog(true, &pane, &row, Some(catalog_guard)));
                if case == Case::WriterRetirement {
                    time::timeout(TEST_TIMEOUT, gate.entered.notified())
                        .await
                        .unwrap();
                    assert!(!controller.retired(&pane, &row));
                    // The same catalog lock is retained by the original
                    // pending writer. Simulate focus/modal/drag ABA via a
                    // monotonic external owner epoch; do NOT explicitly
                    // cancel from the UI thread while the writer is paused.
                    assert!(witness.verify().is_err());
                    owner_epoch.fetch_add(1, Ordering::AcqRel);
                    owner_epoch.fetch_add(1, Ordering::AcqRel);
                    let bytes = read_closed(&mut stream).await;
                    assert!(cancel.is_cancelled());
                    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    assert_eq!(bytes.len(), end);
                    assert!(!String::from_utf8_lossy(&bytes).contains(HOST));
                } else {
                    let bytes = read_closed(&mut stream).await;
                    let (_, body) = response(&bytes);
                    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
                    assert_eq!(value["id"], "actual");
                    assert_eq!(value["result"]["content"][0]["text"], shown);
                    assert_eq!(value["result"]["isError"], false);
                    let repeat = send(
                        endpoint,
                        &rpc_packet(
                            &service,
                            &token,
                            Some(&session),
                            &call("repeat", id.as_str()),
                        ),
                    )
                    .await;
                    let repeat: serde_json::Value =
                        serde_json::from_slice(response(&repeat).1).unwrap();
                    assert_eq!(repeat["result"]["isError"], true);
                    assert!(matches!(
                        requests.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                }
                wait_not_busy(&service).await;
                if case == Case::WriterRetirement {
                    assert!(controller.retire_without_owner());
                } else {
                    assert!(controller.retired(&pane, &row));
                }
                witness.verify().unwrap(); // lock released with exact writer
                service.stop().await.unwrap();
                continue;
            }
            let review = pane
                .prepare_mcp_monitor(
                    &row,
                    pane.generation(),
                    MonitorLease::new(&cancel, deadline),
                )
                .unwrap();
            assert_eq!(review.script(), ProbeReview::new().script());
            assert!(matches!(
                events.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            // The fixture explicitly simulates local refusal or retirement
            // before dispatch; an HTTP call is never by itself approval.
            if case == Case::Revoke {
                cancel.cancel();
            }
            if case == Case::Expire {
                time::timeout(TEST_TIMEOUT, cancel.cancelled())
                    .await
                    .unwrap();
            }
            if case == Case::Reconnect {
                assert!(pane.disconnect());
                wait_pane(&mut pane, PaneStatus::Closed(None)).await;
                assert!(pane.reconnect());
                connect_pane(&mut pane).await;
            }
            let dispatched = review.dispatch(
                case != Case::DeclineDispatch,
                &pane,
                if case == Case::StaleRow {
                    &wrong_row
                } else {
                    &row
                },
            );
            if matches!(
                case,
                Case::DeclineDispatch
                    | Case::StaleRow
                    | Case::Revoke
                    | Case::Expire
                    | Case::Reconnect
            ) {
                assert!(matches!(
                    dispatched,
                    Err(MonitorError::Declined | MonitorError::StaleBeforeAdmission)
                ));
                assert!(matches!(
                    events.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                drop(request);
                let bytes = read_closed(&mut stream).await;
                assert!(!String::from_utf8_lossy(&bytes).contains(HOST));
                wait_not_busy(&service).await;
                service.stop().await.unwrap();
                continue;
            }
            let mut task = dispatched.unwrap();
            assert_eq!(
                time::timeout(TEST_TIMEOUT, events.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                *fixed
            );
            let disclosure = await_sample(&mut task, &pane, &row).await;
            let shown = disclosure.preview(&pane, &row).unwrap().to_owned();
            assert!(shown.contains(HOST));
            assert!(!shown.contains("UNEXPORTED-source"));
            assert!(shown.len() <= MAX_DISCLOSURE_BYTES);
            assert!(disclosure.preview(&pane, &wrong_row).is_none());
            // Real read remains pending until a second explicit local
            // disclosure review, even though the SSH sample is complete.
            let mut byte = [0u8; 1];
            assert!(
                time::timeout(Duration::from_millis(30), stream.read(&mut byte))
                    .await
                    .is_err()
            );
            if case == Case::Rotate {
                let _new = service.rotate(1, true).unwrap();
                time::timeout(TEST_TIMEOUT, cancel.cancelled())
                    .await
                    .unwrap();
                assert!(disclosure.preview(&pane, &row).is_none());
                assert!(matches!(
                    disclosure.approve(true, &pane, &row),
                    Err(MonitorError::RetiredAfterAdmission { .. })
                ));
            } else if case == Case::Stop {
                service.stop().await.unwrap();
                assert!(cancel.is_cancelled());
                assert!(disclosure.preview(&pane, &row).is_none());
                assert!(matches!(
                    disclosure.approve(true, &pane, &row),
                    Err(MonitorError::RetiredAfterAdmission { .. })
                ));
                drop(request);
                assert!(read_closed(&mut stream).await.is_empty());
                continue;
            } else if case == Case::DeclineDisclosure {
                assert!(matches!(
                    disclosure.approve(false, &pane, &row),
                    Err(MonitorError::Declined)
                ));
            } else {
                witness.verify().unwrap();
                store.verify_records(std::slice::from_ref(&row)).unwrap();
                let approved = disclosure.approve(true, &pane, &row).unwrap();
                assert!(
                    request.fixture_approved_snapshot(approved.into_snapshot(&pane, &row).unwrap())
                );
                if case == Case::WriterRetirement {
                    time::timeout(TEST_TIMEOUT, gate.entered.notified())
                        .await
                        .unwrap();
                    cancel.cancel();
                    let bytes = read_closed(&mut stream).await;
                    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                    assert_eq!(bytes.len(), end);
                    assert!(!String::from_utf8_lossy(&bytes).contains(HOST));
                } else {
                    let bytes = read_closed(&mut stream).await;
                    let (_, body) = response(&bytes);
                    assert!(body.len() <= crate::mcp_protocol::MAX_FRAME);
                    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
                    assert_eq!(value["id"], "actual");
                    assert_eq!(value["result"]["content"][0]["text"], shown);
                    assert_eq!(value["result"]["isError"], false);
                    let repeat = send(
                        endpoint,
                        &rpc_packet(
                            &service,
                            &token,
                            Some(&session),
                            &call("repeat", id.as_str()),
                        ),
                    )
                    .await;
                    let repeat: serde_json::Value =
                        serde_json::from_slice(response(&repeat).1).unwrap();
                    assert_eq!(repeat["result"]["isError"], true);
                    assert!(matches!(
                        requests.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                }
                assert!(matches!(
                    events.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty)
                ));
                wait_not_busy(&service).await;
                service.stop().await.unwrap();
                continue;
            }
            drop(request);
            let bytes = read_closed(&mut stream).await;
            assert!(!String::from_utf8_lossy(&bytes).contains(HOST));
            if case == Case::DeclineDisclosure {
                let value: serde_json::Value = serde_json::from_slice(response(&bytes).1).unwrap();
                assert_eq!(value["result"]["isError"], true);
            }
            wait_not_busy(&service).await;
            service.stop().await.unwrap();
        }
        assert!(pane.disconnect());
        wait_pane(&mut pane, PaneStatus::Closed(None)).await;
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop(ssh);
    }

    #[tokio::test]
    async fn bound_capacity_and_active_socket_shutdown_are_bounded() {
        let seen = Arc::new(AtomicUsize::new(0));
        let (service, _) = fixture(Hooks {
            accepted: Some(seen.clone()),
            ..Hooks::default()
        })
        .await;
        let endpoint = service.endpoint();
        let mut held = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            held.push(connect(endpoint).await);
        }
        wait_counter(&seen, MAX_CONNECTIONS).await;
        let mut extra = connect(endpoint).await;
        assert!(read_closed(&mut extra).await.is_empty());
        assert_eq!(seen.load(Ordering::Acquire), MAX_CONNECTIONS);
        assert_eq!(service.stop().await.unwrap().exit(), WorkerExit::Stopped);
        for mut peer in held {
            assert!(read_closed(&mut peer).await.is_empty());
        }
        wait_closed(endpoint).await;
    }

    #[tokio::test]
    async fn bound_actual_absolute_head_and_body_deadlines_release_permits() {
        let (service, presentation) = fixture(Hooks::default()).await;
        let endpoint = service.endpoint();
        let token = disclose(presentation, &service);
        let mut slow_head = connect(endpoint).await;
        slow_head.write_all(b"G").await.unwrap();
        for _ in 0..3 {
            time::sleep(Duration::from_millis(350)).await;
            if slow_head.write_all(b"E").await.is_err() {
                break;
            }
        }
        assert!(
            time::timeout(Duration::from_secs(3), read_closed(&mut slow_head))
                .await
                .unwrap()
                .is_empty()
        );
        let raw = head(
            &service,
            "POST",
            "/mcp",
            Some(&token),
            "Content-Length: 100\r\nContent-Type: application/json\r\n",
        );
        let mut body = connect(endpoint).await;
        body.write_all(raw.as_bytes()).await.unwrap();
        time::timeout(TEST_TIMEOUT, async {
            while !service.status().unwrap().busy {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        body.write_all(b"{").await.unwrap();
        for _ in 0..3 {
            time::sleep(Duration::from_millis(500)).await;
            if body.write_all(b" ").await.is_err() {
                break;
            }
        }
        assert!(
            time::timeout(Duration::from_secs(4), read_closed(&mut body))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!service.status().unwrap().busy);
        assert!(!service.status().unwrap().session_present);
        let valid = head(&service, "GET", "/health", Some(&token), "");
        assert!(
            response(&send(endpoint, valid.as_bytes()).await)
                .0
                .starts_with("HTTP/1.1 200 ")
        );
        service.stop().await.unwrap();
    }
}
