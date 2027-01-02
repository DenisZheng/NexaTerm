use super::{
    AuthBudget, CLOSE_LIMIT, Pin, SshClient, StartError, authenticate_budgeted,
    pinned_client_config,
};
use crate::{
    AttemptInputs, AttemptSecret, Fingerprint, KeyPassphrase, SshPassword, Target, TargetAuth,
    profiles::Profile,
    proxy::{ProxyCredential, ProxyEndpoint, ProxyError, ProxyKind, ProxyRoute, connect_proxy},
    ssh_advanced::AdvancedOptions,
};
use russh::{
    Disconnect, client,
    keys::{HashAlg, PublicKeyOrCertificate},
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::oneshot,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
const TEST_LIMIT: Duration = Duration::from_secs(20);
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TestOutcome {
    ObservedUnverified(Fingerprint),
    PinMismatch(Fingerprint),
    PinVerified,
    Authenticated,
    PasswordRequired,
    PasswordRejected,
    PassphraseRequired,
    PassphraseRejected,
    TcpFailed,
    ProxyFailed(ProxyError),
    HandshakeFailed,
    AuthFailed(String),
    TimedOut,
    AdvancedConnectTimedOut,
    AdvancedAuthTimedOutBeforeRequest,
    AdvancedAuthTimedOutPossiblySubmitted,
    AdvancedCancelledBeforeAuth,
    AdvancedCancelledPossiblySubmitted,
    Cancelled,
    WorkerUnavailable,
}
pub enum TestSecret {
    Password(SshPassword),
    Passphrase(KeyPassphrase),
}
impl TestSecret {
    fn into_attempt(self) -> AttemptSecret {
        match self {
            Self::Password(p) => AttemptSecret::Password(p),
            Self::Passphrase(p) => AttemptSecret::KeyPassphrase(p),
        }
    }
}
enum Request {
    Discover(String, Option<ProxyRoute>, Option<ProxyCredential>),
    Verify(
        String,
        Fingerprint,
        Option<ProxyRoute>,
        Option<ProxyCredential>,
    ),
    Login(Target, AttemptInputs),
    ProxyLogin(Target, Option<AttemptSecret>, Box<ProxyLoginRoute>),
    AdvancedDiscover(String, AdvancedOptions),
    AdvancedVerify(String, Fingerprint, AdvancedOptions),
    AdvancedLogin(Target, AttemptInputs, AdvancedOptions),
}
impl Request {
    fn advanced(&self) -> Option<AdvancedOptions> {
        match self {
            Self::AdvancedDiscover(_, options)
            | Self::AdvancedVerify(_, _, options)
            | Self::AdvancedLogin(_, _, options) => Some(*options),
            _ => None,
        }
    }
}
struct ProxyLoginRoute {
    proxy: ProxyEndpoint,
    destination: ProxyEndpoint,
    kind: ProxyKind,
    credential: Option<ProxyCredential>,
}

#[derive(Clone, Default)]
struct Observe(Arc<Mutex<Option<Fingerprint>>>);
impl client::Handler for Observe {
    type Error = russh::Error;
    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let PublicKeyOrCertificate::PublicKey { key, .. } = presented {
            *self.0.lock().expect("host observation") = Some(key.fingerprint(HashAlg::Sha256));
        }
        Ok(false) // ANY observed key rejected; no bypass/no auth.
    }
}
fn config() -> Arc<client::Config> {
    let mut config = client::Config::default();
    config.nodelay = true;
    Arc::new(config)
}
async fn stream(
    address: &str,
    proxy: Option<&ProxyRoute>,
    credential: Option<ProxyCredential>,
    gate: &TestGate,
) -> Result<TcpStream, TestOutcome> {
    if let Some(proxy) = proxy {
        return proxy
            .stream(address, credential, &gate.token)
            .await
            .map_err(|e| match e {
                ProxyError::Cancelled => TestOutcome::Cancelled,
                error => TestOutcome::ProxyFailed(error),
            });
    }
    if credential.is_some() {
        return Err(TestOutcome::ProxyFailed(ProxyError::InvalidCredential));
    }
    if gate.token.is_cancelled() {
        return Err(TestOutcome::Cancelled);
    }
    let s = TcpStream::connect(address)
        .await
        .map_err(|_| TestOutcome::TcpFailed)?;
    let _ = s.set_nodelay(true);
    Ok(s)
}
async fn discover(
    address: String,
    proxy: Option<ProxyRoute>,
    credential: Option<ProxyCredential>,
    gate: &TestGate,
    ssh_config: Arc<client::Config>,
) -> TestOutcome {
    let s = match stream(&address, proxy.as_ref(), credential, gate).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let observer = Observe::default();
    let result = client::connect_stream(ssh_config, s, observer.clone()).await;
    // false reject means no Handle should be returned. Fail closed if library behavior ever changes.
    if let Ok(c) = result {
        let _ = timeout(CLOSE_LIMIT, c.disconnect(Disconnect::ByApplication, "", "")).await;
        return TestOutcome::HandshakeFailed;
    }
    observer
        .0
        .lock()
        .expect("host observation")
        .as_ref()
        .copied()
        .map_or(
            TestOutcome::HandshakeFailed,
            TestOutcome::ObservedUnverified,
        )
}
async fn pinned(
    address: String,
    expected: Fingerprint,
    login: Option<(String, TargetAuth, Option<AttemptSecret>)>,
    proxy: Option<ProxyRoute>,
    credential: Option<ProxyCredential>,
    gate: &TestGate,
) -> TestOutcome {
    let s = match stream(&address, proxy.as_ref(), credential, gate).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    pinned_stream(s, expected, login, gate).await
}

async fn pinned_stream(
    s: TcpStream,
    expected: Fingerprint,
    login: Option<(String, TargetAuth, Option<AttemptSecret>)>,
    gate: &TestGate,
) -> TestOutcome {
    let mut client = match open_pinned_stream(s, expected, config()).await {
        Ok(client) => client,
        Err(outcome) => return outcome,
    };
    let result = if let Some((user, auth, secret)) = login {
        // Refactor existing authenticate into common authenticate_with_guard, see next section.
        auth_outcome(
            super::authenticate_with_guard(&mut client, user, auth, secret, Some(gate)).await,
        )
    } else {
        TestOutcome::PinVerified
    };
    let _ = timeout(
        CLOSE_LIMIT,
        client.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    result
}
async fn open_pinned_stream(
    stream: TcpStream,
    expected: Fingerprint,
    ssh_config: Arc<client::Config>,
) -> Result<SshClient, TestOutcome> {
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected,
        rejected: rejected.clone(),
        remote_forward: None,
        x11: None,
    };
    client::connect_stream(ssh_config, stream, pin)
        .await
        .map_err(|_| {
            rejected
                .lock()
                .expect("rejected host key")
                .as_ref()
                .copied()
                .map_or(TestOutcome::HandshakeFailed, TestOutcome::PinMismatch)
        })
}

fn auth_outcome(result: Result<(), StartError>) -> TestOutcome {
    match result {
        Ok(()) => TestOutcome::Authenticated,
        Err(StartError::PasswordRequired) => TestOutcome::PasswordRequired,
        Err(StartError::PasswordRejected) => TestOutcome::PasswordRejected,
        Err(StartError::PassphraseRequired) => TestOutcome::PassphraseRequired,
        Err(StartError::PassphraseRejected) => TestOutcome::PassphraseRejected,
        Err(StartError::ProxyCredentialRequired) => {
            TestOutcome::ProxyFailed(ProxyError::CredentialRequired)
        }
        Err(StartError::ProxyCredentialRejected) => {
            TestOutcome::ProxyFailed(ProxyError::AuthenticationRejected)
        }
        Err(StartError::Failed(error)) => TestOutcome::AuthFailed(error),
    }
}

async fn advanced_discover(
    address: String,
    options: AdvancedOptions,
    gate: &TestGate,
) -> TestOutcome {
    let deadline = Instant::now() + options.connect_timeout();
    match timeout_at(
        deadline,
        discover(
            address,
            None,
            None,
            gate,
            pinned_client_config(options.keepalive_interval()),
        ),
    )
    .await
    {
        Ok(result) if Instant::now() < deadline => result,
        _ => TestOutcome::AdvancedConnectTimedOut,
    }
}

async fn advanced_pinned(
    address: String,
    expected: Fingerprint,
    login: Option<(String, TargetAuth, Option<AttemptSecret>)>,
    options: AdvancedOptions,
    gate: &TestGate,
) -> TestOutcome {
    let deadline = Instant::now() + options.connect_timeout();
    let opened = timeout_at(deadline, async {
        let stream = stream(&address, None, None, gate).await?;
        open_pinned_stream(
            stream,
            expected,
            pinned_client_config(options.keepalive_interval()),
        )
        .await
    })
    .await;
    let mut client = match opened {
        Ok(Ok(client)) if Instant::now() < deadline => client,
        Ok(Ok(client)) => {
            let _ = timeout(
                CLOSE_LIMIT,
                client.disconnect(Disconnect::ByApplication, "", ""),
            )
            .await;
            return TestOutcome::AdvancedConnectTimedOut;
        }
        Ok(Err(outcome)) if Instant::now() < deadline => return outcome,
        _ => return TestOutcome::AdvancedConnectTimedOut,
    };
    let result = if gate.token.is_cancelled() {
        TestOutcome::AdvancedCancelledBeforeAuth
    } else if let Some((user, auth, secret)) = login {
        if !gate.enter_advanced_auth_phase() {
            let _ = timeout(
                CLOSE_LIMIT,
                client.disconnect(Disconnect::ByApplication, "", ""),
            )
            .await;
            return TestOutcome::AdvancedCancelledBeforeAuth;
        }
        // Fresh pin has succeeded. Budget covers key loading/decryption
        // and actual auth submission; no PTY or other channels are opened.
        let budget = AuthBudget {
            deadline: Instant::now() + options.auth_timeout(),
            submitted: AtomicBool::new(false),
        };
        let authenticated = timeout_at(
            budget.deadline,
            authenticate_budgeted(
                &mut client,
                user,
                auth,
                secret,
                Some(gate),
                Some(&budget),
                None,
            ),
        )
        .await;
        match authenticated {
            _ if gate.cancelled() => gate.advanced_cancel_outcome(),
            Ok(result) if !budget.expired() => auth_outcome(result),
            _ => gate.advanced_timeout_outcome(),
        }
    } else {
        TestOutcome::PinVerified
    };
    let _ = timeout(
        CLOSE_LIMIT,
        client.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    result
}

async fn perform(req: Request, gate: &TestGate) -> TestOutcome {
    match req {
        Request::Discover(a, proxy, credential) => {
            discover(a, proxy, credential, gate, config()).await
        }
        Request::Verify(address, pin, proxy, credential) => {
            pinned(address, pin, None, proxy, credential, gate).await
        }
        Request::Login(t, inputs) => {
            pinned(
                t.address,
                t.host_key,
                Some((t.user, t.auth, inputs.ssh)),
                t.proxy,
                inputs.proxy,
                gate,
            )
            .await
        }
        Request::AdvancedDiscover(address, options) => {
            advanced_discover(address, options, gate).await
        }
        Request::AdvancedVerify(address, pin, options) => {
            advanced_pinned(address, pin, None, options, gate).await
        }
        Request::AdvancedLogin(target, inputs, options) => {
            advanced_pinned(
                target.address,
                target.host_key,
                Some((target.user, target.auth, inputs.ssh)),
                options,
                gate,
            )
            .await
        }
        Request::ProxyLogin(t, s, route) => {
            match connect_proxy(
                &route.proxy,
                &route.destination,
                route.kind,
                route.credential,
                &gate.token,
            )
            .await
            {
                Ok(stream) => {
                    pinned_stream(stream, t.host_key, Some((t.user, t.auth, s)), gate).await
                }
                Err(ProxyError::Cancelled) => TestOutcome::Cancelled,
                Err(error) => TestOutcome::ProxyFailed(error),
            }
        }
    }
}
#[derive(Clone, Copy, Default)]
struct Phase {
    cancelled: bool,
    key_read_started: bool,
    auth_started: bool,
    advanced_auth_phase: bool,
    advanced_auth_submitted: bool,
}
#[derive(Clone, Default)]
pub(super) struct TestGate {
    state: Arc<Mutex<Phase>>,
    token: CancellationToken,
}
impl TestGate {
    pub(super) fn permit_key_read(&self) -> bool {
        let mut s = self.state.lock().expect("test gate");
        if s.cancelled || s.key_read_started {
            return false;
        }
        s.key_read_started = true;
        true
    }
    pub(super) fn permit_auth(&self) -> bool {
        let mut s = self.state.lock().expect("test gate");
        if s.cancelled || s.auth_started {
            return false;
        }
        s.auth_started = true;
        true
    }
    fn enter_advanced_auth_phase(&self) -> bool {
        let mut state = self.state.lock().expect("test gate");
        if state.cancelled || state.advanced_auth_phase {
            return false;
        }
        state.advanced_auth_phase = true;
        true
    }
    pub(super) fn mark_advanced_auth_submitted(&self) -> bool {
        let mut state = self.state.lock().expect("test gate");
        if state.cancelled
            || !state.advanced_auth_phase
            || !state.auth_started
            || state.advanced_auth_submitted
        {
            return false;
        }
        state.advanced_auth_submitted = true;
        true
    }
    fn cancelled(&self) -> bool {
        self.state.lock().expect("test gate").cancelled
    }
    fn advanced_cancel_outcome(&self) -> TestOutcome {
        if self
            .state
            .lock()
            .expect("test gate")
            .advanced_auth_submitted
        {
            TestOutcome::AdvancedCancelledPossiblySubmitted
        } else {
            TestOutcome::AdvancedCancelledBeforeAuth
        }
    }
    fn advanced_timeout_outcome(&self) -> TestOutcome {
        let state = self.state.lock().expect("test gate");
        if state.advanced_auth_submitted {
            TestOutcome::AdvancedAuthTimedOutPossiblySubmitted
        } else if state.advanced_auth_phase {
            TestOutcome::AdvancedAuthTimedOutBeforeRequest
        } else {
            TestOutcome::AdvancedConnectTimedOut
        }
    }
    fn cancel(&self) {
        self.state.lock().expect("test gate").cancelled = true;
        self.token.cancel();
    }
}
pub struct TestTask {
    gate: TestGate,
    reply: oneshot::Receiver<TestOutcome>,
    finished: bool,
}
impl TestTask {
    pub fn cancel(&self) {
        self.gate.cancel();
    }
    pub fn poll(&mut self) -> Option<TestOutcome> {
        if self.finished {
            return None;
        }
        let result = match self.reply.try_recv() {
            Ok(r) => Some(r),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(TestOutcome::WorkerUnavailable),
        };
        self.finished = result.is_some();
        result
    }
}
impl Drop for TestTask {
    fn drop(&mut self) {
        self.gate.cancel();
    }
}
static TEST_BUSY: AtomicBool = AtomicBool::new(false);
struct WorkerPermit;
impl WorkerPermit {
    fn acquire() -> io::Result<Self> {
        TEST_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "上一连接测试尚未退出。"))
    }
}
impl Drop for WorkerPermit {
    fn drop(&mut self) {
        TEST_BUSY.store(false, Ordering::Release);
    }
}
fn begin(req: Request) -> io::Result<TestTask> {
    let advanced = req.advanced();
    let limit = advanced.map_or(TEST_LIMIT, |options| {
        options.connect_timeout() + options.auth_timeout() + CLOSE_LIMIT * 3
    });
    let permit = WorkerPermit::acquire()?;
    let gate = TestGate::default();
    let g = gate.clone();
    let (tx, reply) = oneshot::channel();
    // Dedicated runtime drop aborts library session tasks on handshake cancellation; UI never joins.
    std::thread::Builder::new()
        .name("nexaterm-ssh-test".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(_) => {
                    drop(permit);
                    let _ = tx.send(TestOutcome::WorkerUnavailable);
                    return;
                }
            };
            let result = runtime.block_on(async {
                tokio::select! {biased;
                    _=g.token.cancelled()=>if advanced.is_some() {
                        g.advanced_cancel_outcome()
                    } else { TestOutcome::Cancelled },
                    r=timeout(limit,perform(req,&g))=>r.unwrap_or_else(|_| if advanced.is_some() {
                        g.advanced_timeout_outcome()
                    } else { TestOutcome::TimedOut }),
                }
            });
            if matches!(
                result,
                TestOutcome::TimedOut
                    | TestOutcome::AdvancedConnectTimedOut
                    | TestOutcome::AdvancedAuthTimedOutBeforeRequest
                    | TestOutcome::AdvancedAuthTimedOutPossiblySubmitted
            ) {
                g.cancel();
            }
            drop(runtime); // permit remains held even if a pathological local I/O stalls teardown
            drop(permit);
            let _ = tx.send(result);
        })?;
    Ok(TestTask {
        gate,
        reply,
        finished: false,
    })
}
/// Explicit advanced-only direct diagnostics. No shell or other channel,
/// no encoding probe, and never the old default connection policy.
pub fn discover_advanced_host(profile: &Profile) -> io::Result<TestTask> {
    let options = profile.advanced_diagnostic_options()?;
    begin(Request::AdvancedDiscover(profile.address.clone(), options))
}

pub fn verify_advanced_host(profile: &Profile) -> io::Result<TestTask> {
    let options = profile.advanced_diagnostic_options()?;
    let pin = profile
        .host_key
        .parse::<Fingerprint>()
        .ok()
        .filter(|pin| pin.is_sha256())
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "请输入可信 SHA256 主机指纹。")
        })?;
    begin(Request::AdvancedVerify(
        profile.address.clone(),
        pin,
        options,
    ))
}

pub fn test_advanced_login_with_inputs(
    profile: &Profile,
    inputs: AttemptInputs,
) -> io::Result<TestTask> {
    let (target, options) = profile.advanced_diagnostic_target()?;
    if !super::accepts_advanced_direct(&target, &inputs, options) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "高级 SSH 诊断的连接或认证输入无效。",
        ));
    }
    begin(Request::AdvancedLogin(target, inputs, options))
}

pub fn discover_host(address: &str) -> io::Result<TestTask> {
    discover_host_routed(address, None)
}

pub fn discover_host_routed(address: &str, proxy: Option<&ProxyRoute>) -> io::Result<TestTask> {
    discover_host_routed_with_credential(address, proxy, None)
}

pub fn discover_host_routed_with_credential(
    address: &str,
    proxy: Option<&ProxyRoute>,
    credential: Option<ProxyCredential>,
) -> io::Result<TestTask> {
    if !crate::profiles::valid_address(address) || proxy.is_some_and(|p| p.validate().is_err()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请输入主机:端口或 [IPv6]:端口。",
        ));
    }
    begin(Request::Discover(
        address.into(),
        proxy.cloned(),
        credential,
    ))
}
pub fn verify_host(address: &str, pin: Fingerprint) -> io::Result<TestTask> {
    verify_host_routed(address, pin, None)
}

pub fn verify_host_routed(
    address: &str,
    pin: Fingerprint,
    proxy: Option<&ProxyRoute>,
) -> io::Result<TestTask> {
    verify_host_routed_with_credential(address, pin, proxy, None)
}
pub fn verify_host_routed_with_credential(
    address: &str,
    pin: Fingerprint,
    proxy: Option<&ProxyRoute>,
    credential: Option<ProxyCredential>,
) -> io::Result<TestTask> {
    if !crate::profiles::valid_address(address)
        || !pin.is_sha256()
        || proxy.is_some_and(|p| p.validate().is_err())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请输入有效地址及可信 SHA256 主机指纹。",
        ));
    }
    begin(Request::Verify(
        address.into(),
        pin,
        proxy.cloned(),
        credential,
    ))
}
fn login_target(profile: &Profile, secret: &Option<TestSecret>) -> io::Result<Target> {
    let target = profile.target()?;
    if matches!(
        (&target.auth, secret),
        (TargetAuth::PrivateKey(_), Some(TestSecret::Password(_)))
            | (TargetAuth::Password, Some(TestSecret::Passphrase(_)))
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "认证方式已变化。",
        ));
    }
    Ok(target)
}

pub fn test_login(profile: &Profile, secret: Option<TestSecret>) -> io::Result<TestTask> {
    let target = login_target(profile, &secret)?;
    begin(Request::Login(
        target,
        AttemptInputs::from_ssh(secret.map(TestSecret::into_attempt)),
    ))
}
pub fn test_login_with_inputs(profile: &Profile, inputs: AttemptInputs) -> io::Result<TestTask> {
    let target = profile.target()?;
    if matches!(
        (&target.auth, &inputs.ssh),
        (TargetAuth::PrivateKey(_), Some(AttemptSecret::Password(_)))
            | (TargetAuth::Password, Some(AttemptSecret::KeyPassphrase(_)))
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "认证方式已变化。",
        ));
    }
    begin(Request::Login(target, inputs))
}

/// Explicit single proxy handshake then the same trusted host pin and
/// selected SSH auth. No direct fallback, PTY, SFTP, exec, or persisted secret.
pub fn test_login_through_proxy(
    profile: &Profile,
    secret: Option<TestSecret>,
    proxy: ProxyEndpoint,
    kind: ProxyKind,
    credential: Option<ProxyCredential>,
) -> io::Result<TestTask> {
    let target = login_target(profile, &secret)?;
    if target.proxy.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "连接已配置代理，不能静默覆盖。",
        ));
    }
    let destination = ProxyEndpoint::from_address(&target.address)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    begin(Request::ProxyLogin(
        target,
        secret.map(TestSecret::into_attempt),
        Box::new(ProxyLoginRoute {
            proxy,
            destination,
            kind,
            credential,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advanced_receipt_phase_distinguishes_timeout_or_cancel_before_and_after_submission() {
        let gate = TestGate::default();
        assert_eq!(
            gate.advanced_timeout_outcome(),
            TestOutcome::AdvancedConnectTimedOut
        );
        assert_eq!(
            gate.advanced_cancel_outcome(),
            TestOutcome::AdvancedCancelledBeforeAuth
        );
        assert!(gate.enter_advanced_auth_phase());
        assert_eq!(
            gate.advanced_timeout_outcome(),
            TestOutcome::AdvancedAuthTimedOutBeforeRequest
        );
        assert!(gate.permit_auth());
        assert_eq!(
            gate.advanced_cancel_outcome(),
            TestOutcome::AdvancedCancelledBeforeAuth
        );
        assert!(gate.mark_advanced_auth_submitted());
        assert_eq!(
            gate.advanced_timeout_outcome(),
            TestOutcome::AdvancedAuthTimedOutPossiblySubmitted
        );
        assert_eq!(
            gate.advanced_cancel_outcome(),
            TestOutcome::AdvancedCancelledPossiblySubmitted
        );
        assert!(!gate.mark_advanced_auth_submitted());
        let cancelled = TestGate::default();
        assert!(cancelled.enter_advanced_auth_phase() && cancelled.permit_auth());
        cancelled.cancel();
        assert!(!cancelled.mark_advanced_auth_submitted());
        assert_eq!(
            cancelled.advanced_cancel_outcome(),
            TestOutcome::AdvancedCancelledBeforeAuth
        );
    }

    #[test]
    fn cancellation_linearizes_before_each_sensitive_phase() {
        let early = TestGate::default();
        early.cancel();
        assert!(!early.permit_key_read());
        assert!(!early.permit_auth());
        let middle = TestGate::default();
        assert!(middle.permit_key_read());
        assert!(!middle.permit_key_read());
        middle.cancel();
        assert!(!middle.permit_auth());
        let after = TestGate::default();
        assert!(after.permit_auth());
        assert!(!after.permit_auth());
        after.cancel();
        assert!(!after.permit_key_read());
    }
}
