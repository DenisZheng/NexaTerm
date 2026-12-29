//! Standalone reverse forwarding. A dedicated, pinned SSH owner accepts only
//! the exact confirmed loopback registration and targets one frozen local
//! loopback socket. No peer-supplied address is ever dialed.
use super::{
    CLOSED_POLL, LocalForwardState, MAX_RELAYS, RelayOutcome, copy_relay, finish_channel,
    start_error_state,
};
use crate::transport::{
    CLOSE_LIMIT, START_LIMIT, SshChannel, SshClient, connect_authenticated_with_remote,
};
use crate::{AttemptInputs, Target};
use russh::{Disconnect, client};
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{interval, timeout},
};
use tokio_util::sync::CancellationToken;

const REGISTER_LIMIT: Duration = Duration::from_secs(10);
const CANCEL_LIMIT: Duration = Duration::from_secs(5);
const LOCAL_DIAL_LIMIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteForwardSpec {
    pub listen: SocketAddr,
    pub destination: SocketAddr,
}

impl RemoteForwardSpec {
    pub fn validate(&self) -> io::Result<()> {
        fn explicit_loopback(addr: SocketAddr) -> bool {
            addr.ip().is_loopback()
                && addr.port() != 0
                && match addr {
                    SocketAddr::V4(_) => true,
                    SocketAddr::V6(addr) => addr.scope_id() == 0 && addr.flowinfo() == 0,
                }
        }
        if !explicit_loopback(self.listen) || !explicit_loopback(self.destination) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "反向转发仅支持明确的远端、本机回环地址及非零端口。",
            ));
        }
        Ok(())
    }
}

struct Incoming {
    channel: SshChannel,
    // Capacity covers enqueued and running relays, including the local dial.
    _permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub(crate) struct RemoteDispatch {
    address: String,
    port: u32,
    active: Arc<AtomicBool>,
    capacity: Arc<Semaphore>,
    sender: mpsc::Sender<Incoming>,
    cancel: CancellationToken,
}

impl RemoteDispatch {
    fn new(listen: SocketAddr, cancel: CancellationToken) -> (Self, mpsc::Receiver<Incoming>) {
        let (sender, receiver) = mpsc::channel(MAX_RELAYS);
        (
            Self {
                address: listen.ip().to_string(),
                port: u32::from(listen.port()),
                active: Arc::new(AtomicBool::new(false)),
                capacity: Arc::new(Semaphore::new(MAX_RELAYS)),
                sender,
                cancel,
            },
            receiver,
        )
    }

    pub(crate) fn offer(
        &self,
        channel: SshChannel,
        connected_address: &str,
        connected_port: u32,
        session: &mut client::Session,
    ) -> Result<(), russh::Error> {
        // Exact canonical wire address, exact port, only after registration
        // success and before stop. Never trust originator metadata or use it
        // as a destination. No blocking queue operation in the SSH handler.
        if !self.active.load(Ordering::Acquire)
            || self.cancel.is_cancelled()
            || connected_address != self.address
            || connected_port != self.port
        {
            return session.close(channel.id());
        }
        let Ok(permit) = self.capacity.clone().try_acquire_owned() else {
            return session.close(channel.id());
        };
        let incoming = Incoming {
            channel,
            _permit: permit,
        };
        if let Err(error) = self.sender.try_send(incoming) {
            return session.close(error.into_inner().channel.id());
        }
        Ok(())
    }
}

pub(super) async fn run(
    listen: SocketAddr,
    destination: SocketAddr,
    target: Target,
    credentials: AttemptInputs,
    cancel: &CancellationToken,
    state: &watch::Sender<LocalForwardState>,
) -> LocalForwardState {
    let (dispatch, mut receiver) = RemoteDispatch::new(listen, cancel.clone());
    let connection = tokio::select! {
        biased;
        _ = cancel.cancelled() => return LocalForwardState::Stopped,
        opened = timeout(START_LIMIT, connect_authenticated_with_remote(target, credentials, Some(dispatch.clone()), cancel)) => match opened {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => return start_error_state(error),
            Err(_) => return LocalForwardState::Failed("反向转发连接或认证超时。".into()),
        }
    };
    if cancel.is_cancelled() {
        disconnect(&connection).await;
        return LocalForwardState::Stopped;
    }
    // A fixed nonzero port has an empty successful RFC4254 reply, represented
    // by russh as zero. A nonempty/other-port response is not our exact grant.
    let registered = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = timeout(REGISTER_LIMIT, connection.tcpip_forward(dispatch.address.clone(), dispatch.port)) => Some(result),
    };
    match registered {
        Some(Ok(Ok(0))) => {}
        None => {
            // Request may already have reached server. Do not claim stop
            // unless the exact cancellation is acknowledged.
            let stopped = cancel_registration(&connection, &dispatch).await;
            disconnect(&connection).await;
            return if stopped {
                LocalForwardState::Stopped
            } else {
                LocalForwardState::RemoteCancelUnconfirmed(
                    "反向监听注册已取消，但远端撤销未确认；已断开专用 SSH。".into(),
                )
            };
        }
        Some(Ok(Err(russh::Error::RequestDenied))) => {
            disconnect(&connection).await;
            return LocalForwardState::Failed("远端未确认反向监听请求。".into());
        }
        _ => {
            // Timeout, unexpected success payload or broken transport may
            // mean a remote listener exists. Try one exact cancellation, then
            // disconnect; never automatically register again.
            let cancelled = cancel_registration(&connection, &dispatch).await;
            disconnect(&connection).await;
            return if cancelled {
                LocalForwardState::Failed("反向监听注册结果异常，远端已确认撤销。".into())
            } else {
                LocalForwardState::RemoteCancelUnconfirmed(
                    "反向监听注册结果异常，远端撤销未确认；已断开专用 SSH。".into(),
                )
            };
        }
    }
    // For safety, even a valid channel arriving before this confirmed state
    // is closed. A subsequent accepted channel must match this registration.
    dispatch.active.store(true, Ordering::Release);
    let mut relays = JoinSet::new();
    let mut completed = 0_u64;
    let mut failed = 0_u64;
    let mut health = interval(CLOSED_POLL);
    let result = loop {
        if cancel.is_cancelled() {
            break LocalForwardState::Stopped;
        }
        if connection.is_closed() {
            break LocalForwardState::Failed("反向转发 SSH 连接已断开。".into());
        }
        state.send_if_modified(|current| {
            let next = LocalForwardState::Running {
                bound: listen,
                active_relays: MAX_RELAYS - dispatch.capacity.available_permits(),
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
            result = relays.join_next(), if !relays.is_empty() => match result {
                Some(Ok(RelayOutcome::Complete)) => completed = completed.saturating_add(1),
                Some(Ok(RelayOutcome::Rejected)) => failed = failed.saturating_add(1),
                _ => break LocalForwardState::Failed("反向通道关闭或任务结果未确认，已停止本次转发。".into()),
            },
            incoming = receiver.recv() => match incoming {
                Some(incoming) => {
                    relays.spawn(relay(incoming, destination, cancel.clone()));
                }
                None => break LocalForwardState::Failed("反向转发通道队列已关闭。".into()),
            },
            _ = health.tick() => {}
        }
    };
    // Retire admission first. No new local TCP dial may begin while remote
    // cancel is pending; any queued channel dies with this SSH owner.
    dispatch.active.store(false, Ordering::Release);
    receiver.close();
    drop(receiver);
    relays.abort_all();
    while relays.join_next().await.is_some() {}
    let cancelled = cancel_registration(&connection, &dispatch).await;
    disconnect(&connection).await;
    if cancelled {
        result
    } else {
        match result {
            LocalForwardState::Failed(message) => LocalForwardState::RemoteCancelUnconfirmed(
                format!("{message} 远端撤销未确认；已断开专用 SSH。"),
            ),
            _ => LocalForwardState::RemoteCancelUnconfirmed(
                "远端撤销未确认；已断开专用 SSH。".into(),
            ),
        }
    }
}

async fn relay(
    incoming: Incoming,
    destination: SocketAddr,
    cancel: CancellationToken,
) -> RelayOutcome {
    // Keep the owned permit until the relay completes/close enqueues.
    let Incoming { channel, _permit } = incoming;
    let local = tokio::select! {
        biased;
        _ = cancel.cancelled() => return finish_channel(channel, false).await,
        dialed = timeout(LOCAL_DIAL_LIMIT, TcpStream::connect(destination)) => match dialed {
            Ok(Ok(local)) => local,
            _ => return finish_channel(channel, false).await,
        }
    };
    copy_relay(channel, local).await
}

async fn cancel_registration(connection: &SshClient, dispatch: &RemoteDispatch) -> bool {
    matches!(
        timeout(
            CANCEL_LIMIT,
            connection.cancel_tcpip_forward(dispatch.address.clone(), dispatch.port)
        )
        .await,
        Ok(Ok(()))
    )
}

async fn disconnect(connection: &SshClient) {
    let _ = timeout(
        CLOSE_LIMIT,
        connection.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
}
