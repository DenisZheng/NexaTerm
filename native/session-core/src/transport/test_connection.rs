use super::{CLOSE_LIMIT, Pin, StartError};
use crate::{
    AttemptSecret, Fingerprint, KeyPassphrase, SshPassword, Target, TargetAuth, profiles::Profile,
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
    Discover(String),
    Verify(String, Fingerprint),
    Login(Target, Option<AttemptSecret>),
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
async fn stream(address: &str) -> Result<TcpStream, TestOutcome> {
    let s = TcpStream::connect(address)
        .await
        .map_err(|_| TestOutcome::TcpFailed)?;
    let _ = s.set_nodelay(true);
    Ok(s)
}
async fn discover(address: String) -> TestOutcome {
    let s = match stream(&address).await {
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
    gate: &TestGate,
) -> TestOutcome {
    let s = match stream(&address).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected,
        rejected: rejected.clone(),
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
        Request::Discover(a) => discover(a).await,
        Request::Verify(address, pin) => pinned(address, pin, None, gate).await,
        Request::Login(t, s) => {
            pinned(t.address, t.host_key, Some((t.user, t.auth, s)), gate).await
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
    if !crate::profiles::valid_address(address) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请输入主机:端口或 [IPv6]:端口。",
        ));
    }
    begin(Request::Discover(address.into()))
}
pub fn verify_host(address: &str, pin: Fingerprint) -> io::Result<TestTask> {
    if !crate::profiles::valid_address(address) || !pin.is_sha256() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "请输入有效地址及可信 SHA256 主机指纹。",
        ));
    }
    begin(Request::Verify(address.into(), pin))
}
pub fn test_login(profile: &Profile, secret: Option<TestSecret>) -> io::Result<TestTask> {
    let target = profile.target()?;
    if matches!(
        (&target.auth, &secret),
        (TargetAuth::PrivateKey(_), Some(TestSecret::Password(_)))
            | (TargetAuth::Password, Some(TestSecret::Passphrase(_)))
    ) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "认证方式已变化。",
        ));
    }
    begin(Request::Login(target, secret.map(TestSecret::into_attempt)))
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
