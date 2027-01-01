//! Loopback-only real SSH direct-tcpip and TCP fixtures. No shell is available.
#[path = "fixtures/auth_proxy.rs"]
mod auth_proxy;
use auth_proxy::{AuthProxyReply, authenticated_proxy_fixture, synthetic_proxy_credential};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use russh::{
    Channel,
    keys::{Algorithm, HashAlg, PrivateKey},
    server::{self, Auth, Msg, Session},
};
use session_core::{
    Fingerprint, SshPassword,
    local_forward::{
        DynamicForwardSpec, ForwardSecret, LocalForward, LocalForwardSpec, LocalForwardState,
        MAX_RELAYS,
    },
    profiles::{Profile, ProfileAuth, ProfileStore, SavedProfile},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(8);
const PASSWORD: &str = "synthetic forwarding password";

#[derive(Default)]
struct Counts {
    auth: AtomicUsize,
    session: AtomicUsize,
    direct: AtomicUsize,
    relay: AtomicUsize,
    targets: Mutex<Vec<(String, u32)>>,
}

struct Handler {
    expected: SocketAddr,
    counts: Arc<Counts>,
    deny_direct: bool,
    direct_delay: Duration,
    aliases: bool,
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
        channel: Channel<Msg>,
        host: &str,
        port: u32,
        _originator: &str,
        _originator_port: u32,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.counts.direct.fetch_add(1, Ordering::SeqCst);
        self.counts
            .targets
            .lock()
            .unwrap()
            .push((host.to_owned(), port));
        if !self.direct_delay.is_zero() {
            sleep(self.direct_delay).await;
        }
        if self.deny_direct
            || (host != self.expected.ip().to_string()
                && !(self.aliases && matches!(host, "::1" | "fixture.invalid")))
            || port != u32::from(self.expected.port())
        {
            return Ok(());
        }
        let counts = self.counts.clone();
        let expected = self.expected;
        reply.accept().await;
        tokio::spawn(async move {
            // Explicit fixture endpoint only. No arbitrary external target.
            if let Ok(mut socket) = TcpStream::connect(expected).await {
                counts.relay.fetch_add(1, Ordering::SeqCst);
                let mut stream = channel.into_stream();
                let _ = copy_bidirectional(&mut socket, &mut stream).await;
            }
        });
        Ok(())
    }
}

struct Fixture {
    ssh: SocketAddr,
    remote: SocketAddr,
    pin: Fingerprint,
    counts: Arc<Counts>,
    server: JoinHandle<()>,
    echo: JoinHandle<()>,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(deny_direct: bool) -> Self {
        Self::with_delay(deny_direct, Duration::ZERO).await
    }

    async fn with_delay(deny_direct: bool, direct_delay: Duration) -> Self {
        Self::with_aliases(deny_direct, direct_delay, false).await
    }

    async fn with_aliases(deny_direct: bool, direct_delay: Duration, aliases: bool) -> Self {
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let remote = echo_listener.local_addr().unwrap();
        let echo = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((mut socket, _)) = echo_listener.accept() => {
                        clients.spawn(async move {
                            if socket.write_all(b"fixture\0banner").await.is_err() {
                                return;
                            }
                            let mut buf = [0_u8; 4096];
                            loop {
                                let read = match socket.read(&mut buf).await {
                                    Ok(0) => break,
                                    Ok(len) => len,
                                    Err(_) => return,
                                };
                                if socket.write_all(&buf[..read]).await.is_err() {
                                    return;
                                }
                            }
                            let _ = socket.write_all(b"\0EOF").await;
                            let _ = socket.shutdown().await;
                        });
                    }
                    Some(_) = clients.join_next(), if !clients.is_empty() => {}
                }
            }
        });
        let ssh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ssh = ssh_listener.local_addr().unwrap();
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let pin = host_key.public_key().fingerprint(HashAlg::Sha256);
        let mut cfg = server::Config::default();
        cfg.keys = vec![host_key];
        let cfg = Arc::new(cfg);
        let counts = Arc::new(Counts::default());
        let server_counts = counts.clone();
        let server = tokio::spawn(async move {
            let mut sessions = JoinSet::new();
            loop {
                tokio::select! {
                    Ok((stream, _)) = ssh_listener.accept() => {
                        let handler = Handler {
                            expected: remote,
                            counts: server_counts.clone(),
                            deny_direct,
                            direct_delay,
                            aliases,
                        };
                        let config = cfg.clone();
                        sessions.spawn(async move {
                            if let Ok(session) = server::run_stream(config, stream, handler).await {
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
            remote,
            pin,
            counts,
            server,
            echo,
            _tmp: tempfile::tempdir().unwrap(),
        }
    }

    fn profile(&self, pin: Fingerprint) -> (ProfileStore, SavedProfile) {
        let mut store = ProfileStore::at(self._tmp.path().join("profiles.json")).unwrap();
        let label = "TunnelFixture".to_string();
        store
            .insert(Profile {
                label: label.clone(),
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
        let saved = store.get_record(&label).unwrap().clone();
        (store, saved)
    }

    async fn spec(&self) -> LocalForwardSpec {
        // UI semantics require a nonzero fixed port. Reserve a real local
        // ephemeral port, release it immediately, and start the owned tunnel.
        let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen = reservation.local_addr().unwrap();
        drop(reservation);
        LocalForwardSpec {
            listen,
            remote_host: self.remote.ip().to_string(),
            remote_port: self.remote.port(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        self.echo.abort();
    }
}

fn password() -> ForwardSecret {
    ForwardSecret::Password(SshPassword::new(PASSWORD.into()).unwrap())
}

async fn wait_state(
    task: &LocalForward,
    matching: impl Fn(&LocalForwardState) -> bool,
) -> LocalForwardState {
    let mut state = task.subscribe();
    timeout(WAIT, async {
        loop {
            let seen = state.borrow_and_update().clone();
            if matching(&seen) {
                return seen;
            }
            assert!(!seen.terminal(), "unexpected terminal state: {seen:?}");
            state.changed().await.unwrap();
        }
    })
    .await
    .expect("forwarding state timeout")
}

async fn wait_closed(stream: &mut TcpStream) {
    timeout(WAIT, async {
        let mut buf = [0_u8; 64];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("accepted socket did not close");
}

#[tokio::test]
async fn pinned_standalone_forward_copies_binary_and_half_close_then_stops() {
    let fixture = Fixture::new(false).await;
    let (store, row) = fixture.profile(fixture.pin);
    let spec = fixture.spec().await;
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    assert_eq!(task.profile(), &row.id);
    assert_eq!(
        wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await,
        LocalForwardState::Running {
            bound: spec.listen,
            active_relays: 0,
            completed_relays: 0,
            failed_relays: 0,
        }
    );
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    let mut banner = [0u8; 14];
    timeout(WAIT, client.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&banner, b"fixture\0banner");
    let payload: Vec<u8> = (0..32768).map(|n| (n % 256) as u8).collect();
    client.write_all(&payload).await.unwrap();
    client.shutdown().await.unwrap();
    let mut received = Vec::new();
    timeout(WAIT, client.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&received[..payload.len()], &payload);
    assert_eq!(&received[payload.len()..], b"\0EOF");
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
    // A second accepted stream does not reconnect SSH or create a PTY.
    let mut second = TcpStream::connect(spec.listen).await.unwrap();
    timeout(WAIT, second.read_exact(&mut banner))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.counts.relay.load(Ordering::SeqCst), 2);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
    wait_closed(&mut second).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
}

#[tokio::test]
async fn pin_mismatch_and_absent_password_never_open_forward_channel() {
    let fixture = Fixture::new(false).await;
    let (mut store, row) = fixture.profile(Fingerprint::Sha256([0; 32]));
    let spec = fixture.spec().await;
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    let final_state = wait_state(&task, LocalForwardState::terminal).await;
    assert!(
        matches!(final_state, LocalForwardState::Failed(ref message) if message.contains("指纹不匹配"))
    );
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    let mut corrected = row.profile.clone();
    corrected.host_key = fixture.pin.to_string();
    store.save(&row, corrected).unwrap();
    // Stale reviewed row must not bind/dial.
    assert!(LocalForward::start(&store, &row, spec.clone(), Some(password())).is_err());
    let current = store.get_by_id(&row.id).unwrap().clone();
    let task = LocalForward::start(&store, &current, spec.clone(), None).unwrap();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::PasswordRequired
    );
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn rejects_nonloopback_invalid_remote_collision_and_remote_denial() {
    let fixture = Fixture::new(true).await;
    let (store, row) = fixture.profile(fixture.pin);
    let spec = fixture.spec().await;
    let mut invalid = spec.clone();
    invalid.listen = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), spec.listen.port());
    assert!(LocalForward::start(&store, &row, invalid, Some(password())).is_err());
    let mut invalid = spec.clone();
    invalid.remote_host = "invalid\r\n".into();
    assert!(LocalForward::start(&store, &row, invalid, Some(password())).is_err());
    let occupied = TcpListener::bind(spec.listen).await.unwrap();
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    assert!(matches!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Failed(_)
    ));
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    drop(occupied);
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    wait_closed(&mut client).await;
    wait_state(&task, |s| {
        matches!(
            s,
            LocalForwardState::Running {
                failed_relays: 1,
                active_relays: 0,
                ..
            }
        )
    })
    .await;
    assert_eq!(fixture.counts.relay.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
}

#[tokio::test]
async fn relay_cap_holds_and_drop_cancels_all_clients() {
    let fixture = Fixture::new(false).await;
    let (store, row) = fixture.profile(fixture.pin);
    let spec = fixture.spec().await;
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut clients = Vec::new();
    for _ in 0..MAX_RELAYS {
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        let mut banner = [0_u8; 14];
        timeout(WAIT, client.read_exact(&mut banner))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&banner, b"fixture\0banner");
        clients.push(client);
    }
    let mut extra = TcpStream::connect(spec.listen).await.unwrap();
    let mut byte = [0u8; 1];
    assert!(
        timeout(Duration::from_millis(200), extra.read(&mut byte))
            .await
            .is_err()
    );
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), MAX_RELAYS);
    assert!(matches!(
        task.snapshot(),
        LocalForwardState::Running {
            active_relays: MAX_RELAYS,
            ..
        }
    ));
    let mut state = task.subscribe();
    drop(task);
    timeout(WAIT, async {
        loop {
            let seen = state.borrow_and_update().clone();
            if seen.terminal() {
                assert_eq!(seen, LocalForwardState::Stopped);
                break;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    for client in &mut clients {
        wait_closed(client).await;
    }
    wait_closed(&mut extra).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    sleep(Duration::from_millis(50)).await;
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), MAX_RELAYS);
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn drop_during_ssh_handshake_closes_held_listener_and_tcp_stream() {
    let fixture = Fixture::new(false).await;
    let stall = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut store, row) = fixture.profile(fixture.pin);
    let mut modified = row.profile.clone();
    modified.address = stall.local_addr().unwrap().to_string();
    store.save(&row, modified).unwrap();
    let current = store.get_by_id(&row.id).unwrap().clone();
    let spec = fixture.spec().await;
    let task = LocalForward::start(&store, &current, spec.clone(), Some(password())).unwrap();
    let (mut ssh, _) = timeout(WAIT, stall.accept()).await.unwrap().unwrap();
    assert_eq!(task.snapshot(), LocalForwardState::Starting);
    // An approved loopback listener can have backlog while auth is pending,
    // but no relay is accepted or SSH direct-tcpip request issued.
    let mut local = TcpStream::connect(spec.listen).await.unwrap();
    local.write_all(b"not admitted").await.unwrap();
    let mut state = task.subscribe();
    drop(task);
    timeout(WAIT, async {
        loop {
            let seen = state.borrow_and_update().clone();
            if seen.terminal() {
                assert_eq!(seen, LocalForwardState::Stopped);
                break;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    wait_closed(&mut ssh).await;
    wait_closed(&mut local).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    assert!(
        timeout(Duration::from_millis(200), stall.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn direct_open_timeout_retires_transport_without_retry() {
    // Denial deliberately arrives after the opening deadline. The caller
    // cannot infer whether the remote accepted, so the whole SSH owner retires.
    let fixture = Fixture::with_delay(true, Duration::from_secs(12)).await;
    let (store, row) = fixture.profile(fixture.pin);
    let spec = fixture.spec().await;
    let task = LocalForward::start(&store, &row, spec.clone(), Some(password())).unwrap();
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    let mut state = task.subscribe();
    let final_state = timeout(Duration::from_secs(16), async {
        loop {
            let seen = state.borrow_and_update().clone();
            if seen.terminal() {
                break seen;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(final_state, LocalForwardState::Failed(ref error) if error.contains("通道打开超时"))
    );
    wait_closed(&mut client).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.relay.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
}

async fn socks_ready(client: &mut TcpStream) {
    client.write_all(&[5, 2, 2, 0]).await.unwrap();
    let mut reply = [0; 2];
    timeout(WAIT, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, [5, 0]);
}

async fn socks_reply(client: &mut TcpStream, code: u8) {
    let mut reply = [0; 10];
    timeout(WAIT, client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, [5, code, 0, 1, 0, 0, 0, 0, 0, 0]);
}

async fn socks_rejected_eof(client: &mut TcpStream) {
    let mut tail = [0; 1];
    assert_eq!(
        timeout(WAIT, client.read(&mut tail))
            .await
            .unwrap()
            .unwrap(),
        0,
        "SOCKS refusal must finish with clean EOF, not reset or trailing bytes"
    );
    client.shutdown().await.unwrap();
}

fn start_dynamic(
    fixture: &Fixture,
    store: &ProfileStore,
    row: &SavedProfile,
    spec: &LocalForwardSpec,
) -> LocalForward {
    // Store/profile must belong to this exact fixture (not a second SSH target).
    assert_eq!(row.profile.address, fixture.ssh.to_string());
    LocalForward::start_dynamic(
        store,
        row,
        DynamicForwardSpec {
            listen: spec.listen,
        },
        Some(password()),
    )
    .unwrap()
}

fn socks_ipv4(port: u16) -> Vec<u8> {
    let mut request = vec![5, 1, 0, 1, 127, 0, 0, 1];
    request.extend_from_slice(&port.to_be_bytes());
    request
}

fn socks_ipv6(port: u16) -> Vec<u8> {
    let mut request = vec![5, 1, 0, 4];
    request.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
    request.extend_from_slice(&port.to_be_bytes());
    request
}

fn socks_domain(domain: &[u8], port: u16) -> Vec<u8> {
    let mut request = vec![5, 1, 0, 3, u8::try_from(domain.len()).unwrap()];
    request.extend_from_slice(domain);
    request.extend_from_slice(&port.to_be_bytes());
    request
}

#[tokio::test]
async fn dynamic_connect_exact_ipv4_ipv6_domain_and_full_coalesced_payload() {
    let fixture = Fixture::with_aliases(false, Duration::ZERO, true).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = start_dynamic(&fixture, &store, &row, &spec);
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let port = fixture.remote.port();
    for (index, request) in [
        socks_ipv4(port),
        socks_ipv6(port),
        socks_domain(b"fixture.invalid", port),
    ]
    .into_iter()
    .enumerate()
    {
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        let payload: Vec<u8> = (0..8192).map(|n| (n % 256) as u8).collect();
        if index == 0 {
            // Fragment greeting and request into individual pieces. Then send
            // final port bytes and data in the same TCP write.
            client.write_all(&[5]).await.unwrap();
            sleep(Duration::from_millis(5)).await;
            client.write_all(&[1, 0]).await.unwrap();
            let mut method = [0; 2];
            timeout(WAIT, client.read_exact(&mut method))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(method, [5, 0]);
            let split = request.len() - 2;
            for byte in &request[..split] {
                client.write_all(&[*byte]).await.unwrap();
            }
            let mut tail = request[split..].to_vec();
            tail.extend_from_slice(&payload);
            client.write_all(&tail).await.unwrap();
        } else {
            // Coalesce the entire greeting, CONNECT request, and early
            // application bytes. The exact reader may not eat any payload.
            let mut combined = vec![5, 1, 0];
            combined.extend_from_slice(&request);
            combined.extend_from_slice(&payload);
            client.write_all(&combined).await.unwrap();
            let mut method = [0; 2];
            timeout(WAIT, client.read_exact(&mut method))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(method, [5, 0]);
        }
        socks_reply(&mut client, 0).await;
        let mut banner = [0; 14];
        timeout(WAIT, client.read_exact(&mut banner))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&banner, b"fixture\0banner");
        client.shutdown().await.unwrap();
        let mut returned = Vec::new();
        timeout(WAIT, client.read_to_end(&mut returned))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&returned[..payload.len()], &payload);
        assert_eq!(&returned[payload.len()..], b"\0EOF");
    }
    wait_state(&task, |s| {
        matches!(
            s,
            LocalForwardState::Running {
                active_relays: 0,
                completed_relays: 3,
                failed_relays: 0,
                ..
            }
        )
    })
    .await;
    // fixture.invalid intentionally has no local lookup; exact original name
    // reaches the synthetic SSH server which maps only approved test aliases.
    assert_eq!(
        *fixture.counts.targets.lock().unwrap(),
        [
            ("127.0.0.1".to_owned(), u32::from(port)),
            ("::1".to_owned(), u32::from(port)),
            ("fixture.invalid".to_owned(), u32::from(port)),
        ],
    );
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
}

#[tokio::test]
async fn dynamic_protocol_rejects_invalid_greeting_command_address_and_port_without_channels() {
    let fixture = Fixture::new(false).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(fixture.pin);
    let mut invalid = spec.listen;
    invalid.set_ip(Ipv4Addr::UNSPECIFIED.into());
    assert!(
        LocalForward::start_dynamic(
            &store,
            &row,
            DynamicForwardSpec { listen: invalid },
            Some(password())
        )
        .is_err()
    );
    let task = start_dynamic(&fixture, &store, &row, &spec);
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    // No common authentication, and an empty method list.
    // A pipelined CONNECT following a rejected method must never be forwarded.
    for greeting in [&[5, 1, 2, 5, 1, 0, 1, 127, 0, 0, 1, 0, 22][..], &[5, 0][..]] {
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        client.write_all(greeting).await.unwrap();
        let mut reply = [0; 2];
        timeout(WAIT, client.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply, [5, 0xff]);
        socks_rejected_eof(&mut client).await;
    }
    let mut old = TcpStream::connect(spec.listen).await.unwrap();
    old.write_all(&[4, 1]).await.unwrap();
    let mut bytes = Vec::new();
    timeout(WAIT, old.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert!(bytes.is_empty());
    let cases = [
        (vec![5, 2, 0, 1, 127, 0, 0, 1, 0, 22, 99], 7), // BIND + coalesced bytes
        (vec![5, 3, 0, 1], 7),                          // UDP ASSOCIATE
        (vec![4, 1, 0, 1], 1),                          // wrong request version
        (vec![5, 1, 1, 1], 1),                          // reserved byte
        (vec![5, 1, 0, 0x91], 8),                       // address type
        (vec![5, 1, 0, 3, 0], 1),                       // zero-length domain
        (socks_ipv4(0), 1),
        (socks_domain(b"bad\r\n", 22), 1),
        (socks_domain(b"host:22", 22), 1),
        (socks_domain(&[0xff, 0x00], 22), 1),
        (socks_domain(b"-invalid.example", 22), 1),
        (socks_domain(&[b'a'; 255], 22), 1),
    ];
    for (request, code) in cases {
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        socks_ready(&mut client).await;
        client.write_all(&request).await.unwrap();
        socks_reply(&mut client, code).await;
        socks_rejected_eof(&mut client).await;
    }
    // Incomplete request must close, not invent missing bytes or dial.
    let mut partial = TcpStream::connect(spec.listen).await.unwrap();
    socks_ready(&mut partial).await;
    partial.write_all(&[5, 1, 0, 1, 127]).await.unwrap();
    partial.shutdown().await.unwrap();
    wait_closed(&mut partial).await;
    wait_state(&task, |s| {
        matches!(
            s,
            LocalForwardState::Running {
                failed_relays: 16,
                active_relays: 0,
                ..
            }
        )
    })
    .await;
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
}

#[tokio::test]
async fn dynamic_success_waits_for_channel_confirmation_and_explicit_denial_is_failure() {
    let fixture = Fixture::with_delay(true, Duration::from_millis(350)).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = start_dynamic(&fixture, &store, &row, &spec);
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    socks_ready(&mut client).await;
    let mut request = socks_ipv4(fixture.remote.port());
    request.extend_from_slice(b"early payload that must not be relayed");
    client.write_all(&request).await.unwrap();
    let mut byte = [0; 1];
    assert!(
        timeout(Duration::from_millis(100), client.read(&mut byte))
            .await
            .is_err()
    );
    // russh false channel-open callback returns administratively prohibited.
    socks_reply(&mut client, 2).await;
    socks_rejected_eof(&mut client).await;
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
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.relay.load(Ordering::SeqCst), 0);
    task.stop();
    assert_eq!(
        wait_state(&task, LocalForwardState::terminal).await,
        LocalForwardState::Stopped
    );
}

#[tokio::test]
async fn dynamic_pending_handshakes_share_cap_and_drop_closes_all() {
    let fixture = Fixture::new(false).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = start_dynamic(&fixture, &store, &row, &spec);
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut clients = Vec::new();
    for index in 0..MAX_RELAYS {
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        socks_ready(&mut client).await;
        if index < MAX_RELAYS / 2 {
            client
                .write_all(&socks_ipv4(fixture.remote.port()))
                .await
                .unwrap();
            socks_reply(&mut client, 0).await;
            let mut banner = [0; 14];
            timeout(WAIT, client.read_exact(&mut banner))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&banner, b"fixture\0banner");
        } else {
            // Other half occupy a pending CONNECT, sharing the same cap.
            client.write_all(&[5, 1]).await.unwrap();
        }
        clients.push(client);
    }
    let mut extra = TcpStream::connect(spec.listen).await.unwrap();
    extra.write_all(&[5, 1, 0]).await.unwrap();
    let mut reply = [0; 2];
    assert!(
        timeout(Duration::from_millis(200), extra.read_exact(&mut reply))
            .await
            .is_err()
    );
    assert!(matches!(
        task.snapshot(),
        LocalForwardState::Running {
            active_relays: MAX_RELAYS,
            ..
        }
    ));
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), MAX_RELAYS / 2);
    let mut state = task.subscribe();
    drop(task);
    timeout(WAIT, async {
        loop {
            let seen = state.borrow_and_update().clone();
            if seen.terminal() {
                assert_eq!(seen, LocalForwardState::Stopped);
                break;
            }
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    for client in &mut clients {
        wait_closed(client).await;
    }
    wait_closed(&mut extra).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), MAX_RELAYS / 2);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dynamic_handshake_total_deadline_and_channel_open_timeout_do_not_retry() {
    let fixture = Fixture::with_delay(true, Duration::from_secs(12)).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(fixture.pin);
    let task = start_dynamic(&fixture, &store, &row, &spec);
    wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
    let mut partial = TcpStream::connect(spec.listen).await.unwrap();
    // Give the first part a head start; the deadline is total across both
    // stages. No new five-second timer should begin after the greeting.
    partial.write_all(&[5]).await.unwrap();
    sleep(Duration::from_secs(3)).await;
    partial.write_all(&[1, 0]).await.unwrap();
    let mut method = [0; 2];
    timeout(WAIT, partial.read_exact(&mut method))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(method, [5, 0]);
    timeout(Duration::from_secs(4), wait_closed(&mut partial))
        .await
        .unwrap();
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
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    let mut client = TcpStream::connect(spec.listen).await.unwrap();
    socks_ready(&mut client).await;
    client
        .write_all(&socks_ipv4(fixture.remote.port()))
        .await
        .unwrap();
    let mut reply = [0; 10];
    timeout(Duration::from_secs(13), client.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, [5, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    let outcome = wait_state(&task, LocalForwardState::terminal).await;
    assert!(
        matches!(outcome, LocalForwardState::Failed(ref error) if error.contains("通道打开超时"))
    );
    wait_closed(&mut client).await;
    assert!(TcpStream::connect(spec.listen).await.is_err());
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.counts.relay.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dynamic_wrong_pin_never_accepts_proxy_clients_or_credentials() {
    let fixture = Fixture::new(false).await;
    let spec = fixture.spec().await;
    let (store, row) = fixture.profile(Fingerprint::Sha256([0; 32]));
    let task = start_dynamic(&fixture, &store, &row, &spec);
    let result = wait_state(&task, LocalForwardState::terminal).await;
    assert!(matches!(result, LocalForwardState::Failed(ref error) if error.contains("指纹不匹配")));
    assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.direct.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
    assert!(TcpStream::connect(spec.listen).await.is_err());
}

#[tokio::test]
async fn authenticated_proxy_forwarding_validates_before_bind_and_routes_actual_bytes() {
    use session_core::{
        AttemptInputs,
        proxy::{ProxyAuthMode, ProxyKind, ProxyRoute},
    };
    for dynamic in [false, true] {
        let fixture = Fixture::new(false).await;
        let (mut store, row) = fixture.profile(fixture.pin);
        // A held listener would fail binding if missing credentials were
        // checked after local network admission. No proxy/SSH connection either.
        let held = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut profile = row.profile.clone();
        profile.proxy = Some(Box::new(ProxyRoute {
            kind: ProxyKind::HttpConnect,
            address: proxy_listener.local_addr().unwrap().to_string(),
            auth_mode: ProxyAuthMode::UserPassword,
        }));
        store.save(&row, profile).unwrap();
        let row = store.get_by_id(&row.id).unwrap().clone();
        let mut spec = fixture.spec().await;
        spec.listen = held.local_addr().unwrap();
        let task = if dynamic {
            LocalForward::start_dynamic(
                &store,
                &row,
                DynamicForwardSpec {
                    listen: spec.listen,
                },
                None,
            )
            .unwrap()
        } else {
            LocalForward::start(&store, &row, spec.clone(), None).unwrap()
        };
        assert_eq!(
            wait_state(&task, LocalForwardState::terminal).await,
            LocalForwardState::ProxyCredentialRequired
        );
        assert!(
            timeout(Duration::from_millis(100), proxy_listener.accept())
                .await
                .is_err()
        );
        assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 0);
        drop(task);
        drop(held);
        drop(proxy_listener);

        let (route, worker) = authenticated_proxy_fixture(
            &fixture.ssh.to_string(),
            if dynamic {
                ProxyKind::Socks5
            } else {
                ProxyKind::HttpConnect
            },
            AuthProxyReply::Accept,
        )
        .await;
        let mut profile = row.profile.clone();
        profile.proxy = Some(Box::new(route));
        store.save(&row, profile).unwrap();
        let row = store.get_by_id(&row.id).unwrap().clone();
        let spec = fixture.spec().await;
        let inputs = AttemptInputs::new()
            .with_proxy(synthetic_proxy_credential())
            .with_password(SshPassword::new(PASSWORD.into()).unwrap());
        let task = if dynamic {
            LocalForward::start_dynamic_with_inputs(
                &store,
                &row,
                DynamicForwardSpec {
                    listen: spec.listen,
                },
                inputs,
            )
            .unwrap()
        } else {
            LocalForward::start_with_inputs(&store, &row, spec.clone(), inputs).unwrap()
        };
        wait_state(&task, |s| matches!(s, LocalForwardState::Running { .. })).await;
        let mut client = TcpStream::connect(spec.listen).await.unwrap();
        if dynamic {
            socks_ready(&mut client).await;
            client
                .write_all(&socks_ipv4(fixture.remote.port()))
                .await
                .unwrap();
            socks_reply(&mut client, 0).await;
        }
        let mut banner = [0; 14];
        timeout(WAIT, client.read_exact(&mut banner))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&banner, b"fixture\0banner");
        client.write_all(b"auth-proxy\0data").await.unwrap();
        client.shutdown().await.unwrap();
        let mut output = Vec::new();
        timeout(WAIT, client.read_to_end(&mut output))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&output, b"auth-proxy\0data\0EOF");
        assert_eq!(fixture.counts.auth.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.counts.session.load(Ordering::SeqCst), 0);
        task.stop();
        assert_eq!(
            wait_state(&task, LocalForwardState::terminal).await,
            LocalForwardState::Stopped
        );
        timeout(WAIT, worker).await.unwrap().unwrap();
    }
}
