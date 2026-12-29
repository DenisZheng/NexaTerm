//! Explicit standalone local and dynamic forwarding. One task owns one authenticated SSH
//! transport and every relay; there is no shell, SFTP, reconnect, or fallback.
use super::{CLOSE_LIMIT, START_LIMIT, SshClient, StartError, connect_authenticated};
use crate::{
    AttemptSecret, KeyPassphrase, SshPassword, TargetAuth,
    profiles::{ProfileId, ProfileStore, SavedProfile, valid_address},
};
use russh::Disconnect;
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
    time::{interval, timeout},
};
use tokio_util::sync::CancellationToken;

mod socks5;

/// Bound pending and active relays together. Accepted clients above the cap
/// stay in the OS listener backlog until a relay finishes or the task stops.
pub const MAX_RELAYS: usize = 16;
const CHANNEL_OPEN_LIMIT: Duration = Duration::from_secs(10);
const CLOSED_POLL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalForwardSpec {
    pub listen: SocketAddr,
    pub remote_host: String,
    pub remote_port: u16,
}

impl LocalForwardSpec {
    pub fn validate(&self) -> io::Result<()> {
        if !self.listen.ip().is_loopback() || self.listen.port() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "本地转发仅支持明确的回环地址及非零端口。",
            ));
        }
        validate_remote(&self.remote_host, self.remote_port)
    }
}

/// A loopback-only, unauthenticated SOCKS5 CONNECT listener.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynamicForwardSpec {
    pub listen: SocketAddr,
}

impl DynamicForwardSpec {
    pub fn validate(&self) -> io::Result<()> {
        if !self.listen.ip().is_loopback() || self.listen.port() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "动态转发仅支持明确的回环地址及非零端口。",
            ));
        }
        Ok(())
    }
}

fn validate_remote(host: &str, port: u16) -> io::Result<()> {
    // SSH direct-tcpip receives an unbracketed literal IP or a validated
    // DNS name; the local program never resolves the remote host.
    let host_ok = host.parse::<IpAddr>().is_ok()
        || (!host.contains([':', '[', ']']) && valid_address(&format!("{host}:{port}")));
    if !host_ok || host.len() > 253 || port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "远端转发目标主机或端口无效。",
        ));
    }
    Ok(())
}

#[derive(Clone)]
enum ForwardMode {
    Local { host: String, port: u16 },
    Dynamic,
}

/// Exactly one secret for the reviewed target and this attempt, never cloned or
/// persisted. No retries: a new attempt requires a separate explicit start.
pub enum ForwardSecret {
    Passphrase(KeyPassphrase),
    Password(SshPassword),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalForwardState {
    Starting,
    Running {
        bound: SocketAddr,
        active_relays: usize,
        completed_relays: u64,
        failed_relays: u64,
    },
    PassphraseRequired,
    PassphraseRejected,
    PasswordRequired,
    PasswordRejected,
    Stopped,
    Failed(String),
}

impl LocalForwardState {
    pub fn terminal(&self) -> bool {
        !matches!(self, Self::Starting | Self::Running { .. })
    }
}

pub struct LocalForward {
    profile: ProfileId,
    cancel: CancellationToken,
    state: watch::Receiver<LocalForwardState>,
}

impl LocalForward {
    /// The caller confirms the exact frozen rule/profile and owns this unique
    /// attempt handle. Recheck the profile against a fresh atomic catalog read
    /// before starting any socket operation; unrelated edits need not invalidate.
    pub fn start(
        store: &ProfileStore,
        profile: &SavedProfile,
        spec: LocalForwardSpec,
        secret: Option<ForwardSecret>,
    ) -> io::Result<Self> {
        spec.validate()?;
        Self::start_mode(
            store,
            profile,
            spec.listen,
            ForwardMode::Local {
                host: spec.remote_host,
                port: spec.remote_port,
            },
            secret,
        )
    }

    /// Same single authenticated owner, relay cap and cancellation lifecycle
    /// as fixed forwarding. This does not grant a SOCKS client shell access.
    pub fn start_dynamic(
        store: &ProfileStore,
        profile: &SavedProfile,
        spec: DynamicForwardSpec,
        secret: Option<ForwardSecret>,
    ) -> io::Result<Self> {
        spec.validate()?;
        Self::start_mode(store, profile, spec.listen, ForwardMode::Dynamic, secret)
    }

    fn start_mode(
        store: &ProfileStore,
        profile: &SavedProfile,
        listen: SocketAddr,
        mode: ForwardMode,
        secret: Option<ForwardSecret>,
    ) -> io::Result<Self> {
        let target = profile.profile.target()?;
        store.verify_records(std::slice::from_ref(profile))?;
        let secret = match (&target.auth, secret) {
            (TargetAuth::PrivateKey(_), Some(ForwardSecret::Passphrase(p))) => {
                Some(AttemptSecret::KeyPassphrase(p))
            }
            (TargetAuth::Password, Some(ForwardSecret::Password(p))) => {
                Some(AttemptSecret::Password(p))
            }
            (_, None) => None,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "认证方式已变化，请重新审核转发连接。",
                ));
            }
        };
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (tx, state) = watch::channel(LocalForwardState::Starting);
        std::thread::Builder::new()
            .name("nexaterm-local-forward".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        tx.send_replace(LocalForwardState::Failed("无法启动转发任务。".into()));
                        return;
                    }
                };
                let final_state =
                    runtime.block_on(run(listen, mode, target, secret, &worker_cancel, &tx));
                // Drop remaining russh tasks/sockets even if the server never
                // answers disconnect. Don't block UI on the SSH thread.
                runtime.shutdown_timeout(CLOSE_LIMIT);
                tx.send_replace(final_state);
            })?;
        Ok(Self {
            profile: profile.id.clone(),
            cancel,
            state,
        })
    }

    pub fn profile(&self) -> &ProfileId {
        &self.profile
    }

    pub fn snapshot(&self) -> LocalForwardState {
        let result = self.state.borrow().clone();
        if !result.terminal() && self.state.has_changed().is_err() {
            LocalForwardState::Failed("转发任务异常结束，未收到最终回执。".into())
        } else {
            result
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<LocalForwardState> {
        self.state.clone()
    }

    /// Idempotent request. Terminal receipt arrives only after relays and the
    /// SSH owner have shut down; closed/failed handles cannot be restarted.
    pub fn stop(&self) {
        self.cancel.cancel();
    }
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run(
    listen: SocketAddr,
    mode: ForwardMode,
    target: crate::Target,
    secret: Option<AttemptSecret>,
    cancel: &CancellationToken,
    state: &watch::Sender<LocalForwardState>,
) -> LocalForwardState {
    let listener = tokio::select! {
        biased;
        _ = cancel.cancelled() => return LocalForwardState::Stopped,
        bound = TcpListener::bind(listen) => match bound {
            Ok(listener) => listener,
            Err(_) => return LocalForwardState::Failed("无法绑定本地转发端口。".into()),
        }
    };
    let bound = match listener.local_addr() {
        Ok(addr) if addr == listen && addr.ip().is_loopback() => addr,
        _ => return LocalForwardState::Failed("本地转发监听地址无效。".into()),
    };
    // Do not accept any client or send a forwarding request before the exact
    // target's host pin and selected authentication succeed.
    let connection = tokio::select! {
        biased;
        _ = cancel.cancelled() => return LocalForwardState::Stopped,
        opened = timeout(START_LIMIT, connect_authenticated(target, secret)) => match opened {
            Ok(Ok(connection)) => Arc::new(connection),
            Ok(Err(StartError::PassphraseRequired)) => return LocalForwardState::PassphraseRequired,
            Ok(Err(StartError::PassphraseRejected)) => return LocalForwardState::PassphraseRejected,
            Ok(Err(StartError::PasswordRequired)) => return LocalForwardState::PasswordRequired,
            Ok(Err(StartError::PasswordRejected)) => return LocalForwardState::PasswordRejected,
            Ok(Err(StartError::Failed(error))) => return LocalForwardState::Failed(error),
            Err(_) => return LocalForwardState::Failed("转发连接或认证超时。".into()),
        }
    };
    let mut relays = JoinSet::new();
    let mut completed = 0_u64;
    let mut failed = 0_u64;
    let mut health = interval(CLOSED_POLL);
    let result = loop {
        if cancel.is_cancelled() {
            break LocalForwardState::Stopped;
        }
        if connection.is_closed() {
            break LocalForwardState::Failed("转发 SSH 连接已断开。".into());
        }
        state.send_if_modified(|current| {
            let next = LocalForwardState::Running {
                bound,
                active_relays: relays.len(),
                completed_relays: completed,
                failed_relays: failed,
            };
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break LocalForwardState::Stopped,
            result = relays.join_next(), if !relays.is_empty() => {
                match result {
                    Some(Ok(RelayOutcome::Complete)) => completed = completed.saturating_add(1),
                    Some(Ok(RelayOutcome::Rejected)) => failed = failed.saturating_add(1),
                    // A timed out channel open may have been accepted after the
                    // deadline. Retire the entire dedicated SSH connection; a
                    // receiver drop is not a remote cancellation acknowledgement.
                    Some(Ok(RelayOutcome::OpenTimedOut)) => break LocalForwardState::Failed(
                        "转发通道打开超时，已停止本次连接；不会自动重试。".into()
                    ),
                    Some(Ok(RelayOutcome::OpenUnknown)) => break LocalForwardState::Failed(
                        "转发通道打开结果不明，已停止本次连接；不会自动重试。".into()
                    ),
                    Some(Ok(RelayOutcome::CloseUnknown)) => break LocalForwardState::Failed(
                        "转发通道关闭未能提交，已停止本次连接；不会自动重试。".into()
                    ),
                    _ => break LocalForwardState::Failed("转发任务异常结束。".into()),
                }
            }
            accepted = listener.accept(), if relays.len() < MAX_RELAYS => {
                match accepted {
                    Ok((stream, peer)) => {
                        // Numeric loopback bind is the primary barrier; check
                        // the accepted socket as well, never pass other peers.
                        if !peer.ip().is_loopback() {
                            continue;
                        }
                        relays.spawn(relay(connection.clone(), stream, peer, mode.clone()));
                    }
                    Err(_) => break LocalForwardState::Failed("本地转发监听失败。".into()),
                }
            }
            _ = health.tick() => {}
        }
    };
    // Close listener first, abort every accepted client, then retire the
    // dedicated SSH transport. No detached relay survives this owner.
    drop(listener);
    relays.abort_all();
    while relays.join_next().await.is_some() {}
    let _ = timeout(
        CLOSE_LIMIT,
        connection.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    result
}

enum RelayOutcome {
    Complete,
    Rejected,
    OpenTimedOut,
    OpenUnknown,
    CloseUnknown,
}

async fn relay(
    connection: Arc<SshClient>,
    mut local: TcpStream,
    peer: SocketAddr,
    mode: ForwardMode,
) -> RelayOutcome {
    let dynamic = matches!(mode, ForwardMode::Dynamic);
    let (host, port) = match mode {
        ForwardMode::Local { host, port } => (host, port),
        ForwardMode::Dynamic => match socks5::request(&mut local).await {
            Ok(target) => target,
            Err(()) => return RelayOutcome::Rejected,
        },
    };
    // Copy only bytes of this accepted client, never a PTY or another pane.
    let mut channel = match timeout(
        CHANNEL_OPEN_LIMIT,
        connection.channel_open_direct_tcpip(
            host,
            u32::from(port),
            peer.ip().to_string(),
            u32::from(peer.port()),
        ),
    )
    .await
    {
        Ok(Ok(channel)) => channel,
        Ok(Err(russh::Error::ChannelOpenFailure(reason))) => {
            if dynamic {
                let code = if reason == russh::ChannelOpenFailure::AdministrativelyProhibited {
                    2
                } else {
                    1
                };
                let _ = socks5::reply(&mut local, code).await;
            }
            return RelayOutcome::Rejected;
        }
        Ok(Err(_)) => {
            if dynamic {
                let _ = socks5::reply(&mut local, 1).await;
            }
            return RelayOutcome::OpenUnknown;
        }
        Err(_) => {
            if dynamic {
                let _ = socks5::reply(&mut local, 1).await;
            }
            return RelayOutcome::OpenTimedOut;
        }
    };
    // Keep the Channel owner instead of into_stream's asynchronous
    // close-on-drop: wait for the actual Close enqueue before freeing a relay
    // slot. This avoids an unbounded backlog of detached close tasks.
    // Success means the SSH channel really opened, not just accepted TCP or
    // parsed SOCKS. No payload is relayed if the reply could not be written.
    let result = if dynamic && socks5::reply(&mut local, 0).await.is_err() {
        Err(io::Error::other("SOCKS client disconnected"))
    } else {
        let writer = channel.make_writer();
        let mut remote = tokio::io::join(channel.make_reader(), writer);
        copy_bidirectional(&mut local, &mut remote).await
    };
    let _ = timeout(CLOSE_LIMIT, local.shutdown()).await;
    // The close receipt is local queue admission, not remote acknowledgement.
    // If it cannot be enqueued, retire the entire dedicated transport.
    if !matches!(timeout(CLOSE_LIMIT, channel.close()).await, Ok(Ok(()))) {
        return RelayOutcome::CloseUnknown;
    }
    if result.is_ok() {
        RelayOutcome::Complete
    } else {
        RelayOutcome::Rejected
    }
}
