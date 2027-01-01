//! Real SSH global requests and server-initiated forwarded-tcpip. All sockets
//! belong to numeric loopback fixtures, no real remote or shell.
#[path = "fixtures/auth_proxy.rs"]
mod auth_proxy;
use auth_proxy::{AuthProxyReply, authenticated_proxy_fixture, synthetic_proxy_credential};
use std::{
    collections::HashSet,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use russh::{
    Channel, ChannelId, ChannelMsg,
    keys::{Algorithm, HashAlg, PrivateKey},
    server::{self, Auth, Msg, Session},
};
use session_core::{
    Fingerprint, SshPassword,
    local_forward::{
        ForwardSecret, LocalForward, LocalForwardState, MAX_RELAYS, RemoteForwardSpec,
    },
    profiles::{Profile, ProfileAuth, ProfileStore, SavedProfile},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(8);
const PASSWORD: &str = "synthetic reverse fixture";

// A released ephemeral listen address is intentionally not bound until the
// real SSH global-request handler runs (the collision/denial tests depend on
// this). Keep test-owned address reservations for this process and make every
// other ephemeral fixture listener skip them. Otherwise parallel fixtures,
// including a fixture's own echo/SSH listener, can reuse a reserved port and
// make a denied request appear reachable. This is a test-only coordination
// registry, not a production port reservation or a network probe.
fn reserved_listen_addresses() -> &'static Mutex<HashSet<SocketAddr>> {
    static RESERVED: OnceLock<Mutex<HashSet<SocketAddr>>> = OnceLock::new();
    RESERVED.get_or_init(|| Mutex::new(HashSet::new()))
}

async fn fixture_listener(ip: std::net::IpAddr) -> io::Result<TcpListener> {
    for _ in 0..64 {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await?;
        let addr = listener.local_addr()?;
        if !reserved_listen_addresses().lock().unwrap().contains(&addr) {
            return Ok(listener);
        }
    }
    Err(io::Error::other(
        "unable to allocate distinct fixture listener",
    ))
}

async fn fixture_listen_address(ip: std::net::IpAddr) -> io::Result<SocketAddr> {
    for _ in 0..64 {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await?;
        let addr = listener.local_addr()?;
        if reserved_listen_addresses().lock().unwrap().insert(addr) {
            // The reservation remains recorded after this actual socket drops.
            return Ok(addr);
        }
    }
    Err(io::Error::other(
        "unable to allocate distinct fixture listen address",
    ))
}

#[derive(Default)]
struct Counts {
    auth: AtomicUsize,
    session: AtomicUsize,
    direct: AtomicUsize,
    forwarded: AtomicUsize,
    destination: AtomicUsize,
    pre_ack_confirmed: AtomicUsize,
    pre_ack_removed: AtomicUsize,
    registrations: Mutex<Vec<(String, u32)>>,
    cancellations: Mutex<Vec<(String, u32)>>,
}

#[derive(Clone, Copy, Default)]
struct Behavior {
    deny_bind: bool,
    deny_cancel: bool,
    pre_ack: bool,
    register_delay: Duration,
    cancel_delay: Duration,
}

struct Registration {
    address: String,
    port: u32,
    task: JoinHandle<()>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Handler {
    expected: SocketAddr,
    counts: Arc<Counts>,
    behavior: Behavior,
    current: Option<Registration>,
    pre_ack_id: Option<ChannelId>,
}

impl server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.counts.auth.fetch_add(1, Ordering::SeqCst);
        Ok(if user == "fixture" && password == PASSWORD {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        _reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.counts.session.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        _: Channel<Msg>,
        _: &str,
        _: u32,
        _: &str,
        _: u32,
        _reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.counts.direct.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn channel_open_confirmation(
        &mut self,
        channel: ChannelId,
        _: u32,
        _: u32,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.pre_ack_id == Some(channel) {
            self.counts.pre_ack_confirmed.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.counts
            .registrations
            .lock()
            .unwrap()
            .push((address.to_owned(), *port));
        if self.behavior.deny_bind
            || address != self.expected.ip().to_string()
            || *port != u32::from(self.expected.port())
            || self.current.is_some()
        {
            return Ok(false);
        }
        if self.behavior.pre_ack {
            // Send an exact channel before returning the global request ACK.
            // No local destination may be opened for this pre-registration channel.
            let early = session.channel_open_forwarded_tcpip(address, *port, "127.0.0.1", 12345)?;
            assert!(session.max_packet_size(&early) > 0);
            self.pre_ack_id = Some(early);
        }
        if !self.behavior.register_delay.is_zero() {
            sleep(self.behavior.register_delay).await;
        }
        let listener = match TcpListener::bind(self.expected).await {
            Ok(listener) => listener,
            Err(_) => return Ok(false),
        };
        let counts = self.counts.clone();
        let handle = session.handle();
        let wire_address = address.to_owned();
        let wire_port = *port;
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((mut socket, peer)) = listener.accept() => {
                        let handle = handle.clone();
                        let address = wire_address.clone();
                        let counts = counts.clone();
                        clients.spawn(async move {
                            counts.forwarded.fetch_add(1, Ordering::SeqCst);
                            if let Ok(channel) = handle.channel_open_forwarded_tcpip(
                                address, wire_port, peer.ip().to_string(), u32::from(peer.port())
                            ).await {
                                let mut wire = channel.into_stream();
                                let _ = copy_bidirectional(&mut socket, &mut wire).await;
                            }
                        });
                    }
                    Some(_) = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        self.current = Some(Registration {
            address: address.to_owned(),
            port: *port,
            task,
        });
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if let Some(id) = self.pre_ack_id.take() {
            // A channel opened by the synchronous Session API has no
            // waiter for OPEN_FAILURE; verify the pending record vanished
            // and that no OPEN_CONFIRMATION callback ever ran.
            assert_eq!(session.max_packet_size(&id), 0);
            assert_eq!(self.counts.pre_ack_confirmed.load(Ordering::SeqCst), 0);
            self.counts.pre_ack_removed.fetch_add(1, Ordering::SeqCst);
        }
        self.counts
            .cancellations
            .lock()
            .unwrap()
            .push((address.to_owned(), port));
        if !self.behavior.cancel_delay.is_zero() {
            sleep(self.behavior.cancel_delay).await;
        }
        if self.behavior.deny_cancel
            || self
                .current
                .as_ref()
                .is_none_or(|r| address != r.address || port != r.port)
        {
            return Ok(false);
        }
        // Fixture proves real remote port closure before ACK.
        let mut registration = self.current.take().unwrap();
        registration.task.abort();
        let _ = (&mut registration.task).await;
        Ok(true)
    }
}

struct Fixture {
    ssh: SocketAddr,
    listen: SocketAddr,
    destination: SocketAddr,
    pin: Fingerprint,
    counts: Arc<Counts>,
    handle: mpsc::UnboundedReceiver<server::Handle>,
    ssh_task: JoinHandle<()>,
    echo_task: JoinHandle<()>,
    tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(behavior: Behavior) -> Self {
        Self::with_addr(behavior, "127.0.0.1").await
    }

    async fn with_addr(behavior: Behavior, loopback: &str) -> Self {
        let ip: std::net::IpAddr = loopback.parse().unwrap();
        let listen = fixture_listen_address(ip).await.unwrap();
        let counts = Arc::new(Counts::default());
        let server_counts = counts.clone();
        let dest_counts = counts.clone();
        let echo_listener = fixture_listener(ip).await.unwrap();
        let destination = echo_listener.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((mut socket, _)) = echo_listener.accept() => {
                        dest_counts.destination.fetch_add(1, Ordering::SeqCst);
                        clients.spawn(async move {
                            if socket.write_all(b"reverse\0banner").await.is_err() { return; }
                            let mut buf = [0_u8; 4096];
                            loop {
                                let len = match socket.read(&mut buf).await {
                                    Ok(0) => break,
                                    Ok(n) => n,
                                    Err(_) => return,
                                };
                                if socket.write_all(&buf[..len]).await.is_err() { return; }
                            }
                            let _ = socket.write_all(b"\0EOF").await;
                            let _ = socket.shutdown().await;
                        });
                    }
                    Some(_) = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        let ssh_listener = fixture_listener(Ipv4Addr::LOCALHOST.into()).await.unwrap();
        let ssh = ssh_listener.local_addr().unwrap();
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let pin = key.public_key().fingerprint(HashAlg::Sha256);
        let mut config = server::Config::default();
        config.keys = vec![key];
        let config = Arc::new(config);
        let (handles, handle) = mpsc::unbounded_channel();
        let ssh_task = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((stream, _)) = ssh_listener.accept() => {
                        let config = config.clone();
                        let handles = handles.clone();
                        let handler = Handler {
                            expected: listen, counts: server_counts.clone(), behavior, current: None, pre_ack_id: None,
                        };
                        sessions.spawn(async move {
                            if let Ok(session) = server::run_stream(config, stream, handler).await {
                                let _ = handles.send(session.handle());
                                let _ = session.await;
                            }
                        });
                    }
                    Some(_) = sessions.join_next(), if !sessions.is_empty() => {}
                }
            }
        });
        Self {
            ssh,
            listen,
            destination,
            pin,
            counts,
            handle,
            ssh_task,
            echo_task,
            tmp: tempfile::tempdir().unwrap(),
        }
    }

    fn profile(&self, pin: Fingerprint) -> (ProfileStore, SavedProfile) {
        let mut store = ProfileStore::at(self.tmp.path().join("profiles.json")).unwrap();
        store
            .insert(Profile {
                label: "reverse fixture".into(),
                address: self.ssh.to_string(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: pin.to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let row = store.get_record("reverse fixture").unwrap().clone();
        (store, row)
    }

    fn spec(&self) -> RemoteForwardSpec {
        RemoteForwardSpec {
            listen: self.listen,
            destination: self.destination,
        }
    }

    async fn server_handle(&mut self) -> server::Handle {
        timeout(WAIT, self.handle.recv()).await.unwrap().unwrap()
    }

    fn exact_request(&self) -> (String, u32) {
        (self.listen.ip().to_string(), u32::from(self.listen.port()))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.ssh_task.abort();
        self.echo_task.abort();
    }
}

fn password() -> ForwardSecret {
    ForwardSecret::Password(SshPassword::new(PASSWORD.into()).unwrap())
}

async fn wait_state(
    task: &LocalForward,
    predicate: impl Fn(&LocalForwardState) -> bool,
) -> LocalForwardState {
    let mut rx = task.subscribe();
    timeout(WAIT, async {
        loop {
            let state = rx.borrow_and_update().clone();
            if predicate(&state) {
                return state;
            }
            assert!(!state.terminal(), "unexpected terminal: {state:?}");
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap_or_else(|_| panic!("state deadline; last observed {:?}", task.snapshot()))
}

async fn wait_closed(stream: &mut TcpStream) {
    timeout(WAIT, async {
        let mut buf = [0; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .unwrap();
}

async fn closed_channel(mut channel: Channel<Msg>) {
    timeout(WAIT, async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Close) | None => return,
                Some(ChannelMsg::Data { .. }) => panic!("rejected channel received local payload"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
}

async fn wait_port_closed(addr: SocketAddr) {
    timeout(WAIT, async {
        loop {
            match TcpStream::connect(addr).await {
                Err(_) => return,
                Ok(_) => sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn remote_registration_actual_tcp_binary_half_close_and_cancel_ack() {
    let fixture = Fixture::new(Behavior::default()).await;
    let (store, row) = fixture.profile(fixture.pin);
    let spec = fixture.spec();
    let task = LocalForward::start_remote(&store, &row, spec.clone(), Some(password())).unwrap();
    assert_eq!(
        wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await,
        LocalForwardState::Running {
            bound: spec.listen,
            active_relays: 0,
            completed_relays: 0,
            failed_relays: 0
        }
    );
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [fixture.exact_request()]
    );
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    let mut banner = [0u8; 14];
    timeout(WAIT, client.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&banner, b"reverse\0banner");
    let payload: Vec<u8> = (0..32768).map(|n| (n % 256) as u8).collect();
    client.write_all(&payload).await.unwrap();
    client.shutdown().await.unwrap();
    let mut output = Vec::new();
    timeout(WAIT, client.read_to_end(&mut output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&output[..payload.len()], &payload);
    assert_eq!(&output[payload.len()..], b"\0EOF");
    wait_state(&task, |s| {
        matches!(
            s,
            LocalForwardState::Running {
                completed_relays: 1,
                active_relays: 0,
                ..
            }
        )
    })
    .await;
    let mut second = TcpStream::connect(spec.listen).await.unwrap();
    timeout(WAIT, second.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    wait_closed(&mut second).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn remote_pre_ack_and_wrong_endpoint_channels_never_dial_local_target() {
    let mut fixture = Fixture::new(Behavior {
        pre_ack: true,
        ..Default::default()
    })
    .await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    // At cancel ACK the fixture checks the pre-ACK channel was never
    // confirmed and its earlier, demonstrably present pending row is gone.
    assert_eq!(fixture.counts.pre_ack_confirmed.load(Ordering::SeqCst), 0);
    let handle = fixture.server_handle().await;
    let port = u32::from(fixture.listen.port());
    for (address, bad_port) in [
        ("localhost", port),
        ("0.0.0.0", port),
        ("127.0.0.2", port),
        ("127.0.0.1", 0),
        ("127.0.0.1", port + 1),
        ("127.0.0.1", 65536),
    ] {
        let result = timeout(
            WAIT,
            handle.channel_open_forwarded_tcpip(address, bad_port, "192.0.2.1", 4444),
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
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 0);
    // An exact registered channel still works, originator address supplied
    // by server is metadata only and is not used as destination.
    let channel = handle
        .channel_open_forwarded_tcpip("127.0.0.1", port, "192.0.2.1", 4444)
        .await
        .unwrap();
    let mut stream = channel.into_stream();
    let mut banner = [0; 14];
    timeout(WAIT, stream.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&banner, b"reverse\0banner");
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 1);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(fixture.counts.pre_ack_removed.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.pre_ack_confirmed.load(Ordering::SeqCst), 0);
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
}

#[tokio::test]
async fn remote_capacity_closes_overflow_and_drop_cancels_all() {
    let mut fixture = Fixture::new(Behavior::default()).await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut active = Vec::new();
    for _ in 0..MAX_RELAYS {
        let mut socket = TcpStream::connect(fixture.listen).await.unwrap();
        let mut banner = [0; 14];
        timeout(WAIT, socket.read_exact(&mut banner))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&banner, b"reverse\0banner");
        active.push(socket);
    }
    let handle = fixture.server_handle().await;
    let extra = handle
        .channel_open_forwarded_tcpip(
            "127.0.0.1",
            u32::from(fixture.listen.port()),
            "127.0.0.1",
            1234,
        )
        .await;
    assert!(matches!(
        extra,
        Err(russh::Error::ChannelOpenFailure(
            russh::ChannelOpenFailure::AdministrativelyProhibited
        ))
    ));
    assert_eq!(
        fixture.counts.destination.load(Ordering::SeqCst),
        MAX_RELAYS
    );
    assert!(matches!(
        task.snapshot(),
        LocalForwardState::Running {
            active_relays: MAX_RELAYS,
            ..
        }
    ));
    let mut receipt = task.subscribe();
    drop(task);
    timeout(WAIT, async {
        loop {
            let state = receipt.borrow_and_update().clone();
            if state.terminal() {
                assert_eq!(state, LocalForwardState::Stopped);
                break;
            }
            receipt.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    for socket in &mut active {
        wait_closed(socket).await;
    }
    assert!(TcpStream::connect(fixture.listen).await.is_err());
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert_eq!(
        fixture.counts.destination.load(Ordering::SeqCst),
        MAX_RELAYS
    );
}

#[tokio::test]
async fn remote_pin_and_invalid_endpoints_and_stale_profile_never_register() {
    let fixture = Fixture::new(Behavior::default()).await;
    let (mut store, row) = fixture.profile(Fingerprint::Sha256([0; 32]));
    let mut invalid = fixture.spec();
    invalid.listen.set_ip(Ipv4Addr::UNSPECIFIED.into());
    assert!(LocalForward::start_remote(&store, &row, invalid, Some(password())).is_err());
    let mut invalid = fixture.spec();
    invalid
        .destination
        .set_ip(Ipv4Addr::new(192, 0, 2, 1).into());
    assert!(LocalForward::start_remote(&store, &row, invalid, Some(password())).is_err());
    let mut invalid = fixture.spec();
    invalid.destination.set_port(0);
    assert!(LocalForward::start_remote(&store, &row, invalid, Some(password())).is_err());
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    assert!(
        matches!(wait_state(&task,LocalForwardState::terminal).await,LocalForwardState::Failed(ref error) if error.contains("指纹不匹配"))
    );
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert!(fixture.counts.registrations.lock().unwrap().is_empty());
    let mut changed = row.profile.clone();
    changed.host_key = fixture.pin.to_string();
    store.save(&row, changed).unwrap();
    assert!(LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).is_err());
    let current = store.get_by_id(&row.id).unwrap().clone();
    let missing = LocalForward::start_remote(&store, &current, fixture.spec(), None).unwrap();
    assert_eq!(
        wait_state(&missing, LocalForwardState::terminal).await,
        LocalForwardState::PasswordRequired
    );
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert!(fixture.counts.registrations.lock().unwrap().is_empty());
    assert!(TcpStream::connect(fixture.listen).await.is_err());
}

#[tokio::test]
async fn remote_bind_denial_and_cancel_denial_report_no_false_success() {
    let denied = Fixture::new(Behavior {
        deny_bind: true,
        ..Default::default()
    })
    .await;
    let (store, row) = denied.profile(denied.pin);
    let task = LocalForward::start_remote(&store, &row, denied.spec(), Some(password())).unwrap();
    assert!(matches!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Failed(_)
    ));
    assert_eq!(
        *denied.counts.registrations.lock().unwrap(),
        [denied.exact_request()]
    );
    assert!(TcpStream::connect(denied.listen).await.is_err());
    assert_eq!(denied.counts.destination.load(Ordering::SeqCst), 0);
    let denied = Fixture::new(Behavior {
        deny_cancel: true,
        ..Default::default()
    })
    .await;
    let (store, row) = denied.profile(denied.pin);
    let task = LocalForward::start_remote(&store, &row, denied.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut socket = TcpStream::connect(denied.listen).await.unwrap();
    let mut banner = [0; 14];
    timeout(WAIT, socket.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    task.stop();
    assert!(
        matches!(wait_state(&task,LocalForwardState::terminal).await,LocalForwardState::RemoteCancelUnconfirmed(ref error) if error.contains("撤销未确认"))
    );
    assert_eq!(
        *denied.counts.cancellations.lock().unwrap(),
        [denied.exact_request()]
    );
    wait_closed(&mut socket).await;
    wait_port_closed(denied.listen).await;
    assert_eq!(denied.counts.auth.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn remote_stop_during_registration_waits_for_exact_cancel_ack() {
    let fixture = Fixture::new(Behavior {
        register_delay: Duration::from_millis(500),
        ..Default::default()
    })
    .await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    timeout(WAIT, async {
        while fixture.counts.registrations.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(task.snapshot(), LocalForwardState::Starting);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert!(TcpStream::connect(fixture.listen).await.is_err());
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_after_cancel_started_closes_late_channels_without_local_dial() {
    let mut fixture = Fixture::new(Behavior {
        cancel_delay: Duration::from_millis(350),
        ..Default::default()
    })
    .await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let handle = fixture.server_handle().await;
    task.stop();
    // Even if the server queues a late channel while processing cancel, the
    // client endpoint authorization is retired immediately. It may get a
    // protocol open rejection or be disconnected.
    if let Ok(Ok(channel)) = timeout(
        WAIT,
        handle.channel_open_forwarded_tcpip(
            "127.0.0.1",
            u32::from(fixture.listen.port()),
            "127.0.0.1",
            1234,
        ),
    )
    .await
    {
        closed_channel(channel).await;
    }
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_ipv6_numeric_loopback_and_fixed_registration() {
    // Some platforms disable IPv6 loopback in the runtime; do not pretend a
    // real IPv6 test ran if fixture setup is impossible.
    let probe = fixture_listener(std::net::Ipv6Addr::LOCALHOST.into()).await;
    assert!(
        probe.is_ok(),
        "IPv6 loopback unavailable in fixture environment"
    );
    drop(probe);
    let fixture = Fixture::with_addr(Behavior::default(), "::1").await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut socket = TcpStream::connect(fixture.listen).await.unwrap();
    let mut banner = [0; 14];
    timeout(WAIT, socket.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&banner, b"reverse\0banner");
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [("::1".into(), u32::from(fixture.listen.port()))]
    );
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    wait_closed(&mut socket).await;
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn remote_local_target_refused_closes_channel_without_replay() {
    let fixture = Fixture::new(Behavior::default()).await;
    let (store, row) = fixture.profile(fixture.pin);
    // Hold a bound, non-listening TCP socket: a released ephemeral port can
    // be reused by another parallel fixture before the remote relay dials.
    let reservation = tokio::net::TcpSocket::new_v4().unwrap();
    reservation.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut spec = fixture.spec();
    spec.destination = reservation.local_addr().unwrap();
    let task = LocalForward::start_remote(&store, &row, spec, Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut socket = TcpStream::connect(fixture.listen).await.unwrap();
    wait_closed(&mut socket).await;
    wait_state(&task, |s| {
        matches!(
            s,
            LocalForwardState::Running {
                active_relays: 0,
                failed_relays: 1,
                ..
            }
        )
    })
    .await;
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.forwarded.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
}

#[tokio::test]
async fn remote_cancel_timeout_is_failed_not_acknowledged_stop() {
    let fixture = Fixture::new(Behavior {
        cancel_delay: Duration::from_secs(6),
        ..Default::default()
    })
    .await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut socket = TcpStream::connect(fixture.listen).await.unwrap();
    let mut banner = [0; 14];
    timeout(WAIT, socket.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    task.stop();
    let result = wait_state(&task, LocalForwardState::terminal).await;
    assert!(
        matches!(result,LocalForwardState::RemoteCancelUnconfirmed(ref error) if error.contains("撤销未确认"))
    );
    wait_closed(&mut socket).await;
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn remote_actual_port_collision_is_denied_without_local_dial() {
    let fixture = Fixture::new(Behavior::default()).await;
    let occupied = TcpListener::bind(fixture.listen).await.unwrap();
    let (store, row) = fixture.profile(fixture.pin);
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), Some(password())).unwrap();
    assert!(matches!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Failed(_)
    ));
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [fixture.exact_request()]
    );
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.forwarded.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.destination.load(Ordering::SeqCst), 0);
    drop(occupied);
    assert!(TcpStream::connect(fixture.listen).await.is_err());
}

#[tokio::test]
async fn authenticated_proxy_remote_forward_requires_credentials_then_real_registration() {
    use session_core::{
        AttemptInputs,
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
    };
    let fixture = Fixture::new(Behavior::default()).await;
    let (mut store, row) = fixture.profile(fixture.pin);
    let proxy_listener = fixture_listener(Ipv4Addr::LOCALHOST.into()).await.unwrap();
    let mut profile = row.profile.clone();
    profile.proxy = Some(Box::new(ProxyRoute {
        kind: ProxyKind::HttpConnect,
        address: proxy_listener.local_addr().unwrap().to_string(),
        auth_mode: ProxyAuthMode::UserPassword,
    }));
    store.save(&row, profile).unwrap();
    let row = store.get_by_id(&row.id).unwrap().clone();
    let task = LocalForward::start_remote(&store, &row, fixture.spec(), None).unwrap();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::ProxyCredentialRequired
    );
    assert!(
        timeout(Duration::from_millis(100), proxy_listener.accept())
            .await
            .is_err()
    );
    assert!(fixture.counts.registrations.lock().unwrap().is_empty());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    drop(task);
    drop(proxy_listener);
    let (route, worker) = authenticated_proxy_fixture(
        &fixture.ssh.to_string(),
        ProxyKind::HttpConnect,
        AuthProxyReply::Accept,
    )
    .await;
    let mut profile = row.profile.clone();
    profile.proxy = Some(Box::new(route));
    store.save(&row, profile).unwrap();
    let row = store.get_by_id(&row.id).unwrap().clone();
    let task = LocalForward::start_remote_with_inputs(
        &store,
        &row,
        fixture.spec(),
        AttemptInputs::new()
            .with_proxy(synthetic_proxy_credential())
            .with_password(SshPassword::new(PASSWORD.into()).unwrap()),
    )
    .unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    assert_eq!(
        *fixture.counts.registrations.lock().unwrap(),
        [fixture.exact_request()]
    );
    let mut client = TcpStream::connect(fixture.listen).await.unwrap();
    let mut banner = [0; 14];
    timeout(WAIT, client.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&banner, b"reverse\0banner");
    client.write_all(b"auth-proxy\0data").await.unwrap();
    client.shutdown().await.unwrap();
    let mut output = Vec::new();
    timeout(WAIT, client.read_to_end(&mut output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&output, b"auth-proxy\0data\0EOF");
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    assert_eq!(
        *fixture.counts.cancellations.lock().unwrap(),
        [fixture.exact_request()]
    );
    timeout(WAIT, worker).await.unwrap().unwrap();
}
