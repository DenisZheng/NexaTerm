//! 单连接 SSH 传输，不依赖桌面框架或现有应用数据。
pub mod ai_http;
pub mod ai_protocol;
pub mod ai_suggestions;
pub mod ai_worker;
pub mod batch_launch;
pub mod docker_inventory;
pub mod editor_format;
pub mod ephemeral_proxy_transfer;
pub mod external_desktop;
pub mod live_display;
mod local;
pub mod local_profiles;
pub mod macro_protocol;
pub mod mcp_head_experiment;
#[cfg(test)]
mod mcp_loopback_experiment;
pub mod mcp_managed;
pub mod mcp_protocol;
pub mod migration;
pub mod mobaxterm_import;
pub mod multi_exec;
pub mod network_diagnostic;
mod one_shot_http;
mod pane;
mod paste;
pub mod profiles;
pub mod proxy;
mod remote_cwd;
pub mod remote_exec;
pub mod remote_monitor;
pub mod reviewed_input;
pub mod scheduled_inventory;
mod selected_file;
pub mod serial;
pub mod session_log;
pub mod sftp;
pub mod ssh_advanced;
pub mod telnet;
pub mod telnet_protocol;
pub mod terminal_encoding;
pub mod terminal_local;
#[cfg(test)]
mod tls_fixture;
mod transport;
pub mod vault;
pub mod vault_worker;
pub mod webdav;
pub mod webdav_sync;
#[cfg(any(windows, test))]
pub mod wsl;
pub mod x11;

pub use pane::mcp_monitor::{
    MonitorApproved, MonitorDisclosure, MonitorError, MonitorLease, MonitorReview, MonitorTask,
};
pub use pane::{PaneSession, PaneStatus};
pub use paste::{Paste, PasteError};
pub use profiles::command_library;
pub use profiles::terminal_display;
pub use transport::local_forward;
pub use transport::{
    ReviewedX11Attempt, TestOutcome, TestSecret, TestTask, VaultPasswordOutcome,
    discover_advanced_host, discover_host, discover_host_routed,
    discover_host_routed_with_credential, test_advanced_login_with_inputs, test_login,
    test_login_through_proxy, test_login_with_inputs, test_saved_vault_password,
    verify_advanced_host, verify_host, verify_host_routed, verify_host_routed_with_credential,
};

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};
use terminal_runtime::{Frame, MouseInput, MouseKind, Viewport};
use tokio::sync::{mpsc, oneshot, watch};

pub use russh::keys::ssh_key::Fingerprint;

/// 仅供当前连接尝试使用；不复制、不调试输出，释放时清零。
pub struct KeyPassphrase(zeroize::Zeroizing<String>);

impl KeyPassphrase {
    pub fn new(value: String) -> Option<Self> {
        let value = zeroize::Zeroizing::new(value);
        (1..=4096).contains(&value.len()).then_some(Self(value))
    }
}

/// SSH 登录密码；仅由本次连接尝试持有，不进入配置或诊断。
pub struct SshPassword(zeroize::Zeroizing<String>);

impl SshPassword {
    pub fn new(value: String) -> Option<Self> {
        let value = zeroize::Zeroizing::new(value);
        (1..=4096).contains(&value.len()).then_some(Self(value))
    }

    // russh 的密码接口取得 String 所有权；转移原分配，不再复制。
    fn into_protocol_secret(mut self) -> String {
        std::mem::take(&mut *self.0)
    }
}

pub(crate) enum AttemptSecret {
    KeyPassphrase(KeyPassphrase),
    Password(SshPassword),
}

/// Move-only, per-attempt credentials. Proxy and SSH secrets are distinct:
/// neither is stored in the Clone-able Target. Existing SSH-only callers
/// use from_ssh; new reviewed callers explicitly supply both as needed.
#[derive(Default)]
pub struct AttemptInputs {
    pub(crate) proxy: Option<proxy::ProxyCredential>,
    pub(crate) ssh: Option<AttemptSecret>,
}

impl AttemptInputs {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_proxy(mut self, credential: proxy::ProxyCredential) -> Self {
        self.proxy = Some(credential);
        self
    }
    pub fn with_password(mut self, secret: SshPassword) -> Self {
        self.ssh = Some(AttemptSecret::Password(secret));
        self
    }
    pub fn with_passphrase(mut self, secret: KeyPassphrase) -> Self {
        self.ssh = Some(AttemptSecret::KeyPassphrase(secret));
        self
    }
    pub(crate) fn from_ssh(ssh: Option<AttemptSecret>) -> Self {
        Self { proxy: None, ssh }
    }
}

#[derive(Clone)]
pub enum TargetAuth {
    PrivateKey(PathBuf),
    Password,
}

#[derive(Clone)]
pub struct Target {
    pub address: String,
    pub user: String,
    pub auth: TargetAuth,
    pub host_key: Fingerprint,
    pub proxy: Option<proxy::ProxyRoute>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected,
    PassphraseRequired,
    PassphraseRejected,
    PasswordRequired,
    PasswordRejected,
    ProxyCredentialRequired,
    ProxyCredentialRejected,
    Closed(Option<u32>),
    Failed(String),
}

#[derive(PartialEq, Eq)]
pub enum Input {
    /// Already-wire control bytes. Non-ASCII is rejected by legacy PTY routes.
    Bytes(Vec<u8>),
    /// Explicit printable text, encoded atomically by the target worker.
    Text(terminal_encoding::TerminalText),
    Cursor(u8),
    Paste(Paste),
    Mouse(MouseInput),
    FollowOutput,
}

// Never log the actual text, clipboard, raw input or terminal control payload.
impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Bytes(_) => "Input::Bytes",
            Self::Text(_) => "Input::Text",
            Self::Cursor(_) => "Input::Cursor",
            Self::Paste(_) => "Input::Paste",
            Self::Mouse(_) => "Input::Mouse",
            Self::FollowOutput => "Input::FollowOutput",
        };
        f.write_str(kind)
    }
}
impl Input {
    fn apply(
        self,
        terminal: &mut terminal_runtime::Terminal,
        latest_size: Viewport,
    ) -> Result<(Vec<u8>, bool), PasteError> {
        self.apply_with_encoding(
            terminal,
            latest_size,
            terminal_encoding::TerminalEncoding::Utf8,
        )
    }

    fn apply_with_encoding(
        self,
        terminal: &mut terminal_runtime::Terminal,
        latest_size: Viewport,
        encoding: terminal_encoding::TerminalEncoding,
    ) -> Result<(Vec<u8>, bool), PasteError> {
        use terminal_encoding::TerminalEncoding;
        let bytes = match self {
            Self::Bytes(bytes) => {
                if encoding != TerminalEncoding::Utf8 && !bytes.is_ascii() {
                    return Err(PasteError::LegacyRawBytes);
                }
                bytes
            }
            Self::Text(text) => encoding
                .encode_text(text)
                .map_err(PasteError::from_codec)?
                .into_bytes(),
            Self::Cursor(key) => {
                if encoding != TerminalEncoding::Utf8 && !key.is_ascii() {
                    return Err(PasteError::LegacyRawBytes);
                }
                vec![
                    0x1b,
                    if terminal.application_cursor() {
                        b'O'
                    } else {
                        b'['
                    },
                    key,
                ]
            }
            Self::Paste(paste) => {
                paste.encode_with_encoding(terminal.bracketed_paste(), encoding)?
            }
            Self::Mouse(mouse) => {
                if !mouse.local && mouse.kind != MouseKind::PrimaryUp && mouse.grid != latest_size {
                    return Ok((Vec::new(), false));
                }
                let outcome = terminal.mouse(mouse);
                return Ok((outcome.bytes, outcome.redraw));
            }
            Self::FollowOutput => Vec::new(),
        };
        Ok((bytes, terminal.follow_output()))
    }
}

// A geometry commit may have changed the real terminal viewport while the
// ordinary watch still holds its last consumed value. Preserve pending
// ordinary-resize pointer gating, otherwise use the authoritative grid.
pub(crate) fn input_viewport(
    terminal: &terminal_runtime::Terminal,
    sizes: &watch::Receiver<Viewport>,
) -> Viewport {
    if sizes.has_changed().unwrap_or(false) {
        *sizes.borrow()
    } else {
        terminal.viewport()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    Full,
    Closed,
}

pub type HistoryRequest = oneshot::Receiver<Option<terminal_runtime::HistoryText>>;

/// Hints from the authenticated interactive shell, never from replay or SFTP.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RemoteDirectories {
    pub initial: Option<Arc<str>>,
    pub latest: Option<Arc<str>>,
}

impl RemoteDirectories {
    fn record(&mut self, path: String, startup: bool) -> bool {
        if self.latest.as_deref() == Some(path.as_str()) {
            return false;
        }
        let path = Arc::<str>::from(path);
        if startup && self.initial.is_none() {
            self.initial = Some(path.clone());
        }
        self.latest = Some(path);
        true
    }
}

pub struct Connection {
    history: mpsc::Sender<terminal_local::Request>,
    input: mpsc::Sender<Input>,
    files: Option<sftp::Client>,
    exec: Option<remote_exec::Client>,
    reviewed_input: Option<reviewed_input::Client>,
    display_requests: Option<mpsc::Sender<live_display::Request>>,
    geometry_barrier: Mutex<live_display::GeometryBarrier>,
    sizes: watch::Sender<Viewport>,
    frames: watch::Receiver<Option<Arc<Frame>>>,
    status: watch::Receiver<Status>,
    shell_ready: Option<Arc<OnceLock<Instant>>>,
    notices: watch::Receiver<Option<PasteError>>,
    cwd: watch::Receiver<RemoteDirectories>,
    // 视图销毁也会撤销连接；无需等 SSH 网络读取返回。
    cancel: Option<oneshot::Sender<()>>,
    // Reviewed plaintext sessions cannot buffer pre-connect input.
    require_connected_input: bool,
    x11_revocation: Option<x11::Revocation>,
    output_log: session_log::router::Router,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.geometry_barrier.lock().unwrap().cancel();
        self.output_log.close();
        if let Some(revoke) = &self.x11_revocation {
            revoke.revoke();
        }
        // Revoke before automatic field destruction/oneshot cancellation,
        // so queued reviewed jobs cannot win after local owner teardown.
        if let Some(reviewed) = &self.reviewed_input {
            reviewed.close();
        }
    }
}

impl Connection {
    pub fn start(target: Target, viewport: Viewport) -> std::io::Result<Self> {
        Self::start_attempt(target, viewport, None)
    }

    pub(crate) fn start_attempt(
        target: Target,
        viewport: Viewport,
        secret: Option<AttemptSecret>,
    ) -> std::io::Result<Self> {
        Self::start_attempt_with_batch(target, viewport, secret, None)
    }

    pub(crate) fn start_attempt_with_batch(
        target: Target,
        viewport: Viewport,
        secret: Option<AttemptSecret>,
        batch: Option<batch_launch::BatchLaunch>,
    ) -> std::io::Result<Self> {
        Self::start_with_inputs_and_batch(target, viewport, AttemptInputs::from_ssh(secret), batch)
    }

    pub fn start_with_inputs(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
    ) -> std::io::Result<Self> {
        Self::start_with_inputs_and_batch(target, viewport, inputs, None)
    }

    pub(crate) fn start_with_inputs_and_batch(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
        batch: Option<batch_launch::BatchLaunch>,
    ) -> std::io::Result<Self> {
        Self::start_route(target, viewport, inputs, batch, None)
    }

    /// Explicit ordinary direct SSH with separate phase deadlines and
    /// keepalive. No saved/temporary profile change, proxy, reviewed jump,
    /// vault, X11, batch, restore, forward or test route is admitted here.
    /// Supported legacy codecs are explicit, never inferred or retried in
    /// UTF-8. Unsupported choices fail before a worker.
    pub fn start_direct_advanced(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
        options: ssh_advanced::AdvancedOptions,
    ) -> std::io::Result<Self> {
        if !transport::accepts_advanced_direct(&target, &inputs, options) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "高级连接仅支持明确的可信直连 SSH、已支持的终端编码和匹配凭据；未启动传输。",
            ));
        }
        Self::start_route_inner(
            transport::ConnectionRoute::AdvancedDirect(Box::new((target, inputs, options))),
            viewport,
            None,
        )
    }

    /// Explicit advanced SSH through exactly one selected HTTP CONNECT or
    /// SOCKS5 proxy. The caller reviews the endpoint, pin, encoding, timeout,
    /// proxy authentication mode and one-shot credentials before admission.
    /// Proxy negotiation precedes SSH pinning; the SSH secret is only used
    /// after the trusted pin succeeds. No fallback, retry or batch admission.
    /// Persistence, GUI, diagnostics and restore require separate review.
    pub fn start_proxy_advanced(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
        options: ssh_advanced::AdvancedOptions,
    ) -> std::io::Result<Self> {
        if !transport::accepts_advanced_proxy(&target, &inputs, options) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "高级代理连接的路由、可信指纹、编码或凭据不匹配；未启动传输。",
            ));
        }
        Self::start_route_inner(
            transport::ConnectionRoute::AdvancedProxy(Box::new(transport::AdvancedProxyAttempt {
                target,
                inputs,
                options,
                transfer: None,
            })),
            viewport,
            None,
        )
    }

    /// Dedicated ephemeral V6 route. The PaneSession caller holds the
    /// reviewed catalog writer guard; this transport never accepts a
    /// stale witness or a non-authenticated proxy.
    pub(crate) fn start_guarded_ephemeral_proxy(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
        options: ssh_advanced::AdvancedOptions,
        transfer: ephemeral_proxy_transfer::EphemeralProxyTransfer,
    ) -> std::io::Result<Self> {
        if !transfer.current()
            || !target
                .proxy
                .as_ref()
                .is_some_and(|route| route.auth_mode == proxy::ProxyAuthMode::UserPassword)
            || !transport::accepts_advanced_proxy(&target, &inputs, options)
        {
            return Err(std::io::Error::other(
                "单次高级代理凭据审核已撤销；未启动连接。",
            ));
        }
        Self::start_route_inner(
            transport::ConnectionRoute::AdvancedProxy(Box::new(transport::AdvancedProxyAttempt {
                target,
                inputs,
                options,
                transfer: Some(transfer),
            })),
            viewport,
            None,
        )
    }

    /// Explicit single-hop connection from two exact, currently saved rows.
    /// Not a persisted route or password/passphrase-enabled jump chain.
    /// Review both endpoint identities before invoking this API.
    pub fn start_key_jump(
        store: &profiles::ProfileStore,
        reviewed_hop: &profiles::SavedProfile,
        reviewed_target: &profiles::SavedProfile,
        viewport: Viewport,
    ) -> std::io::Result<Self> {
        if reviewed_hop.id == reviewed_target.id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "跳板与目标不能为同一保存连接。",
            ));
        }
        store.verify_records(&[reviewed_hop.clone(), reviewed_target.clone()])?;
        let parent = reviewed_hop.profile.target()?;
        let target = reviewed_target.profile.target()?;
        if parent.address == target.address
            || parent.proxy.is_some()
            || target.proxy.is_some()
            || !matches!(parent.auth, TargetAuth::PrivateKey(_))
            || !matches!(target.auth, TargetAuth::PrivateKey(_))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "单跳切片只接受两个独立的直连私钥节点；不支持认证代理/多跳。",
            ));
        }
        Self::start_route(target, viewport, AttemptInputs::new(), None, Some(parent))
    }

    /// Execute only the persistently configured, explicitly reviewed one-hop
    /// key route. The review ticket is consumed; no caller-supplied alternate
    /// parent or raw routed Target. Final endpoints use the existing transport.
    pub fn start_saved_key_jump(
        store: &profiles::ProfileStore,
        reviewed: profiles::ReviewedKeyJump,
        viewport: Viewport,
    ) -> std::io::Result<Self> {
        store.with_verified_key_jump(reviewed, |parent, target| {
            Self::start_route(target, viewport, AttemptInputs::new(), None, Some(parent))
        })
    }

    fn start_route(
        target: Target,
        viewport: Viewport,
        inputs: AttemptInputs,
        batch: Option<batch_launch::BatchLaunch>,
        parent: Option<Target>,
    ) -> std::io::Result<Self> {
        Self::start_route_inner(
            transport::ConnectionRoute::Regular(Box::new((target, inputs, parent))),
            viewport,
            batch,
        )
    }

    /// Consumes the one reviewed vault attempt; never resolves raw Target.
    pub(crate) fn start_reviewed_vault_password(
        attempt: vault_worker::ReviewedPasswordAttempt,
        viewport: Viewport,
    ) -> std::io::Result<Self> {
        Self::start_route_inner(
            transport::ConnectionRoute::Vault(Box::new(attempt)),
            viewport,
            None,
        )
    }

    /// Consume one exact reviewed X11 attempt. Linux can construct the token
    /// only by explicit local authority/display review and confirmation;
    /// the GUI has not yet exposed that workflow. Other platforms remain disabled.
    pub fn start_reviewed_x11(
        attempt: ReviewedX11Attempt,
        viewport: Viewport,
    ) -> std::io::Result<Self> {
        Self::start_route_inner(
            transport::ConnectionRoute::X11(Box::new(attempt)),
            viewport,
            None,
        )
    }

    fn start_route_inner(
        route: transport::ConnectionRoute,
        viewport: Viewport,
        batch: Option<batch_launch::BatchLaunch>,
    ) -> std::io::Result<Self> {
        if batch.is_some()
            && matches!(
                &route,
                transport::ConnectionRoute::AdvancedDirect(_)
                    | transport::ConnectionRoute::AdvancedProxy(_)
            )
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "高级 SSH 不能作为批量或恢复路线启动。",
            ));
        }
        let x11_revocation = match &route {
            transport::ConnectionRoute::X11(attempt) => Some(attempt.revocation()),
            _ => None,
        };
        let guard = match batch.as_ref() {
            Some(launch) => Some(launch.start_worker().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "batch attempt no longer pending",
                )
            })?),
            None => None,
        };
        // Only ordinary direct SSH transport owns the reviewed write lane.
        let reviewed = batch.is_none()
            && match &route {
                transport::ConnectionRoute::Regular(attempt) => {
                    attempt.0.proxy.is_none() && attempt.2.is_none()
                }
                transport::ConnectionRoute::AdvancedDirect(attempt) => {
                    attempt.0.proxy.is_none() && attempt.2.require_direct_utf8().is_ok()
                }
                _ => false,
            };
        let (reviewed_input, reviewed_worker) = if reviewed {
            let (client, worker) = reviewed_input::pair();
            (Some(client), Some(worker))
        } else {
            (None, None)
        };
        let (display_requests, display_worker) = if reviewed {
            let (tx, rx) = mpsc::channel(1);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let (input, keys) = mpsc::channel(64);
        let (history, history_requests) = mpsc::channel(1);
        let (files, requests) = sftp::pair();
        let (exec, exec_worker) = remote_exec::pair();
        let (sizes, size) = watch::channel(viewport);
        let (frames_tx, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connecting);
        let (notices_tx, notices) = watch::channel(None);
        let (cwd_tx, cwd) = watch::channel(RemoteDirectories::default());
        let (cancel, cancelled) = oneshot::channel();
        let shell_ready = Arc::new(OnceLock::new());
        let worker_ready = shell_ready.clone();
        let output_log = session_log::router::Router::default();
        let worker_output = output_log.clone();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        std::thread::Builder::new()
            .name("nexaterm-ssh".into())
            .spawn(move || {
                let capture_scope = session_log::router::ReceiveScope(worker_output.clone());
                let status = runtime.block_on(transport::run(
                    route,
                    transport::Inputs {
                        keys,
                        requests,
                        exec: exec_worker,
                        reviewed_input: reviewed_worker,
                        display_requests: display_worker,
                        history: history_requests,
                        cwd: cwd_tx,
                        shell_ready: worker_ready,
                        output_log: worker_output,
                        batch,
                    },
                    size,
                    frames_tx,
                    &status_tx,
                    &notices_tx,
                    cancelled,
                ));
                drop(capture_scope);
                drop(guard);
                status_tx.send_replace(status);
            })?;
        Ok(Self {
            history,
            input,
            files: Some(files),
            exec: Some(exec),
            reviewed_input,
            display_requests,
            geometry_barrier: Default::default(),
            sizes,
            frames,
            status,
            shell_ready: Some(shell_ready),
            notices,
            cwd,
            cancel: Some(cancel),
            require_connected_input: false,
            x11_revocation,
            output_log,
        })
    }

    // A separate sticky receipt survives watch status coalescing Connected→Closed.
    pub(crate) fn shell_ready(&self) -> Option<Instant> {
        self.shell_ready.as_ref()?.get().copied()
    }

    // 触发停止，但保留状态接收端以等待该连接的终态。
    pub(crate) fn cancel(&mut self) {
        self.geometry_barrier.lock().unwrap().cancel();
        self.output_log.close();
        if let Some(revoke) = &self.x11_revocation {
            revoke.revoke();
        }
        if let Some(reviewed) = &self.reviewed_input {
            reviewed.close();
        }
        if let Some(files) = &self.files {
            files.stop();
        }
        if let Some(exec) = &self.exec {
            exec.stop();
        }
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }

    pub fn resize(&self, viewport: Viewport) {
        let barrier = self.geometry_barrier.lock().unwrap();
        if barrier.suppress_resize(viewport) {
            return;
        }
        self.sizes.send_if_modified(|current| {
            if *current == viewport {
                false
            } else {
                *current = viewport;
                true
            }
        });
    }

    pub fn input(&self, input: Input) -> Result<(), SendError> {
        let barrier = self.geometry_barrier.lock().unwrap();
        if self.require_connected_input
            && (self.cancel.as_ref().is_none_or(oneshot::Sender::is_closed)
                || *self.status.borrow() != Status::Connected)
        {
            return Err(SendError::Closed);
        }
        if self.files.is_none() && !local::allows_input(&input) {
            return Err(SendError::Full);
        }
        // No new stale hit-test or wheel events enter a geometry transaction.
        // A real release is still admitted; preflight refuses a held drag.
        if barrier.busy()
            && matches!(&input, Input::Mouse(mouse) if mouse.kind != MouseKind::PrimaryUp)
        {
            return Ok(());
        }
        self.input.try_send(input).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => SendError::Full,
            mpsc::error::TrySendError::Closed(_) => SendError::Closed,
        })
    }

    /// 只取本连接保留的历史；队列繁忙不会撤销 SSH。
    pub fn request_history(&self) -> Result<HistoryRequest, SendError> {
        let (reply, request) = oneshot::channel();
        self.history
            .try_send(terminal_local::Request::History(reply))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SendError::Full,
                mpsc::error::TrySendError::Closed(_) => SendError::Closed,
            })?;
        Ok(request)
    }

    pub(crate) fn request_search(
        &self,
        generation: u64,
        expected: terminal_runtime::search::GridStamp,
        query: terminal_runtime::search::SearchQuery,
    ) -> Result<terminal_local::SearchTask, SendError> {
        terminal_local::search(&self.history, generation, expected, query)
    }

    pub(crate) fn request_verify_copy(
        &self,
        generation: u64,
        expected: terminal_runtime::search::GridStamp,
    ) -> Result<terminal_local::VerifyCopyTask, SendError> {
        terminal_local::verify_copy(&self.history, generation, expected)
    }

    pub(crate) fn request_select_all(
        &self,
        generation: u64,
        expected: terminal_runtime::search::GridStamp,
    ) -> Result<terminal_local::SelectAllTask, SendError> {
        terminal_local::select_all(&self.history, generation, expected)
    }

    pub(crate) fn request_search_navigation(
        &self,
        generation: u64,
        plan: Arc<terminal_runtime::search::SearchPlan>,
        index: usize,
    ) -> Result<terminal_local::NavigationTask, SendError> {
        terminal_local::navigate(&self.history, generation, plan, index)
    }

    // 只覆盖完整画面。已解析的 SSH 字节始终保留在终端模型中。
    fn take_frame(&mut self) -> Option<Arc<Frame>> {
        let frame = if self.frames.has_changed().unwrap_or(true) {
            self.frames.borrow_and_update().clone()
        } else {
            None
        };
        let mut barrier = self.geometry_barrier.lock().unwrap();
        if let Some(viewport) = barrier.observe(frame.as_deref()) {
            // Synchronize the ordinary-size watch with the accepted frame.
            // Workers skip equal dimensions, so this cannot duplicate wire
            // resize; a later return to the former size still sends normally.
            self.sizes.send_if_modified(|current| {
                if *current == viewport {
                    false
                } else {
                    *current = viewport;
                    true
                }
            });
        }
        frame
    }

    pub(crate) fn request_geometry(
        &self,
        generation: u64,
        request: terminal_runtime::GeometryRequest,
    ) -> Result<live_display::GeometryTask, live_display::Error> {
        use live_display::Error;
        if *self.status.borrow() != Status::Connected
            || self.cancel.as_ref().is_none_or(oneshot::Sender::is_closed)
        {
            return Err(Error::Closed);
        }
        let sender = self.display_requests.as_ref().ok_or(Error::Unsupported)?;
        let mut barrier = self.geometry_barrier.lock().unwrap();
        let frames = self.frames.borrow();
        let frame = frames.as_ref().ok_or(Error::Stale)?;
        if frame.display_revision != request.expected_revision()
            || frame.grid_dimensions()
                != (
                    usize::from(request.expected_viewport().columns()),
                    usize::from(request.expected_viewport().rows()),
                )
        {
            return Err(Error::Stale);
        }
        if frame.display.measured_geometry().is_none() {
            return Err(Error::Unsupported);
        }
        barrier.request(sender, generation, request)
    }

    pub fn take_update(&mut self) -> (Option<Status>, Option<Arc<Frame>>) {
        // 传输先公布最终画面，再公布断开状态。若已观察到断开，
        // 此时再读取画面，才不会在视图释放连接时漏掉最后一行。
        let status = self.take_status();
        let frame = self.take_frame();
        (status, frame)
    }

    pub fn take_notice(&mut self) -> Option<PasteError> {
        if self.notices.has_changed().unwrap_or(true) {
            *self.notices.borrow_and_update()
        } else {
            None
        }
    }

    pub fn reported_directories(&self) -> RemoteDirectories {
        if *self.status.borrow() != Status::Connected {
            return RemoteDirectories::default();
        }
        self.cwd.borrow().clone()
    }

    pub fn take_status(&mut self) -> Option<Status> {
        let changed = self.status.has_changed();
        let closed = changed.is_err();
        if !changed.unwrap_or(true) {
            return None;
        }
        let value = self.status.borrow_and_update().clone();
        if self.files.is_none() && closed && matches!(value, Status::Connecting | Status::Connected)
        {
            Some(Status::Failed(
                if self.require_connected_input {
                    "Telnet 后台任务中断，未收到关闭确认。"
                } else {
                    "本地终端后台任务中断，未收到退出确认。"
                }
                .into(),
            ))
        } else {
            Some(value)
        }
    }
}
