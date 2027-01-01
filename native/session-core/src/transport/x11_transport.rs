//! Explicit reviewed X11 route and actual SSH channel admission. Intentionally
//! a Linux-only explicit local identity review factory; no arbitrary public
//! provider or X11 on ordinary SSH (including vault, jump,
//! proxy, test and forwarding) always has no X11 dispatch.
use super::{CLOSE_LIMIT, SshChannel, StartError};
use crate::{
    AttemptInputs, Target,
    x11::{
        self, ChannelLease, ForwardOwner, LocalDisplay, LocalPeer, PreparedX11, RequestOutcome,
        Revocation, X11Error,
    },
};
use russh::client;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const QUEUE_LIMIT: usize = 4; // same owner cap as x11::Dispatch
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(2);

trait LocalIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> LocalIo for T {}
type Stream = Box<dyn LocalIo>;
type AcquireFuture = Pin<Box<dyn Future<Output = Result<LocalPeer<Stream>, X11Error>> + Send>>;
trait Provider: Send + Sync {
    fn acquire(&self, display: LocalDisplay) -> AcquireFuture;
}

#[cfg(target_os = "linux")]
impl Provider for x11::linux_provider::LinuxProvider {
    fn acquire(&self, display: LocalDisplay) -> AcquireFuture {
        let future = x11::linux_provider::LinuxProvider::acquire(self, display);
        Box::pin(async move {
            let peer = future.await.map_err(|_| X11Error::LocalAcquireFailed)?;
            Ok(peer.map_stream(|stream| Box::new(stream) as Stream))
        })
    }
}

/// Opaque single-use owner approval. Public Connection entry accepts this
/// type. Only the fixed Linux local review factory, or private synthetic
/// tests, can mint it. No arbitrary provider/relay destination, no inherited
/// X11 option on other SSH routes.
pub struct ReviewedAttempt {
    target: Target,
    inputs: AttemptInputs,
    prepared: PreparedX11,
    provider: Arc<dyn Provider>,
}
impl ReviewedAttempt {
    #[cfg(target_os = "linux")]
    pub(crate) fn from_linux_review(
        target: Target,
        inputs: AttemptInputs,
        local: x11::linux_provider::ApprovedLocal,
    ) -> Result<Self, x11::LinuxReviewError> {
        use x11::linux_provider::LinuxProvider;
        let prepared = PreparedX11::prepare(local.display())
            .map_err(|_| x11::LinuxReviewError::PrepareFailed)?;
        let provider = Arc::new(LinuxProvider::new(local, prepared.revocation()));
        Ok(Self {
            target,
            inputs,
            prepared,
            provider,
        })
    }
    pub(crate) fn revocation(&self) -> Revocation {
        self.prepared.revocation()
    }
    pub(super) fn into_parts(self) -> (Target, AttemptInputs, Pending) {
        let Self {
            target,
            inputs,
            prepared,
            provider,
        } = self;
        let (sender, receiver) = mpsc::channel(QUEUE_LIMIT);
        let dispatch = IncomingDispatch {
            core: prepared.dispatch(),
            sender,
        };
        (
            target,
            inputs,
            Pending {
                prepared,
                provider,
                dispatch,
                receiver,
            },
        )
    }
}

struct Incoming {
    channel: SshChannel,
    lease: ChannelLease,
}
#[derive(Clone)]
pub(super) struct IncomingDispatch {
    core: x11::Dispatch,
    sender: mpsc::Sender<Incoming>,
}
impl IncomingDispatch {
    pub(super) async fn offer(&self, channel: SshChannel, reply: client::ChannelOpenHandle) {
        // Drop the open handle on any inactive/revoked/overflow grant.
        let Ok(lease) = self.core.try_channel() else {
            return;
        };
        let Ok(slot) = self.sender.try_reserve() else {
            return;
        };
        if lease.ensure_current().is_err() {
            return;
        }
        reply.accept().await;
        slot.send(Incoming { channel, lease });
    }
}

pub(super) struct Pending {
    prepared: PreparedX11,
    provider: Arc<dyn Provider>,
    dispatch: IncomingDispatch,
    receiver: mpsc::Receiver<Incoming>,
}
impl Pending {
    pub(super) fn dispatch(&self) -> IncomingDispatch {
        self.dispatch.clone()
    }
    pub(crate) fn revocation(&self) -> Revocation {
        self.prepared.revocation()
    }
    // Caller has freshly pinned the SSH host, completed chosen auth and
    // received the PTY's success on this same terminal channel. The request
    // sends fake cookie only. russh takes an owned String (0.67.1 has no
    // zeroizing request API); its request serialization does not log the
    // value at info/error. Workspace compiles Debug/Trace out. No real cookie
    // is ever passed into russh request parameters or retained in this route.
    pub(super) async fn request(&self, channel: &SshChannel) -> Result<(), StartError> {
        let revocation = self.revocation();
        let cookie = self.prepared.request_cookie();
        tokio::select! {biased;
            _=revocation.cancelled()=>Err("X11 转发审核已撤销；未发送新的请求。".into()),
            result=channel.request_x11(true,false,self.prepared.auth_protocol(),cookie.as_str(),self.prepared.screen())=>
                result.map_err(|_|StartError::from("无法发送 X11 转发请求。")),
        }
    }
    /// Called only for matching actual CHANNEL_SUCCESS after request send.
    pub(super) fn activate(self) -> Result<Session, StartError> {
        let Self {
            prepared,
            provider,
            dispatch: _,
            receiver,
        } = self;
        let revocation = prepared.revocation();
        let owner = prepared
            .activate_after_ack(RequestOutcome::Accepted)
            .map_err(|_| StartError::from("X11 转发审核已撤销。"))?;
        let driver_revocation = revocation.clone();
        let driver = tokio::spawn(drive(owner, driver_revocation, receiver, provider));
        Ok(Session {
            revocation,
            driver: Some(driver),
        })
    }
}

/// Retained by exactly the opened terminal session, including cancellation and
/// startup error paths. Synchronous Drop revokes; normal teardown explicitly
/// waits bounded cleanup before disconnecting the authenticated SSH transport.
pub(super) struct Session {
    revocation: Revocation,
    driver: Option<JoinHandle<()>>,
}
impl Session {
    pub(super) async fn close(mut self) {
        self.revocation.revoke();
        if let Some(mut driver) = self.driver.take()
            && timeout(SHUTDOWN_LIMIT + Duration::from_millis(300), &mut driver)
                .await
                .is_err()
        {
            driver.abort();
            let _ = driver.await;
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.revocation.revoke();
    }
}

async fn drive(
    owner: ForwardOwner,
    revocation: Revocation,
    mut receiver: mpsc::Receiver<Incoming>,
    provider: Arc<dyn Provider>,
) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {biased;
            _=revocation.cancelled()=>break,
            incoming=receiver.recv(), if tasks.len() < QUEUE_LIMIT=>match incoming{
                Some(incoming)=>{let provider=provider.clone();tasks.spawn(relay_channel(incoming,provider));},
                None=>break,
            },
            _=tasks.join_next(), if !tasks.is_empty()=>{},
        }
    }
    owner.revoke();
    receiver.close();
    // Bounds are enforced at handler admission; no unbounded pending tasks.
    // Pending channels never acquire local X11 when the owner was revoked,
    // but must still be explicitly closed on the SSH transport.
    while let Ok(incoming) = receiver.try_recv() {
        tasks.spawn(async move {
            let _ = timeout(CLOSE_LIMIT, incoming.channel.close()).await;
            drop(incoming.lease);
        });
    }
    if timeout(SHUTDOWN_LIMIT, async {
        while tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

async fn relay_channel(incoming: Incoming, provider: Arc<dyn Provider>) {
    let Incoming { channel, lease } = incoming;
    // Do not consume Channel into_stream (close-on-drop is not a concrete
    // close acknowledgement). Retain exact write half and explicitly close
    // the same SSH channel after normal completion, invalid auth or revoke.
    let (mut read, write) = channel.split();
    let stream = tokio::io::join(read.make_reader(), write.make_writer());
    let _ = lease
        .relay(stream, move |display| provider.acquire(display))
        .await;
    let _ = timeout(CLOSE_LIMIT, write.close()).await;
}

// Real russh protocol fixture over in-memory duplex streams. Only compiled on
// Linux, where the production capability is eligible. No TCP/Unix bind or
// real SSH target, no local user data, xauth or production credential paths.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::transport::{Pin as HostPin, PtyCodec, SshClient, authenticate, open_terminal};
    use crate::{SshPassword, TargetAuth};
    use russh::{
        Channel, ChannelId, ChannelMsg, Disconnect, MethodKind, MethodSet, Pty,
        keys::{Algorithm, HashAlg, PrivateKey},
        server::{self, Auth, Msg},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use terminal_runtime::Viewport;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex},
        sync::{oneshot, watch},
    };
    use zeroize::Zeroizing;

    const FIXTURE_PASSWORD: &str = "synthetic x11 fixture only";
    const REAL_COOKIE: [u8; 16] = [0x65; 16];
    const TEST_LIMIT: Duration = Duration::from_secs(5);
    #[derive(Clone, Copy)]
    enum Mode {
        Hold,
        Deny,
        Accept,
    }
    struct Request {
        id: ChannelId,
        fake: Zeroizing<String>,
    }
    struct Peer {
        mode: Mode,
        requests: mpsc::UnboundedSender<Request>,
        auth: Arc<AtomicUsize>,
        shell: Arc<AtomicUsize>,
        channels: Vec<Channel<Msg>>,
    }
    impl server::Handler for Peer {
        type Error = russh::Error;
        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            self.auth.fetch_add(1, Ordering::SeqCst);
            Ok(if user == "fixture" && password == FIXTURE_PASSWORD {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }
        async fn channel_open_session(
            &mut self,
            channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.channels.push(channel);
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
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(id)
        }
        async fn x11_request(
            &mut self,
            id: ChannelId,
            single: bool,
            protocol: &str,
            token: &str,
            screen: u32,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            assert!(!single && protocol == "MIT-MAGIC-COOKIE-1" && screen == 2);
            assert!(token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()));
            let _ = self.requests.send(Request {
                id,
                fake: Zeroizing::new(token.into()),
            });
            match self.mode {
                Mode::Hold => Ok(()),
                Mode::Deny => session.channel_failure(id),
                Mode::Accept => session.channel_success(id),
            }
        }
        async fn shell_request(
            &mut self,
            id: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.shell.fetch_add(1, Ordering::SeqCst);
            session.channel_success(id)
        }
    }
    struct SyntheticProvider {
        calls: Arc<AtomicUsize>,
        local: mpsc::UnboundedSender<DuplexStream>,
    }
    impl Provider for SyntheticProvider {
        fn acquire(&self, display: LocalDisplay) -> AcquireFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let (stream, peer) = duplex(256);
            let _ = self.local.send(peer);
            Box::pin(async move {
                Ok(LocalPeer::new(
                    display,
                    Box::new(stream) as Stream,
                    x11::Cookie::from_bytes(Zeroizing::new(REAL_COOKIE)),
                ))
            })
        }
    }
    type OpenResult = (
        SshClient,
        std::result::Result<(SshChannel, terminal_runtime::Terminal, Option<Session>), StartError>,
    );
    struct Fixture {
        client: Option<SshClient>,
        pending: Option<Pending>,
        handle: server::Handle,
        requests: mpsc::UnboundedReceiver<Request>,
        local: mpsc::UnboundedReceiver<DuplexStream>,
        calls: Arc<AtomicUsize>,
        auth: Arc<AtomicUsize>,
        shell: Arc<AtomicUsize>,
        server: JoinHandle<()>,
    }
    impl Fixture {
        async fn new(mode: Mode, enable_x11: bool) -> Self {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let fingerprint = key.public_key().fingerprint(HashAlg::Sha256);
            let target = Target {
                address: "fixture.invalid:22".into(),
                user: "fixture".into(),
                auth: TargetAuth::Password,
                host_key: fingerprint,
                proxy: None,
            };
            let inputs = AttemptInputs::new()
                .with_password(SshPassword::new(FIXTURE_PASSWORD.into()).unwrap());
            let (local_tx, local) = mpsc::unbounded_channel();
            let calls = Arc::new(AtomicUsize::new(0));
            let (target, inputs, pending) = if enable_x11 {
                // Explicit fixture review: the complete synthetic Target and
                // local display are consumed with one provider. No production
                // factory can mint ReviewedAttempt or configure its provider.
                let approved = ReviewedAttempt {
                    target,
                    inputs,
                    prepared: PreparedX11::prepare(LocalDisplay::parse(":9.2").unwrap()).unwrap(),
                    provider: Arc::new(SyntheticProvider {
                        calls: calls.clone(),
                        local: local_tx,
                    }),
                };
                let (target, inputs, pending) = approved.into_parts();
                (target, inputs, Some(pending))
            } else {
                (target, inputs, None)
            };
            let (request_tx, requests) = mpsc::unbounded_channel();
            let auth = Arc::new(AtomicUsize::new(0));
            let shell = Arc::new(AtomicUsize::new(0));
            let peer = Peer {
                mode,
                requests: request_tx,
                auth: auth.clone(),
                shell: shell.clone(),
                channels: Vec::new(),
            };
            let mut config = server::Config::default();
            config.keys = vec![key];
            config.methods = MethodSet::from(&[MethodKind::Password][..]);
            config.auth_rejection_time = Duration::ZERO;
            let config = Arc::new(config);
            let (client_stream, server_stream) = duplex(1024 * 1024);
            let (handle_tx, handle_rx) = oneshot::channel();
            let server = tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, server_stream, peer).await {
                    let _ = handle_tx.send(session.handle());
                    let _ = session.await;
                }
            });
            let pin = HostPin {
                expected: target.host_key,
                rejected: Arc::new(Mutex::new(None)),
                remote_forward: None,
                x11: pending.as_ref().map(Pending::dispatch),
            };
            let mut client = timeout(
                TEST_LIMIT,
                client::connect_stream(Arc::new(client::Config::default()), client_stream, pin),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                authenticate(&mut client, target.user, target.auth, inputs.ssh)
                    .await
                    .is_ok()
            );
            let handle = timeout(TEST_LIMIT, handle_rx).await.unwrap().unwrap();
            Self {
                client: Some(client),
                pending,
                handle,
                requests,
                local,
                calls,
                auth,
                shell,
                server,
            }
        }
        fn open(&mut self) -> JoinHandle<OpenResult> {
            let client = self.client.take().unwrap();
            let pending = self.pending.take();
            tokio::spawn(async move {
                let (_tx, mut size) = watch::channel(Viewport::new(80, 24));
                let result = open_terminal(
                    &client,
                    &mut size,
                    &mut crate::remote_cwd::Observer::default(),
                    &mut PtyCodec::new(crate::terminal_encoding::TerminalEncoding::Utf8).unwrap(),
                    pending,
                )
                .await;
                (client, result)
            })
        }
        async fn open_incoming(&self) -> Channel<Msg> {
            timeout(
                TEST_LIMIT,
                self.handle
                    .channel_open_x11("untrusted.origin.invalid", 12345),
            )
            .await
            .unwrap()
            .unwrap()
        }
        async fn reject_incoming(&self) {
            let result = timeout(
                TEST_LIMIT,
                self.handle
                    .channel_open_x11("untrusted.origin.invalid", 12345),
            )
            .await
            .unwrap();
            assert!(matches!(
                result,
                Err(russh::Error::ChannelOpenFailure(
                    russh::ChannelOpenFailure::AdministrativelyProhibited
                ))
            ));
        }
        async fn request(&mut self) -> Request {
            timeout(TEST_LIMIT, self.requests.recv())
                .await
                .unwrap()
                .unwrap()
        }
        fn provider_not_used(&self) {
            assert_eq!(self.calls.load(Ordering::SeqCst), 0);
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }
    async fn explicit_close(channel: &mut Channel<Msg>) {
        timeout(TEST_LIMIT, async {
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Close) => break,
                    Some(_) => {}
                    None => panic!("expected actual SSH channel close"),
                }
            }
        })
        .await
        .unwrap();
    }
    async fn disconnect(client: &SshClient) {
        let _ = client.disconnect(Disconnect::ByApplication, "", "").await;
    }
    fn setup(cookie: &[u8; 16]) -> Vec<u8> {
        let mut packet = vec![0u8; 48];
        packet[0] = b'l';
        packet[2..4].copy_from_slice(&11u16.to_le_bytes());
        packet[6..8].copy_from_slice(&18u16.to_le_bytes());
        packet[8..10].copy_from_slice(&16u16.to_le_bytes());
        packet[12..30].copy_from_slice(b"MIT-MAGIC-COOKIE-1");
        packet[32..48].copy_from_slice(cookie);
        packet
    }
    fn decode_fake(request: &Request) -> Zeroizing<[u8; 16]> {
        let mut result = Zeroizing::new([0; 16]);
        for (i, byte) in result.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&request.fake[i * 2..i * 2 + 2], 16).unwrap();
        }
        result
    }

    #[tokio::test]
    async fn ordinary_ssh_unsolicited_x11_rejected_before_confirmation_without_provider() {
        let fixture = Fixture::new(Mode::Accept, false).await;
        fixture.reject_incoming().await;
        fixture.provider_not_used();
        assert_eq!(fixture.auth.load(Ordering::SeqCst), 1);
        disconnect(fixture.client.as_ref().unwrap()).await;
    }

    #[tokio::test]
    async fn confirmed_x11_ack_orders_admission_and_rejects_bad_cookie_then_revoke() {
        let mut fixture = Fixture::new(Mode::Hold, true).await;
        let open = fixture.open();
        let request = fixture.request().await;
        assert_eq!(fixture.auth.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 0);
        let fake = decode_fake(&request);
        // Early incoming, even after server has seen the fake cookie but
        // before its positive request reply, must be rejected before confirmation.
        fixture.reject_incoming().await;
        fixture.provider_not_used();
        fixture.handle.channel_success(request.id).await.unwrap();
        let (client, result) = timeout(TEST_LIMIT, open).await.unwrap().unwrap();
        let (_terminal, _model, owner) = result.ok().unwrap();
        let owner = owner.unwrap();
        let mut wrong = fixture.open_incoming().await;
        let mut other = *fake;
        other[0] ^= 1;
        wrong.data_bytes(setup(&other)).await.unwrap();
        explicit_close(&mut wrong).await;
        fixture.provider_not_used();
        let mut valid = fixture.open_incoming().await;
        let mut data = setup(&fake);
        data.extend_from_slice(b"tail");
        valid.data_bytes(data).await.unwrap();
        let mut peer = timeout(TEST_LIMIT, fixture.local.recv())
            .await
            .unwrap()
            .unwrap();
        let mut received = [0u8; 52];
        timeout(TEST_LIMIT, peer.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert!(received[..48] == setup(&REAL_COOKIE));
        assert_eq!(&received[48..], b"tail");
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
        peer.write_all(b"reply").await.unwrap();
        let reply = timeout(TEST_LIMIT, async {
            loop {
                match valid.wait().await {
                    Some(ChannelMsg::Data { data }) => break data,
                    None | Some(ChannelMsg::Close) => panic!("fixture channel closed before reply"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(reply.as_ref(), b"reply");
        owner.close().await;
        explicit_close(&mut valid).await;
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
        fixture.reject_incoming().await;
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
        disconnect(&client).await;
    }

    #[tokio::test]
    async fn denied_x11_reply_no_shell_no_local_provider_and_no_late_admission() {
        let mut fixture = Fixture::new(Mode::Deny, true).await;
        let open = fixture.open();
        let _request = fixture.request().await;
        let (client, result) = timeout(TEST_LIMIT, open).await.unwrap().unwrap();
        assert!(matches!(result, Err(StartError::Failed(_))));
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 0);
        fixture.provider_not_used();
        fixture.reject_incoming().await;
        fixture.provider_not_used();
        disconnect(&client).await;
    }

    #[tokio::test]
    async fn revoked_while_waiting_x11_ack_never_activates_even_after_late_success() {
        let mut fixture = Fixture::new(Mode::Hold, true).await;
        let revoke = fixture.pending.as_ref().unwrap().revocation();
        let open = fixture.open();
        let request = fixture.request().await;
        revoke.revoke();
        let (client, result) = timeout(TEST_LIMIT, open).await.unwrap().unwrap();
        assert!(matches!(result, Err(StartError::Failed(_))));
        // Even if the trusted peer's late wire ACK arrives, reviewed owner is
        // consumed/revoked and no incoming channel can start local acquisition.
        let _ = fixture.handle.channel_success(request.id).await;
        fixture.reject_incoming().await;
        fixture.provider_not_used();
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 0);
        disconnect(&client).await;
    }
    #[tokio::test]
    async fn two_confirmed_ssh_owners_cannot_reuse_each_others_fake_cookie() {
        let mut a = Fixture::new(Mode::Accept, true).await;
        let mut b = Fixture::new(Mode::Accept, true).await;
        let open_a = a.open();
        let open_b = b.open();
        let fake_a = decode_fake(&a.request().await);
        let fake_b = decode_fake(&b.request().await);
        assert!(fake_a.as_ref() != fake_b.as_ref());
        let (client_a, ra) = timeout(TEST_LIMIT, open_a).await.unwrap().unwrap();
        let (_ta, _ma, oa) = ra.ok().unwrap();
        let oa = oa.unwrap();
        let (client_b, rb) = timeout(TEST_LIMIT, open_b).await.unwrap().unwrap();
        let (_tb, _mb, ob) = rb.ok().unwrap();
        let ob = ob.unwrap();
        let mut wrong_a = a.open_incoming().await;
        wrong_a.data_bytes(setup(&fake_b)).await.unwrap();
        explicit_close(&mut wrong_a).await;
        a.provider_not_used();
        let mut wrong_b = b.open_incoming().await;
        wrong_b.data_bytes(setup(&fake_a)).await.unwrap();
        explicit_close(&mut wrong_b).await;
        b.provider_not_used();
        let mut right_b = b.open_incoming().await;
        right_b.data_bytes(setup(&fake_b)).await.unwrap();
        let mut local_b = timeout(TEST_LIMIT, b.local.recv()).await.unwrap().unwrap();
        let mut setup_bytes = [0u8; 48];
        local_b.read_exact(&mut setup_bytes).await.unwrap();
        assert!(setup_bytes.as_slice() == setup(&REAL_COOKIE));
        oa.close().await;
        right_b.data_bytes(b"B".to_vec()).await.unwrap();
        let mut byte = [0u8];
        timeout(TEST_LIMIT, local_b.read_exact(&mut byte))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&byte, b"B");
        ob.close().await;
        explicit_close(&mut right_b).await;
        assert_eq!(a.calls.load(Ordering::SeqCst), 0);
        assert_eq!(b.calls.load(Ordering::SeqCst), 1);
        disconnect(&client_a).await;
        disconnect(&client_b).await;
    }

    #[tokio::test]
    async fn wrong_trusted_fingerprint_stops_before_auth_or_x11_request() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let wrong = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .unwrap()
            .public_key()
            .fingerprint(HashAlg::Sha256);
        assert!(wrong != key.public_key().fingerprint(HashAlg::Sha256));
        let target = Target {
            address: "fixture.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: wrong,
            proxy: None,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let (local, _local_rx) = mpsc::unbounded_channel();
        let reviewed = ReviewedAttempt {
            target,
            inputs: AttemptInputs::new()
                .with_password(SshPassword::new(FIXTURE_PASSWORD.into()).unwrap()),
            prepared: PreparedX11::prepare(LocalDisplay::parse(":9.2").unwrap()).unwrap(),
            provider: Arc::new(SyntheticProvider {
                calls: calls.clone(),
                local,
            }),
        };
        let (target, _inputs, pending) = reviewed.into_parts();
        let auth = Arc::new(AtomicUsize::new(0));
        let shell = Arc::new(AtomicUsize::new(0));
        let (request, mut requests) = mpsc::unbounded_channel();
        let peer = Peer {
            mode: Mode::Accept,
            requests: request,
            auth: auth.clone(),
            shell: shell.clone(),
            channels: Vec::new(),
        };
        let mut config = server::Config::default();
        config.keys = vec![key];
        config.methods = MethodSet::from(&[MethodKind::Password][..]);
        config.auth_rejection_time = Duration::ZERO;
        let config = Arc::new(config);
        let (client_stream, server_stream) = duplex(1024 * 1024);
        let server = tokio::spawn(async move {
            if let Ok(session) = server::run_stream(config, server_stream, peer).await {
                let _ = session.await;
            }
        });
        let rejected = Arc::new(Mutex::new(None));
        let pin = HostPin {
            expected: target.host_key,
            rejected: rejected.clone(),
            remote_forward: None,
            x11: Some(pending.dispatch()),
        };
        let result = timeout(
            TEST_LIMIT,
            client::connect_stream(Arc::new(client::Config::default()), client_stream, pin),
        )
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(rejected.lock().unwrap().is_some());
        assert_eq!(auth.load(Ordering::SeqCst), 0);
        assert_eq!(shell.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(requests.try_recv().is_err());
        drop(pending);
        server.abort();
    }
}
