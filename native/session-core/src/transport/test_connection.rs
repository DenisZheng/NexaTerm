use super::{CLOSE_LIMIT, Pin, StartError};
use crate::{
    AttemptInputs, AttemptSecret, Fingerprint, KeyPassphrase, SshPassword, Target, TargetAuth,
    profiles::Profile,
    proxy::{ProxyCredential, ProxyEndpoint, ProxyError, ProxyKind, ProxyRoute, connect_proxy},
};
use russh::{
    Disconnect, client,
    keys::{HashAlg, ssh_key::PublicKey},
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpStream, sync::oneshot, time::timeout};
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
    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        *self.0.lock().expect("host observation") = Some(key.fingerprint(HashAlg::Sha256));
        Ok(false) // ANY observed key rejected; no bypass/no auth.
    }
}
fn config() -> Arc<client::Config> {
    Arc::new(client::Config {
        nodelay: true,
        ..Default::default()
    })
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
) -> TestOutcome {
    let s = match stream(&address, proxy.as_ref(), credential, gate).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let observer = Observe::default();
    let result = client::connect_stream(config(), s, observer.clone()).await;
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
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected,
        rejected: rejected.clone(),
        remote_forward: None,
        x11: None,
    };
    let mut client = match client::connect_stream(config(), s, pin).await {
        Ok(c) => c,
        Err(_) => {
            return rejected
                .lock()
                .expect("rejected host key")
                .as_ref()
                .copied()
                .map_or(TestOutcome::HandshakeFailed, TestOutcome::PinMismatch);
        }
    };
    let result = if let Some((user, auth, secret)) = login {
        // Refactor existing authenticate into common authenticate_with_guard, see next section.
        match super::authenticate_with_guard(&mut client, user, auth, secret, Some(gate)).await {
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
            Err(StartError::Failed(e)) => TestOutcome::AuthFailed(e),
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
        Request::Discover(a, proxy, credential) => discover(a, proxy, credential, gate).await,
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
                    _=g.token.cancelled()=>TestOutcome::Cancelled,
                    r=timeout(TEST_LIMIT,perform(req,&g))=>r.unwrap_or(TestOutcome::TimedOut),
                }
            });
            if matches!(result, TestOutcome::TimedOut) {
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
