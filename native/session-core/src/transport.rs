use std::{
    future::{Future, poll_fn},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::{Duration, Instant},
};

use russh::{
    Channel, ChannelMsg, Disconnect, MethodKind,
    client::{self, AuthResult},
    keys::{
        HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key,
        ssh_key::Kdf,
    },
};
use terminal_runtime::{Frame, Terminal, Viewport};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{MissedTickBehavior, interval, timeout},
};

use crate::{
    AttemptInputs, AttemptSecret, Fingerprint, Input, KeyPassphrase, PasteError, RemoteDirectories,
    Status, Target, TargetAuth,
    ephemeral_proxy_transfer::{EphemeralProxyTransfer, TransferPhase},
    proxy::{ProxyAuthMode, ProxyError},
    remote_cwd::Observer,
    terminal_encoding::{MAX_WIRE_CHUNK, OutputDecoder, TerminalEncoding},
};

mod jump;
pub mod local_forward;
mod private_key;
mod test_connection;
mod vault_password;
mod x11_transport;
pub use test_connection::{
    TestOutcome, TestSecret, TestTask, discover_advanced_host, discover_host, discover_host_routed,
    discover_host_routed_with_credential, test_advanced_login_with_inputs, test_login,
    test_login_through_proxy, test_login_with_inputs, verify_advanced_host, verify_host,
    verify_host_routed, verify_host_routed_with_credential,
};
pub use vault_password::{VaultPasswordOutcome, test_saved_vault_password};
pub use x11_transport::ReviewedAttempt as ReviewedX11Attempt;

const START_LIMIT: Duration = Duration::from_secs(20);
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const INITIAL_CWD_LIMIT: Duration = Duration::from_millis(3400);
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

struct Pin {
    expected: Fingerprint,
    rejected: Arc<Mutex<Option<Fingerprint>>>,
    remote_forward: Option<local_forward::remote::RemoteDispatch>,
    x11: Option<x11_transport::IncomingDispatch>,
}

impl Pin {
    async fn accepts_rekey(
        &mut self,
        presented: &PublicKeyOrCertificate,
        previous: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, russh::Error> {
        if presented != previous {
            return Ok(false);
        }
        <Self as client::Handler>::check_server_key(self, presented).await
    }
}

impl client::Handler for Pin {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        // This application pins a bare public key, not a CA or certificate.
        let PublicKeyOrCertificate::PublicKey { key, .. } = presented else {
            return Ok(false);
        };
        let actual = key.fingerprint(HashAlg::Sha256);
        if self.expected == actual {
            Ok(true)
        } else {
            *self.rejected.lock().unwrap() = Some(actual);
            Ok(false)
        }
    }

    async fn check_server_key_rekey(
        &mut self,
        identity: client::RekeyServerKey<'_>,
    ) -> std::result::Result<bool, Self::Error> {
        // Reject rotation, never silently convert a certificate to a bare key.
        self.accepts_rekey(identity.presented, identity.previous)
            .await
    }

    async fn server_channel_open_x11(
        &mut self,
        channel: Channel<client::Msg>,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        // 0.67 rejects by default if the open handle is dropped.
        if let Some(dispatch) = &self.x11 {
            dispatch.offer(channel, reply).await;
        }
        Ok(())
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        // Accept only the exact active registration and bounded queue slot.
        if let Some(dispatch) = &self.remote_forward {
            dispatch
                .offer(channel, connected_address, connected_port, reply)
                .await;
        }
        Ok(())
    }
}

type SshChannel = Channel<client::Msg>;
type SshClient = client::Handle<Pin>;
type Result<T> = std::result::Result<T, String>;

enum StartError {
    PassphraseRequired,
    PassphraseRejected,
    PasswordRequired,
    PasswordRejected,
    ProxyCredentialRequired,
    ProxyCredentialRejected,
    Failed(String),
}

impl From<String> for StartError {
    fn from(value: String) -> Self {
        Self::Failed(value)
    }
}

impl From<&str> for StartError {
    fn from(value: &str) -> Self {
        Self::Failed(value.into())
    }
}

const MAX_KEY_BYTES: u64 = 1024 * 1024;
// 同步 KDF 在后台连接线程运行，限制本地文件可请求的计算量。
const MAX_OPENSSH_ROUNDS: u32 = 256;

async fn load_key(
    identity: &std::path::Path,
    passphrase: Option<KeyPassphrase>,
) -> std::result::Result<PrivateKey, StartError> {
    let unreadable = || StartError::from("无法读取本地 SSH 私钥。");
    // This runs only after the trusted host-key check. Use the existing
    // non-following/nonblocking ordinary file opener; no stat→FIFO open race.
    let path = identity.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || {
        crate::sftp::read_local_regular_bounded(&path, MAX_KEY_BYTES)
    })
    .await
    .map_err(|_| unreadable())?
    .map_err(|_| unreadable())?;
    let contents = std::str::from_utf8(&bytes).map_err(|_| unreadable())?;
    if private_key::looks_like_ppk(contents) {
        return private_key::load_ppk(contents, passphrase);
    }
    if let Ok(key) = PrivateKey::from_openssh(contents.trim()) {
        return match (key.is_encrypted(), passphrase) {
            (false, None) => Ok(key),
            // 不允许改成一个并未使用本次口令的私钥。
            (false, Some(_)) => Err(StartError::from("私钥已变更，请取消后重新打开连接。")),
            (true, supplied) => {
                if !matches!(
                    key.kdf(),
                    Kdf::Bcrypt {
                        rounds: 1..=MAX_OPENSSH_ROUNDS,
                        ..
                    }
                ) {
                    return Err(StartError::from("不支持此 OpenSSH 私钥的加密参数。"));
                }
                let phrase = supplied.ok_or(StartError::PassphraseRequired)?;
                key.decrypt(phrase.0.as_bytes())
                    .map_err(|_| StartError::PassphraseRejected)
            }
        };
    }
    if passphrase.is_some() {
        return Err(StartError::from(
            "私钥已变更或格式不受支持，请取消后重新打开连接。",
        ));
    }
    // 既有的其它无口令格式仍使用 russh 的读取规则。
    decode_secret_key(contents, None)
        .map_err(|_| StartError::from("无法读取私钥。仅支持已知 OpenSSH/PPK 格式的单次口令。"))
}

async fn authenticate(
    connection: &mut SshClient,
    user: String,
    auth: TargetAuth,
    secret: Option<AttemptSecret>,
) -> std::result::Result<(), StartError> {
    authenticate_with_guard(connection, user, auth, secret, None).await
}

async fn authenticate_with_guard(
    connection: &mut SshClient,
    user: String,
    auth: TargetAuth,
    secret: Option<AttemptSecret>,
    guard: Option<&test_connection::TestGate>,
) -> std::result::Result<(), StartError> {
    authenticate_budgeted(connection, user, auth, secret, guard, None, None).await
}

struct AuthBudget {
    deadline: tokio::time::Instant,
    submitted: AtomicBool,
}
impl AuthBudget {
    fn expired(&self) -> bool {
        tokio::time::Instant::now() >= self.deadline
    }
    fn timeout_error(&self) -> StartError {
        if self.submitted.load(Ordering::Acquire) {
            StartError::from("SSH 认证超时，认证请求可能已发出；连接已停止，未重试。")
        } else {
            StartError::from("SSH 认证超时，未启动认证请求。")
        }
    }
    fn check(&self) -> std::result::Result<(), StartError> {
        if self.expired() {
            Err(self.timeout_error())
        } else {
            Ok(())
        }
    }
    fn admit(&self) -> std::result::Result<(), StartError> {
        self.check()?;
        self.submitted.store(true, Ordering::Release);
        Ok(())
    }
}
// The check precedes every poll which could transfer a credential to
// the russh task. Once russh accepted it, cancelling the caller cannot
// retract the request; the receipt deliberately remains possibly submitted.
async fn guarded_auth_poll<F: Future>(
    future: F,
    transfer: Option<&EphemeralProxyTransfer>,
) -> std::result::Result<F::Output, StartError> {
    if transfer.is_none() {
        return Ok(future.await);
    }
    tokio::pin!(future);
    poll_fn(|cx| {
        if transfer.is_some_and(|guard| !guard.current()) {
            return Poll::Ready(Err(
                "单次高级代理凭据审核已撤销，认证可能已提交；未重试。".into()
            ));
        }
        future.as_mut().poll(cx).map(Ok)
    })
    .await
}

async fn authenticate_budgeted(
    connection: &mut SshClient,
    user: String,
    auth: TargetAuth,
    secret: Option<AttemptSecret>,
    guard: Option<&test_connection::TestGate>,
    budget: Option<&AuthBudget>,
    ephemeral: Option<&EphemeralProxyTransfer>,
) -> std::result::Result<(), StartError> {
    if ephemeral.is_some_and(|g| !g.current()) {
        return Err("单次高级代理凭据审核已撤销，未启动 SSH 认证。".into());
    }
    if let Some(budget) = budget {
        budget.check()?;
    }
    match (auth, secret) {
        (TargetAuth::PrivateKey(identity), phrase) => {
            let phrase = match phrase {
                Some(AttemptSecret::KeyPassphrase(phrase)) => Some(phrase),
                None => None,
                _ => return Err("认证方式已变化，请重新打开连接。".into()),
            };
            if ephemeral.is_some_and(|g| !g.current()) {
                return Err("单次高级代理凭据审核已撤销，未读取私钥。".into());
            }
            if guard.is_some_and(|g| !g.permit_key_read()) {
                return Err("连接测试已取消。".into());
            }
            let key = guarded_auth_poll(load_key(&identity, phrase), ephemeral).await??;
            // 解密是同步计算；让期间到达的取消/期限先于认证请求。
            tokio::task::yield_now().await;
            if let Some(budget) = budget {
                budget.check()?;
            }
            let hash = connection
                .best_supported_rsa_hash()
                .await
                .map_err(|_| "无法确定 RSA 认证算法。")?
                .flatten();
            if guard.is_some_and(|g| !g.permit_auth()) {
                return Err("连接测试已取消。".into());
            }
            if let Some(budget) = budget {
                budget.admit()?;
                if let Some(guard) = guard {
                    if !guard.mark_advanced_auth_submitted() {
                        return Err("连接测试已取消。".into());
                    }
                    // Recheck after acquiring the test receipt gate; the
                    // deadline cannot be extended by even a blocked guard.
                    budget.check()?;
                }
            }
            if ephemeral.is_some_and(|g| !g.admit_ssh_handoff()) {
                return Err("单次高级代理凭据审核已撤销，SSH 认证可能已提交；未重试。".into());
            }
            let result = guarded_auth_poll(
                connection
                    .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash)),
                ephemeral,
            )
            .await?
            .map_err(|_| "SSH 公钥认证失败。")?;
            if result.success() {
                Ok(())
            } else {
                Err("SSH 公钥认证被服务器拒绝。".into())
            }
        }
        (TargetAuth::Password, None) => Err(StartError::PasswordRequired),
        (TargetAuth::Password, Some(AttemptSecret::Password(password))) => {
            // 只尝试选择的 SSH password 方法，不尝试 none、键盘交互或密钥。
            if guard.is_some_and(|g| !g.permit_auth()) {
                return Err("连接测试已取消。".into());
            }
            if let Some(budget) = budget {
                budget.admit()?;
                if let Some(guard) = guard {
                    if !guard.mark_advanced_auth_submitted() {
                        return Err("连接测试已取消。".into());
                    }
                    // Recheck after acquiring the test receipt gate; the
                    // deadline cannot be extended by even a blocked guard.
                    budget.check()?;
                }
            }
            if ephemeral.is_some_and(|g| !g.admit_ssh_handoff()) {
                return Err("单次高级代理凭据审核已撤销，SSH 认证可能已提交；未重试。".into());
            }
            let result = guarded_auth_poll(
                connection.authenticate_password(user, password.into_protocol_secret()),
                ephemeral,
            )
            .await?
            .map_err(|_| "SSH 密码认证未完成。")?;
            password_result(result)
        }
        (TargetAuth::Password, Some(AttemptSecret::KeyPassphrase(_))) => {
            Err("认证方式已变化，请重新打开连接。".into())
        }
    }
}

fn password_result(result: AuthResult) -> std::result::Result<(), StartError> {
    match result {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            partial_success: true,
            ..
        } => Err("服务器需要额外的认证步骤，当前原生版不支持。".into()),
        AuthResult::Failure {
            remaining_methods, ..
        } if !remaining_methods.contains(&MethodKind::Password) => {
            Err("服务器未提供可继续使用的 SSH 密码认证；不自动尝试其他方式。".into())
        }
        AuthResult::Failure { .. } => Err(StartError::PasswordRejected),
    }
}

fn proxy_start_error(mode: ProxyAuthMode, error: ProxyError) -> StartError {
    match error {
        ProxyError::CredentialRequired => StartError::ProxyCredentialRequired,
        ProxyError::AuthenticationRejected
        | ProxyError::MethodRejected
        | ProxyError::HttpRejected(407)
            if mode == ProxyAuthMode::UserPassword =>
        {
            StartError::ProxyCredentialRejected
        }
        e => StartError::Failed(format!("代理连接失败：{e}；未尝试直连。")),
    }
}

/// Validate method/credential presence without touching sockets, file paths,
/// credentials from another owner, or a local forwarding listener.
fn validate_attempt_inputs(
    target: &Target,
    inputs: &AttemptInputs,
) -> std::result::Result<(), StartError> {
    if matches!(
        (&target.auth, &inputs.ssh),
        (TargetAuth::Password, Some(AttemptSecret::KeyPassphrase(_)))
            | (TargetAuth::PrivateKey(_), Some(AttemptSecret::Password(_)))
    ) {
        return Err("SSH 认证方式已变化。".into());
    }
    if let Some(route) = &target.proxy {
        route
            .validate_credential(inputs.proxy.as_ref())
            .map_err(|e| proxy_start_error(route.auth_mode, e))?;
    } else if inputs.proxy.is_some() {
        return Err("直连不接受代理凭据；未发起连接。".into());
    }
    Ok(())
}

// Authenticated transport without any PTY, shell, SFTP or exec channels.
async fn connect_authenticated(
    target: Target,
    inputs: AttemptInputs,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::result::Result<SshClient, StartError> {
    connect_authenticated_with_remote(target, inputs, None, cancel).await
}

async fn connect_authenticated_with_remote(
    target: Target,
    inputs: AttemptInputs,
    remote_forward: Option<local_forward::remote::RemoteDispatch>,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::result::Result<SshClient, StartError> {
    connect_authenticated_with_dispatches(target, inputs, remote_forward, None, cancel).await
}

async fn connect_authenticated_with_dispatches(
    target: Target,
    inputs: AttemptInputs,
    remote_forward: Option<local_forward::remote::RemoteDispatch>,
    x11: Option<x11_transport::IncomingDispatch>,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::result::Result<SshClient, StartError> {
    validate_attempt_inputs(&target, &inputs)?;
    if cancel.is_cancelled() {
        return Err("连接已取消。".into());
    }
    let AttemptInputs { proxy, ssh } = inputs;
    let mut connection = connect_pinned(
        &target,
        proxy,
        Duration::from_secs(15),
        remote_forward,
        x11,
        cancel,
        None,
    )
    .await?;

    // 每次握手的可信指纹核验均先于读取私钥或消费密码。
    if let Err(error) = authenticate(&mut connection, target.user, target.auth, ssh).await {
        let _ = timeout(
            CLOSE_LIMIT,
            connection.disconnect(Disconnect::ByApplication, "", ""),
        )
        .await;
        return Err(error);
    }

    Ok(connection)
}

pub(super) fn accepts_advanced_direct(
    target: &Target,
    inputs: &AttemptInputs,
    options: crate::ssh_advanced::AdvancedOptions,
) -> bool {
    target.proxy.is_none()
        && inputs.proxy.is_none()
        && accepts_advanced_common(target, inputs, options)
}
pub(super) fn accepts_advanced_proxy(
    target: &Target,
    inputs: &AttemptInputs,
    options: crate::ssh_advanced::AdvancedOptions,
) -> bool {
    target.proxy.is_some()
        && crate::proxy::ProxyEndpoint::from_address(&target.address).is_ok()
        && accepts_advanced_common(target, inputs, options)
}
fn accepts_advanced_common(
    target: &Target,
    inputs: &AttemptInputs,
    options: crate::ssh_advanced::AdvancedOptions,
) -> bool {
    options.encoding().supported()
        && crate::profiles::valid_address(&target.address)
        && target.host_key.is_sha256()
        && !target.user.is_empty()
        && !target.user.contains([':', '/'])
        && !target
            .user
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        && validate_attempt_inputs(target, inputs).is_ok()
}
fn pinned_client_config(keepalive: Duration) -> Arc<client::Config> {
    let mut config = client::Config::default();
    config.keepalive_interval = Some(keepalive);
    config.nodelay = true;
    Arc::new(config)
}

// Shared pinned handshake only. Legacy, proxy, and reviewed routes retain
// their original keepalive/default and handshake/auth ordering.
async fn connect_pinned(
    target: &Target,
    proxy: Option<crate::proxy::ProxyCredential>,
    keepalive: Duration,
    remote_forward: Option<local_forward::remote::RemoteDispatch>,
    x11: Option<x11_transport::IncomingDispatch>,
    cancel: &tokio_util::sync::CancellationToken,
    transfer: Option<&EphemeralProxyTransfer>,
) -> std::result::Result<SshClient, StartError> {
    let config = pinned_client_config(keepalive);
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected: target.host_key,
        rejected: rejected.clone(),
        remote_forward,
        x11,
    };
    let result = if let Some(route) = target.proxy.as_ref() {
        let stream = match transfer {
            Some(transfer) => {
                route
                    .stream_guarded(&target.address, proxy, cancel, Some(transfer))
                    .await
            }
            None => route.stream(&target.address, proxy, cancel).await,
        }
        .map_err(|e| proxy_start_error(route.auth_mode, e))?;
        client::connect_stream(config, stream, pin).await
    } else {
        client::connect(config, target.address.as_str(), pin).await
    };
    result
        .map_err(|_| match rejected.lock().unwrap().as_ref() {
            Some(actual) => format!("主机指纹不匹配，已拒绝登录。服务器返回：{actual}"),
            None => "SSH 握手失败，请核对地址、端口和服务器算法。".into(),
        })
        .map_err(StartError::from)
}

async fn connect_advanced(
    target: Target,
    inputs: AttemptInputs,
    options: crate::ssh_advanced::AdvancedOptions,
    via_proxy: bool,
    cancel: &tokio_util::sync::CancellationToken,
    transfer: Option<&EphemeralProxyTransfer>,
) -> std::result::Result<SshClient, StartError> {
    // Explicit route selection, never infer or fall back to a different route.
    let admitted = if via_proxy {
        accepts_advanced_proxy(&target, &inputs, options)
    } else {
        accepts_advanced_direct(&target, &inputs, options)
    };
    if !admitted {
        return Err("高级 SSH 路由、可信指纹、编码或凭据不匹配；未发起连接。".into());
    }
    if cancel.is_cancelled() || transfer.is_some_and(|guard| !guard.current()) {
        return Err("连接已取消。".into());
    }
    let AttemptInputs { proxy, ssh } = inputs;
    let handshake_timeout = if via_proxy {
        "代理连接或 SSH 握手超时，SSH 认证未启动；代理协商可能已发出，未重试。"
    } else {
        "SSH 连接或握手超时，未启动认证。"
    };
    let deadline = tokio::time::Instant::now() + options.connect_timeout();
    let opened = tokio::time::timeout_at(
        deadline,
        connect_pinned(
            &target,
            proxy,
            options.keepalive_interval(),
            None,
            None,
            cancel,
            transfer,
        ),
    )
    .await;
    let mut connection = match opened {
        Ok(Ok(connection)) if tokio::time::Instant::now() < deadline => connection,
        Ok(Ok(connection)) => {
            let _ = timeout(
                CLOSE_LIMIT,
                connection.disconnect(Disconnect::ByApplication, "", ""),
            )
            .await;
            return Err(handshake_timeout.into());
        }
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err(handshake_timeout.into()),
    };
    if cancel.is_cancelled() || transfer.is_some_and(|guard| !guard.current()) {
        let _ = timeout(
            CLOSE_LIMIT,
            connection.disconnect(Disconnect::ByApplication, "", ""),
        )
        .await;
        return Err("连接已取消，未启动认证。".into());
    }
    // The host pin has already succeeded; only here may the key/password
    // be touched. A timer cannot interrupt synchronous key decryption,
    // so authenticate_budgeted checks the monotonic deadline at admission.
    let budget = AuthBudget {
        deadline: tokio::time::Instant::now() + options.auth_timeout(),
        submitted: AtomicBool::new(false),
    };
    let authenticated = tokio::time::timeout_at(
        budget.deadline,
        authenticate_budgeted(
            &mut connection,
            target.user,
            target.auth,
            ssh,
            None,
            Some(&budget),
            transfer,
        ),
    )
    .await;
    let result = match authenticated {
        Ok(result) if !budget.expired() => result,
        _ => Err(budget.timeout_error()),
    };
    let result = if transfer.is_some_and(|guard| !guard.current()) {
        Err("单次高级代理审核已撤销，认证可能已提交；连接已停止。".into())
    } else {
        result
    };
    if let Err(error) = result {
        let _ = timeout(
            CLOSE_LIMIT,
            connection.disconnect(Disconnect::ByApplication, "", ""),
        )
        .await;
        return Err(error);
    }
    Ok(connection)
}

pub(super) struct AdvancedProxyAttempt {
    pub(super) target: Target,
    pub(super) inputs: AttemptInputs,
    pub(super) options: crate::ssh_advanced::AdvancedOptions,
    pub(super) transfer: Option<EphemeralProxyTransfer>,
}

pub(super) enum ConnectionRoute {
    Regular(Box<(Target, AttemptInputs, Option<Target>)>),
    AdvancedDirect(Box<(Target, AttemptInputs, crate::ssh_advanced::AdvancedOptions)>),
    AdvancedProxy(Box<AdvancedProxyAttempt>),
    Vault(Box<crate::vault_worker::ReviewedPasswordAttempt>),
    X11(Box<ReviewedX11Attempt>),
}
fn vault_start_error(error: VaultPasswordOutcome) -> StartError {
    use VaultPasswordOutcome::*;
    StartError::Failed(match error {
        Authenticated => "凭据库认证流程状态异常。".into(),
        Rejected => "服务端拒绝本次凭据库密码；不会改用其他认证。".into(),
        ProfileChanged => "保存连接已变化，请重新审核。".into(),
        InvalidReference => "凭据引用无效或已换代，请重新选择。".into(),
        PinMismatch(pin) => format!("主机指纹不匹配，已拒绝登录。服务器返回：{pin}"),
        HandshakeFailed => "SSH 握手失败。".into(),
        CancelledBeforeAuth => "凭据库审核已取消，未启动密码认证。".into(),
        AuthPossiblySubmitted => "凭据库认证可能已发出，连接已停止；未重试。".into(),
    })
}
async fn connect(
    route: ConnectionRoute,
    sizes: &mut watch::Receiver<Viewport>,
    cwd_observer: &mut Observer,
    codec: &mut PtyCodec,
    cancel: &tokio_util::sync::CancellationToken,
) -> std::result::Result<
    (
        jump::SessionOwner,
        SshChannel,
        Terminal,
        Option<crate::vault_worker::PasswordPermit>,
        Option<x11_transport::Session>,
    ),
    StartError,
> {
    let advanced = matches!(
        &route,
        ConnectionRoute::AdvancedDirect(_) | ConnectionRoute::AdvancedProxy(_)
    );
    let (connection, permit, x11) = match route {
        ConnectionRoute::Regular(attempt) => {
            let (target, credentials, parent) = *attempt;
            let connection = if let Some(parent) = parent {
                jump::connect(parent, target, credentials, cancel).await?
            } else {
                jump::SessionOwner::direct(
                    connect_authenticated(target, credentials, cancel).await?,
                )
            };
            (connection, None, None)
        }
        ConnectionRoute::AdvancedDirect(attempt) => {
            let (target, inputs, options) = *attempt;
            let connection = connect_advanced(target, inputs, options, false, cancel, None).await?;
            (jump::SessionOwner::direct(connection), None, None)
        }
        ConnectionRoute::AdvancedProxy(attempt) => {
            let AdvancedProxyAttempt {
                target,
                inputs,
                options,
                transfer,
            } = *attempt;
            let connection =
                connect_advanced(target, inputs, options, true, cancel, transfer.as_ref()).await?;
            (jump::SessionOwner::direct(connection), None, None)
        }
        ConnectionRoute::Vault(attempt) => {
            let (client, permit) = vault_password::connect_reviewed_vault(*attempt, cancel)
                .await
                .map_err(vault_start_error)?;
            (jump::SessionOwner::direct(client), Some(permit), None)
        }
        ConnectionRoute::X11(attempt) => {
            let (target, inputs, pending) = attempt.into_parts();
            // Defense in depth: this slice does not enable X11 over proxy,
            // jump, vault, group/batch or ordinary unaudited routes.
            if target.proxy.is_some()
                || inputs.proxy.is_some()
                || !crate::profiles::valid_address(&target.address)
                || pending.revocation().is_revoked()
            {
                return Err("X11 仅接受当前明确审核的可信直连 SSH；未发起连接。".into());
            }
            let client = connect_authenticated_with_dispatches(
                target,
                inputs,
                None,
                Some(pending.dispatch()),
                cancel,
            )
            .await?;
            (jump::SessionOwner::direct(client), None, Some(pending))
        }
    };
    let opened = if let Some(permit) = &permit {
        let revoked = permit.revoked();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(vault_start_error(VaultPasswordOutcome::AuthPossiblySubmitted)),
            _ = revoked.cancelled() => Err(vault_start_error(VaultPasswordOutcome::AuthPossiblySubmitted)),
            result = open_terminal(&connection, sizes, cwd_observer, codec, None) => result,
        }
    } else if advanced {
        match timeout(
            START_LIMIT,
            open_terminal(&connection, sizes, cwd_observer, codec, x11),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err("SSH 终端通道或 PTY 请求超时。".into()),
        }
    } else {
        open_terminal(&connection, sizes, cwd_observer, codec, x11).await
    };
    match opened {
        Ok((channel, terminal, x11)) => Ok((connection, channel, terminal, permit, x11)),
        Err(error) => {
            connection.close().await;
            Err(error)
        }
    }
}

async fn open_terminal(
    connection: &SshClient,
    sizes: &mut watch::Receiver<Viewport>,
    cwd_observer: &mut Observer,
    codec: &mut PtyCodec,
    x11: Option<x11_transport::Pending>,
) -> std::result::Result<(SshChannel, Terminal, Option<x11_transport::Session>), StartError> {
    let mut channel = connection
        .channel_open_session()
        .await
        .map_err(|_| "服务器未打开 SSH 会话。")?;
    let viewport = *sizes.borrow_and_update();
    channel
        .request_pty(
            true,
            "xterm-256color",
            viewport.columns().into(),
            viewport.rows().into(),
            0,
            0,
            &[],
        )
        .await
        .map_err(|_| "无法请求远端 PTY。")?;
    let mut terminal = Terminal::new(viewport);
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure) => return Err("服务器拒绝 PTY 请求。".into()),
            Some(ChannelMsg::Data { data }) => {
                cwd_observer.before_shell(&data);
                codec.feed(&channel, &mut terminal, &data).await?;
            }
            Some(ChannelMsg::ExtendedData { data, .. }) => {
                codec.feed(&channel, &mut terminal, &data).await?;
            }
            Some(ChannelMsg::Eof) if codec.legacy() => {
                codec.finish(&channel, &mut terminal).await?;
                return Err("SSH 在 PTY 确认前结束输出。".into());
            }
            Some(ChannelMsg::Close) | None => {
                codec.finish(&channel, &mut terminal).await?;
                return Err("SSH 在 PTY 确认前关闭。".into());
            }
            _ => {}
        }
    }
    let x11 = if let Some(pending) = x11 {
        // PTY success already consumed above. No other channel request is
        // outstanding; RFC4254 reply has channel ID only, so serialize X11
        // behind PTY and before shell to bind the observed positive ACK.
        pending.request(&channel).await?;
        let revoked = pending.revocation();
        loop {
            let incoming = tokio::select! {biased;_=revoked.cancelled()=>return Err("X11 转发审核已撤销。".into()),incoming=channel.wait()=>incoming};
            match incoming {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::Failure) => {
                    return Err("服务器拒绝 X11 转发请求；未启动 shell。".into());
                }
                Some(ChannelMsg::Data { data }) => {
                    cwd_observer.before_shell(&data);
                    codec.feed(&channel, &mut terminal, &data).await?;
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    codec.feed(&channel, &mut terminal, &data).await?
                }
                Some(ChannelMsg::Close) | None => return Err("SSH 在 X11 转发确认前关闭。".into()),
                _ => {}
            }
        }
        Some(pending.activate()?)
    } else {
        None
    };
    if channel.request_shell(true).await.is_err() {
        if let Some(owner) = x11 {
            owner.close().await;
        }
        return Err("无法请求远端 shell。".into());
    }
    Ok((channel, terminal, x11))
}

pub(super) struct Inputs {
    pub keys: mpsc::Receiver<Input>,
    pub requests: crate::sftp::Worker,
    pub exec: crate::remote_exec::Worker,
    pub reviewed_input: Option<crate::reviewed_input::Worker>,
    pub display_requests: Option<mpsc::Receiver<crate::live_display::Request>>,
    pub history: mpsc::Receiver<crate::terminal_local::Request>,
    pub cwd: watch::Sender<RemoteDirectories>,
    pub shell_ready: Arc<OnceLock<Instant>>,
    pub output_log: crate::session_log::router::Router,
    pub batch: Option<crate::batch_launch::BatchLaunch>,
}

pub(super) async fn run(
    attempt: ConnectionRoute,
    inputs: Inputs,
    mut sizes: watch::Receiver<Viewport>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    status: &watch::Sender<Status>,
    notices: &watch::Sender<Option<PasteError>>,
    mut cancelled: oneshot::Receiver<()>,
) -> Status {
    let vault = matches!(&attempt, ConnectionRoute::Vault(_));
    let transfer_receipt = match &attempt {
        ConnectionRoute::AdvancedProxy(attempt) => attempt
            .transfer
            .as_ref()
            .map(EphemeralProxyTransfer::receipt),
        _ => None,
    };
    let start_limit = match &attempt {
        ConnectionRoute::AdvancedDirect(attempt) => {
            attempt.2.connect_timeout() + attempt.2.auth_timeout() + START_LIMIT + CLOSE_LIMIT * 3
        }
        ConnectionRoute::AdvancedProxy(attempt) => {
            attempt.options.connect_timeout()
                + attempt.options.auth_timeout()
                + START_LIMIT
                + CLOSE_LIMIT * 3
        }
        _ => START_LIMIT,
    };
    let encoding = match &attempt {
        ConnectionRoute::AdvancedDirect(attempt) => attempt.2.encoding(),
        ConnectionRoute::AdvancedProxy(attempt) => attempt.options.encoding(),
        _ => TerminalEncoding::Utf8,
    };
    let mut codec = match PtyCodec::new(encoding) {
        Ok(codec) => codec,
        Err(error) => return Status::Failed(error),
    };
    let mut cwd_observer = Observer::default();
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = {
        let future = connect(attempt, &mut sizes, &mut cwd_observer, &mut codec, &cancel);
        tokio::pin!(future);
        tokio::select! {
            biased;
            _ = &mut cancelled => {
                if let Some(receipt) = &transfer_receipt {
                    receipt.revoke();
                }
                cancel.cancel();
                if vault {timeout(CLOSE_LIMIT + CLOSE_LIMIT, &mut future).await} else {return Status::Closed(None);}
            },
            _ = async {
                match &transfer_receipt {
                    Some(receipt) => receipt.wait_revoked().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                cancel.cancel();
                let phase = transfer_receipt.as_ref().expect("revocation receipt").snapshot().phase;
                return Status::Failed(match phase {
                    TransferPhase::NotDispatched => "单次高级代理审核已撤销，未提交代理或 SSH 凭据。",
                    TransferPhase::ProxyPossiblySubmitted => "单次高级代理审核已撤销，代理凭据可能已提交；未提交 SSH 认证。",
                    TransferPhase::SshPossiblySubmitted => "单次高级代理审核已撤销，代理和 SSH 认证可能已提交；未重试。",
                }.into());
            },
            result = timeout(start_limit, &mut future) => result,
        }
    };
    let (connection, mut channel, mut terminal, permit, x11) = match started {
        Ok(Ok(open)) => open,
        Ok(Err(StartError::PassphraseRequired)) => return Status::PassphraseRequired,
        Ok(Err(StartError::PassphraseRejected)) => return Status::PassphraseRejected,
        Ok(Err(StartError::PasswordRequired)) => return Status::PasswordRequired,
        Ok(Err(StartError::PasswordRejected)) => return Status::PasswordRejected,
        Ok(Err(StartError::ProxyCredentialRequired)) => return Status::ProxyCredentialRequired,
        Ok(Err(StartError::ProxyCredentialRejected)) => return Status::ProxyCredentialRejected,
        Ok(Err(StartError::Failed(error))) => return Status::Failed(error),
        Err(_) if vault => {
            return Status::Failed("凭据库连接超时，认证可能已发出；不会重试。".into());
        }
        Err(_) => return Status::Failed("连接、认证或 PTY 请求超时。".into()),
    };

    if cancel.is_cancelled() {
        if let Some(owner) = x11 {
            owner.close().await;
        }
        connection.close().await;
        return Status::Failed("凭据库认证可能已发出，shell 尚未入场；连接停止。".into());
    }
    // Files 只借用已认证的句柄；列表与传输各用独立 SSH 子通道，
    // SFTP 等待服务器确认时 PTY 仍可处理键鼠、回显和 VT 回复。
    let Inputs {
        keys,
        requests,
        exec,
        reviewed_input,
        display_requests,
        history,
        cwd,
        shell_ready,
        output_log,
        batch,
    } = inputs;
    let mut interactive = Interactive {
        keys,
        reviewed_input,
        display_requests,
        history,
        cwd,
        cwd_observer,
        codec,
        shell_ready,
        output_log,
        batch,
        vault_permit: permit,
    };
    let stop = requests.stop.clone();
    let exec_stop = exec.stop.clone();
    let exec = exec.run(&connection);
    tokio::pin!(exec);
    let files = requests.run(&connection);
    tokio::pin!(files);
    let admitted_shell = interactive.shell_ready.clone();
    let (outcome, files_done) = tokio::select! {
        _ = &mut cancelled => (if vault && admitted_shell.get().is_none() {Err("凭据库认证已发出，shell 尚未确认；连接停止。".into())} else {Ok(None)}, false),
        result = pump(&mut channel, &mut terminal, &mut interactive, &mut sizes, &frames, status, notices) => (result, false),
        () = &mut files => (Ok(None), true),
        () = &mut exec => (Ok(None), false),
    };
    // Pump has ended; immediately close reviewed admissions/resolve queued
    // jobs before any bounded SFTP cleanup or disconnect handshake.
    interactive.output_log.close();
    interactive.reviewed_input = None;
    interactive.display_requests = None;
    if let Some(owner) = x11 {
        owner.close().await;
    }
    exec_stop.cancel();
    frames.send_replace(Some(Arc::new(terminal.frame())));
    if !files_done {
        stop.cancel();
        // 清理已确认创建的临时文件；断网时不无限阻塞重连。
        let _ = timeout(CLOSE_LIMIT, files).await;
    }
    connection.close().await;
    match outcome {
        Ok(code) => Status::Closed(code),
        Err(error) => Status::Failed(error),
    }
}

async fn write(channel: &SshChannel, bytes: Vec<u8>) -> Result<()> {
    timeout(WRITE_LIMIT, channel.data_bytes(bytes))
        .await
        .map_err(|_| "SSH 发送超时，会话已断开。")?
        .map_err(|_| "SSH 通道不再接收数据。".into())
}

async fn feed(channel: &SshChannel, terminal: &mut Terminal, data: &[u8]) -> Result<()> {
    let replies = terminal.feed(data);
    if !replies.is_empty() {
        write(channel, replies.concat().into_bytes()).await?;
    }
    Ok(())
}

/// One decoder per reviewed SSH generation, covering pre-PTY/shell bytes
/// and all later Data/ExtendedData. UTF-8 retains the original raw parser path.
struct PtyCodec {
    encoding: TerminalEncoding,
    decoder: Option<OutputDecoder>,
    eof: bool,
}
const DECODE_FAILED: &str = "终端输出无法严格解码，连接已停止；未替换或重试。";
const DECODE_EOF_FAILED: &str = "终端输出在 EOF 时包含不完整编码，连接已停止；未替换或重试。";
impl PtyCodec {
    fn new(encoding: TerminalEncoding) -> Result<Self> {
        let decoder = if encoding == TerminalEncoding::Utf8 {
            None
        } else {
            Some(OutputDecoder::new(encoding).map_err(|_| "当前终端编码不受支持。")?)
        };
        Ok(Self {
            encoding,
            decoder,
            eof: false,
        })
    }
    fn legacy(&self) -> bool {
        self.decoder.is_some()
    }
    async fn feed(
        &mut self,
        channel: &SshChannel,
        terminal: &mut Terminal,
        data: &[u8],
    ) -> Result<()> {
        if let Some(decoder) = self.decoder.as_mut() {
            if self.eof {
                return Err("SSH EOF 后收到了额外终端输出，连接已停止。".into());
            }
            for chunk in data.chunks(MAX_WIRE_CHUNK) {
                let decoded = decoder.decode(chunk).map_err(|_| DECODE_FAILED)?;
                if !decoded.as_bytes().is_empty() {
                    feed(channel, terminal, decoded.as_bytes()).await?;
                }
            }
            Ok(())
        } else {
            feed(channel, terminal, data).await
        }
    }
    async fn finish(&mut self, channel: &SshChannel, terminal: &mut Terminal) -> Result<()> {
        if self.eof {
            return Ok(());
        }
        if let Some(decoder) = self.decoder.as_mut() {
            self.eof = true;
            let tail = decoder.finish().map_err(|_| DECODE_EOF_FAILED)?;
            if !tail.as_bytes().is_empty() {
                feed(channel, terminal, tail.as_bytes()).await?;
            }
        }
        Ok(())
    }
}

struct Interactive {
    keys: mpsc::Receiver<Input>,
    reviewed_input: Option<crate::reviewed_input::Worker>,
    display_requests: Option<mpsc::Receiver<crate::live_display::Request>>,
    history: mpsc::Receiver<crate::terminal_local::Request>,
    cwd: watch::Sender<RemoteDirectories>,
    cwd_observer: Observer,
    codec: PtyCodec,
    shell_ready: Arc<OnceLock<Instant>>,
    output_log: crate::session_log::router::Router,
    batch: Option<crate::batch_launch::BatchLaunch>,
    vault_permit: Option<crate::vault_worker::PasswordPermit>,
}

async fn pump(
    channel: &mut SshChannel,
    terminal: &mut Terminal,
    interactive: &mut Interactive,
    sizes: &mut watch::Receiver<Viewport>,
    frames: &watch::Sender<Option<Arc<Frame>>>,
    status: &watch::Sender<Status>,
    notices: &watch::Sender<Option<PasteError>>,
) -> Result<Option<u32>> {
    let mut frames_tick = interval(Duration::from_millis(16));
    frames_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut shell_ack = Box::pin(tokio::time::sleep(START_LIMIT));
    let vault_revoked = interactive
        .vault_permit
        .as_ref()
        .map(|permit| permit.revoked())
        .unwrap_or_default();
    let mut ready = false;
    let mut initial_cwd_deadline = None;
    let mut dirty = true;
    let mut code = None;
    loop {
        tokio::select! {
            _ = vault_revoked.cancelled(), if interactive.vault_permit.is_some() => return Err("凭据库认证已发出，但 shell 确认前已锁定；连接停止。".into()),
            _ = &mut shell_ack, if !ready => return Err("远端 shell 请求超时。".into()),
            incoming = channel.wait() => match incoming {
                Some(ChannelMsg::Success) if !ready => {
                    let now = Instant::now();
                    // Only an actual shell ACK commits the launch. If cancellation
                    // won the ledger first, don't publish a successful connection.
                    if interactive.batch.as_ref().is_some_and(|batch| !batch.claim_ack(now)) {
                        return Ok(None);
                    }
                    if let Some(permit) = interactive.vault_permit.take() && !permit.finish(|| {let _ = interactive.shell_ready.set(now);}) {
                        return Err("凭据库认证已发出，但 shell 入场前已锁定；连接停止。".into());
                    }
                    ready = true;
                    initial_cwd_deadline = Some(now + INITIAL_CWD_LIMIT);
                    let _ = interactive.shell_ready.set(now);
                    status.send_replace(Status::Connected);
                }
                Some(ChannelMsg::Failure) if !ready => return Err("服务器拒绝启动 shell。".into()),
                Some(ChannelMsg::Data { data }) if ready => {
                    interactive.output_log.emit(&data);
                    let startup = initial_cwd_deadline.is_some_and(|deadline| Instant::now() < deadline);
                    // Raw output log and OSC7 URI bytes are not transcoded.
                    // Refuse malformed legacy output before publishing a CWD
                    // hint from that packet. UTF-8 retains the old ordering.
                    if interactive.codec.legacy() { interactive.codec.feed(channel, terminal, &data).await?; }
                    let Interactive {cwd_observer, cwd, ..} = interactive;
                    cwd_observer.feed(&data, |path| {
                        cwd.send_if_modified(|reports| reports.record(path, startup));
                    });
                    if !interactive.codec.legacy() { interactive.codec.feed(channel, terminal, &data).await?; }
                    dirty = true;
                }
                Some(ChannelMsg::Data { data }) => {
                    interactive.cwd_observer.before_shell(&data);
                    interactive.codec.feed(channel, terminal, &data).await?;
                    dirty = true;
                }
                Some(ChannelMsg::ExtendedData { data, .. }) => {
                    if ready { interactive.output_log.emit(&data); }
                    interactive.codec.feed(channel, terminal, &data).await?;
                    dirty = true;
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status),
                Some(ChannelMsg::ExitSignal { .. }) => return Err("远端 shell 被信号终止。".into()),
                Some(ChannelMsg::Eof) if interactive.codec.legacy() => {
                    interactive.codec.finish(channel, terminal).await?;
                    if !ready { return Err("SSH 在 shell 确认前结束输出。".into()); }
                    dirty = true;
                }
                None | Some(ChannelMsg::Close) if !ready => {
                    interactive.codec.finish(channel, terminal).await?;
                    return Err("SSH 在 shell 确认前关闭。".into());
                }
                None | Some(ChannelMsg::Close) => {
                    interactive.codec.finish(channel, terminal).await?;
                    return Ok(code);
                }
                _ => {}
            },
            Some(request) = interactive.history.recv(), if ready && !terminal.synchronizing() => {
                if request.apply(terminal,sizes,frames,false){dirty=false;}
            }
            job = async {interactive.reviewed_input.as_mut().expect("enabled reviewed lane").recv().await}, if ready && interactive.reviewed_input.is_some() => match job {
                Some(mut job) => {
                    if let Some(bytes)=job.claim(){
                        initial_cwd_deadline=None;
                        dirty |= terminal.follow_output();
                        // Job Drop covers timeout, channel error or cancellation
                        // of this future after admission without a known result.
                        write(channel,bytes).await?;
                        job.channel_accepted();
                    }
                }
                None => interactive.reviewed_input=None,
            },
            input = interactive.keys.recv(), if ready => match input {
                Some(input) => {
                    if interactive.codec.eof {
                        notices.send_replace(Some(PasteError::LegacyOutputEnded));
                        continue;
                    }
                    if matches!(&input, Input::Bytes(_) | Input::Text(_) | Input::Cursor(_) | Input::Paste(_)) {
                        initial_cwd_deadline = None;
                    }
                    let latest_size = crate::input_viewport(terminal, sizes);
                    match input.apply_with_encoding(terminal, latest_size, interactive.codec.encoding) {
                        Ok((bytes, redraw)) => {
                            dirty |= redraw;
                            if !bytes.is_empty() {
                                write(channel, bytes).await?;
                            }
                        }
                        Err(error) => { notices.send_replace(Some(error)); }
                    }
                }
                None => return Ok(code),
            },
            request=async {interactive.display_requests.as_mut().expect("display lane").recv().await}, if ready && interactive.display_requests.is_some() && !terminal.synchronizing()=>match request {
                Some(request @ crate::live_display::Request::Visual(_))=>{
                    if request.apply(terminal,frames){dirty=false;}
                }
                Some(crate::live_display::Request::Geometry(job))=>{
                    // No stale queued pointer coordinates may cross the
                    // geometry boundary. Connection gates newly posted mouse
                    // input until the new frame has been consumed.
                    if !interactive.keys.is_empty() {
                        job.reject(crate::live_display::Error::Busy);
                    } else if let Some(admitted) = job.admit(terminal, sizes) {
                        if admitted.dimensions_changed() {
                            let size = admitted.viewport();
                            timeout(WRITE_LIMIT, channel.window_change(size.columns().into(), size.rows().into(), 0, 0))
                                .await.map_err(|_| "SSH 尺寸同步超时，会话已断开。")?
                                .map_err(|_| "远端尺寸同步失败。")?;
                        }
                        // A failed or cancelled wire resize drops the
                        // admission without a local geometry success receipt.
                        if !admitted.publish_after_resize(frames, false) {
                            return Ok(code);
                        }
                        dirty=false;
                    }
                }
                None=>interactive.display_requests=None,
            },
            changed = sizes.changed(), if ready => {
                if changed.is_err() { return Ok(code); }
                let size = *sizes.borrow_and_update();
                if size != terminal.viewport() {
                    timeout(WRITE_LIMIT, channel.window_change(size.columns().into(), size.rows().into(), 0, 0))
                        .await.map_err(|_| "SSH 尺寸同步超时，会话已断开。")?
                        .map_err(|_| "远端尺寸同步失败。")?;
                    terminal.resize(size);
                    dirty = true;
                }
            }
            _ = frames_tick.tick() => {
                let replies = terminal.finish_expired_sync(Instant::now());
                if !replies.is_empty() {
                    write(channel, replies.concat().into_bytes()).await?;
                }
                if dirty && !terminal.synchronizing() {
                    frames.send_replace(Some(Arc::new(terminal.frame())));
                    dirty = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[tokio::test]
    async fn original_pin_rejects_changed_rekey_even_if_previous_was_different() {
        use russh::client::Handler as _;
        let a = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let b = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let mut pin = Pin {
            expected: a.public_key().fingerprint(HashAlg::Sha256),
            rejected: Arc::new(Mutex::new(None)),
            remote_forward: None,
            x11: None,
        };
        let a = PublicKeyOrCertificate::from(a.public_key().clone());
        let b = PublicKeyOrCertificate::from(b.public_key().clone());
        assert!(pin.check_server_key(&a).await.unwrap());
        assert!(!pin.check_server_key(&b).await.unwrap());
        for (presented, previous, expected) in [(&a, &a, true), (&b, &a, false), (&b, &b, false)] {
            assert_eq!(
                pin.accepts_rekey(presented, previous).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn pinned_x25519_rekey_survives_and_unsolicited_opens_are_rejected() {
        use russh::server;
        struct ObservedPin {
            pin: Pin,
            rekeys: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl client::Handler for ObservedPin {
            type Error = russh::Error;
            async fn check_server_key(
                &mut self,
                identity: &PublicKeyOrCertificate,
            ) -> std::result::Result<bool, Self::Error> {
                self.pin.check_server_key(identity).await
            }
            async fn check_server_key_rekey(
                &mut self,
                identity: client::RekeyServerKey<'_>,
            ) -> std::result::Result<bool, Self::Error> {
                let accepted = self.pin.check_server_key_rekey(identity).await?;
                if accepted {
                    self.rekeys.fetch_add(1, Ordering::SeqCst);
                }
                Ok(accepted)
            }
            async fn server_channel_open_x11(
                &mut self,
                channel: Channel<client::Msg>,
                origin: &str,
                port: u32,
                reply: client::ChannelOpenHandle,
                session: &mut client::Session,
            ) -> std::result::Result<(), Self::Error> {
                self.pin
                    .server_channel_open_x11(channel, origin, port, reply, session)
                    .await
            }
            async fn server_channel_open_forwarded_tcpip(
                &mut self,
                channel: Channel<client::Msg>,
                address: &str,
                port: u32,
                origin: &str,
                origin_port: u32,
                reply: client::ChannelOpenHandle,
                session: &mut client::Session,
            ) -> std::result::Result<(), Self::Error> {
                self.pin
                    .server_channel_open_forwarded_tcpip(
                        channel,
                        address,
                        port,
                        origin,
                        origin_port,
                        reply,
                        session,
                    )
                    .await
            }
        }
        struct Peer;
        impl server::Handler for Peer {
            type Error = russh::Error;
            async fn auth_none(
                &mut self,
                user: &str,
            ) -> std::result::Result<server::Auth, Self::Error> {
                // In-memory fixture only; production authentication is unchanged.
                Ok(if user == "fixture" {
                    server::Auth::Accept
                } else {
                    server::Auth::reject()
                })
            }
        }
        let key = PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256);
        let mut config = server::Config::default();
        config.keys = vec![key];
        config.methods = russh::MethodSet::from(&[MethodKind::None][..]);
        config.preferred.kex = std::borrow::Cow::Borrowed(&[russh::kex::CURVE25519]);
        let (client_stream, server_stream) = tokio::io::duplex(1024 * 1024);
        let (tx, rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            if let Ok(session) = server::run_stream(Arc::new(config), server_stream, Peer).await {
                let _ = tx.send(session.handle());
                let _ = session.await;
            }
        });
        timeout(Duration::from_secs(10), async {
            let mut config = client::Config::default();
            config.preferred.kex = std::borrow::Cow::Borrowed(&[russh::kex::CURVE25519]);
            let rekeys = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut client = client::connect_stream(
                Arc::new(config),
                client_stream,
                ObservedPin {
                    pin: Pin {
                        expected: fingerprint,
                        rejected: Arc::new(Mutex::new(None)),
                        remote_forward: None,
                        x11: None,
                    },
                    rekeys: rekeys.clone(),
                },
            )
            .await
            .unwrap();
            let peer = rx.await.unwrap();
            assert!(client.authenticate_none("fixture").await.unwrap().success());
            client.rekey_soon().await.unwrap();
            while rekeys.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            client.send_ping().await.unwrap();
            let rejected = |result| {
                assert!(matches!(
                    result,
                    Err(russh::Error::ChannelOpenFailure(
                        russh::ChannelOpenFailure::AdministrativelyProhibited
                    ))
                ))
            };
            rejected(peer.channel_open_session().await);
            rejected(peer.channel_open_agent().await);
            rejected(
                peer.channel_open_forwarded_tcpip("127.0.0.1", 1234, "fixture.invalid", 1234)
                    .await,
            );
            rejected(peer.channel_open_x11("fixture.invalid", 1234).await);
            client.send_ping().await.unwrap();
            client
                .disconnect(Disconnect::ByApplication, "", "")
                .await
                .unwrap();
        })
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
    }

    #[test]
    fn explicit_keepalive_uses_actual_pinned_client_config_without_changing_legacy_default() {
        let explicit = crate::ssh_advanced::AdvancedOptions::new(
            30000,
            45000,
            5000,
            crate::terminal_encoding::TerminalEncoding::Utf8,
        )
        .unwrap();
        let configured = pinned_client_config(explicit.keepalive_interval());
        assert_eq!(configured.keepalive_interval, Some(Duration::from_secs(5)));
        assert_eq!(configured.keepalive_max, 3);
        assert!(configured.nodelay);
        let legacy = pinned_client_config(Duration::from_secs(15));
        assert_eq!(legacy.keepalive_interval, Some(Duration::from_secs(15)));
        assert_eq!(legacy.keepalive_max, 3);
        assert_eq!(START_LIMIT, Duration::from_secs(20));
    }

    #[test]
    fn expired_auth_budget_cannot_admit_request_after_synchronous_work() {
        let expired = AuthBudget {
            deadline: tokio::time::Instant::now() - Duration::from_millis(1),
            submitted: AtomicBool::new(false),
        };
        assert!(
            matches!(expired.admit(),Err(StartError::Failed(message)) if message.contains("未启动认证请求"))
        );
        assert!(!expired.submitted.load(Ordering::Acquire));
        let submitted = AuthBudget {
            deadline: tokio::time::Instant::now() - Duration::from_millis(1),
            submitted: AtomicBool::new(true),
        };
        assert!(
            matches!(submitted.check(),Err(StartError::Failed(message)) if message.contains("可能已发出"))
        );
    }

    #[test]
    fn password_partial_success_never_grants_access_or_requests_next_factor() {
        // russh 0.61.1 server's password handler overwrites the partial-success
        // byte with false, so exercise the actual client's parsed result here.
        let remaining_methods =
            russh::MethodSet::from(&[MethodKind::Password, MethodKind::KeyboardInteractive][..]);
        let result = password_result(AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        });
        assert!(matches!(result, Err(StartError::Failed(reason)) if reason.contains("额外")));
    }
}
