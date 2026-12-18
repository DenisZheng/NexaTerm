//! 只监听回环地址。运行时生成密钥；服务端没有执行系统命令的能力。
#[path = "fixtures/files.rs"]
mod files;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use russh::{
    Channel, ChannelId, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, Msg, Session},
};
use session_core::{
    Connection, Input, KeyPassphrase, PaneSession, PaneStatus, Paste, PasteError, Status, Target,
};
use terminal_runtime::{CellPoint, MouseInput, MouseKind, Viewport};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle, time::timeout};

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Auth,
    Pty(u32, u32),
    Bytes(Vec<u8>),
    Resize(u32, u32),
    Closed,
}

struct Peer {
    user_key: PublicKey,
    seen: mpsc::UnboundedSender<Seen>,
    reject_pty: bool,
    generation: usize,
    channels: HashMap<ChannelId, Channel<Msg>>,
    shell: Option<ChannelId>,
    remote: Arc<files::Remote>,
}

impl server::Handler for Peer {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        let _ = self.seen.send(Seen::Auth);
        Ok(if user == "fixture" && key == &self.user_key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key == &self.user_key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.channels.insert(channel.id(), channel);
        Ok(true)
    }

    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let channel = self.channels.remove(&id).unwrap();
        if name != "sftp" || self.remote.disabled() {
            return session.channel_failure(id);
        }
        session.channel_success(id)?;
        let sftp = files::Backend::new(self.remote.clone(), self.generation);
        russh_sftp::server::run(channel.into_stream(), sftp).await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        id: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.shell = Some(id);
        self.channels.remove(&id);
        assert_eq!(term, "xterm-256color");
        let _ = self.seen.send(Seen::Pty(cols, rows));
        if self.reject_pty {
            session.channel_failure(id)
        } else {
            session.channel_success(id)
        }
    }

    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(id)?;
        if self.generation == 0 {
            session.data(id, b"fixture $ \x1b[6".as_slice())?;
            session.data(id, b"n\x1b[?1h".as_slice())
        } else {
            session.data(id, b"fresh   $ \x1b[6n".as_slice())
        }
    }

    async fn window_change_request(
        &mut self,
        id: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(Seen::Resize(cols, rows));
        session.data(id, b"\r\nresized".as_slice())
    }

    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.shell != Some(id) {
            return Ok(());
        }
        let _ = self.seen.send(Seen::Bytes(data.to_vec()));
        if data == b"enable-mouse" {
            session.data(id, b"\x1b[?1000;1006h\r\nMOUSE-READY".as_slice())?;
        }
        if data == b"enable-paste" {
            session.data(id, b"\x1b[?2004h\r\nPASTE-READY".as_slice())?;
        }
        if data == b"only-left" || data == b"only-right" {
            session.data(id, b"\r\n".as_slice())?;
            session.data(id, data.to_vec())?;
        }
        if data == b"old-frame" {
            session.data(id, b"\r\nold-frame".as_slice())?;
        }
        if data == b"exit\r" {
            session.data(id, b"\r\nbye".as_slice())?;
            session.exit_status_request(id, 0)?;
            session.eof(id)?;
            session.close(id)?;
        }
        Ok(())
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    target: Target,
    events: mpsc::UnboundedReceiver<Seen>,
    task: JoinHandle<()>,
    remote: Arc<files::Remote>,
}

impl Fixture {
    async fn new(reject_pty: bool) -> Self {
        Self::with_attempts(reject_pty, 1, false).await
    }

    async fn with_attempts(reject_pty: bool, attempts: usize, rotate_host_key: bool) -> Self {
        Self::with_key(reject_pty, attempts, rotate_host_key, None).await
    }

    async fn with_key(
        reject_pty: bool,
        attempts: usize,
        rotate_host_key: bool,
        passphrase: Option<&str>,
    ) -> Self {
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("test-key");
        if let Some(phrase) = passphrase {
            user_key
                .encrypt(&mut rand::rng(), phrase)
                .unwrap()
                .write_openssh_file(&identity, LineEnding::LF)
                .unwrap();
        } else {
            user_key
                .write_openssh_file(&identity, LineEnding::LF)
                .unwrap();
        }
        let user_key = user_key.public_key().clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "fixture".into(),
            identity,
            host_key: host_key.public_key().fingerprint(HashAlg::Sha256),
        };
        let cfg = Arc::new(server::Config {
            keys: vec![host_key],
            ..Default::default()
        });
        let (seen, events) = mpsc::unbounded_channel();
        let remote = Arc::new(files::Remote::default());
        let server_remote = remote.clone();
        let task = tokio::spawn(async move {
            for generation in 0..attempts {
                let (stream, _) = listener.accept().await.unwrap();
                let session_cfg = if generation > 0 && rotate_host_key {
                    Arc::new(server::Config {
                        keys: vec![
                            PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(),
                        ],
                        ..Default::default()
                    })
                } else {
                    cfg.clone()
                };
                if let Ok(session) = server::run_stream(
                    session_cfg,
                    stream,
                    Peer {
                        user_key: user_key.clone(),
                        seen: seen.clone(),
                        reject_pty,
                        generation,
                        channels: HashMap::new(),
                        shell: None,
                        remote: server_remote.clone(),
                    },
                )
                .await
                {
                    let _ = session.await;
                }
                let _ = seen.send(Seen::Closed);
            }
        });
        Self {
            _tmp: tmp,
            target,
            events,
            task,
            remote,
        }
    }

    async fn event(&mut self) -> Seen {
        timeout(Duration::from_secs(5), self.events.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn done(mut self) {
        assert_eq!(self.event().await, Seen::Closed);
        (&mut self.task).await.unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn wait_status(conn: &mut Connection, done: impl Fn(&Status) -> bool) -> Status {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(value) = conn.take_status()
                && done(&value)
            {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn pty_keys_query_resize_exit_and_final_output() {
    let mut fixture = Fixture::new(false).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    let history = timeout(Duration::from_secs(2), conn.request_history().unwrap())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(history.find_literal("fixture $", 10).len(), 1);
    conn.input(Input::Cursor(b'A')).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1bOA".to_vec()));
    conn.resize(Viewport::new(91, 31));
    assert_eq!(fixture.event().await, Seen::Resize(91, 31));
    conn.input(Input::Bytes(b"exit\r".to_vec())).unwrap();
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    // 窗口轮询可能与工作线程给出最终画面和关闭状态交错。
    fixture.done().await;
    let frame = timeout(Duration::from_secs(5), async {
        let mut latest = None;
        loop {
            let (status, frame) = conn.take_update();
            latest = frame.or(latest);
            match status {
                Some(Status::Closed(Some(0))) => break latest.expect("断开前必须取得最终画面"),
                Some(Status::Failed(error)) => panic!("SSH 未正常退出：{error}"),
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(frame.rows.len(), 31);
    assert_eq!(frame.rows[0].iter().map(|r| r.columns).sum::<usize>(), 91);
    for marker in ["fixture", "resized", "bye"] {
        assert!(frame.rows.iter().flatten().any(|r| r.text.contains(marker)));
    }
}

#[tokio::test]
async fn wrong_fingerprint_rejected_before_auth_or_reading_identity() {
    let fixture = Fixture::new(false).await;
    let mut target = fixture.target.clone();
    target.host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .fingerprint(HashAlg::Sha256);
    target.identity = target.identity.with_file_name("does-not-exist");
    let mut conn = Connection::start(target, Viewport::new(80, 24)).unwrap();
    let status = wait_status(&mut conn, |s| *s != Status::Connecting).await;
    assert!(matches!(status, Status::Failed(error) if error.contains("指纹不匹配")));
    fixture.done().await;
}

#[tokio::test]
async fn pty_rejection_is_not_connected() {
    let mut fixture = Fixture::new(true).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    let status = wait_status(&mut conn, |s| *s != Status::Connecting).await;
    assert!(matches!(status, Status::Failed(error) if error.contains("拒绝 PTY")));
    fixture.done().await;
}

#[tokio::test]
async fn dropping_connection_closes_transport() {
    let mut fixture = Fixture::new(false).await;
    let mut conn = Connection::start(fixture.target.clone(), Viewport::new(80, 24)).unwrap();
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert_eq!(
        wait_status(&mut conn, |s| *s != Status::Connecting).await,
        Status::Connected
    );
    drop(conn);
    fixture.done().await;
}

#[tokio::test]
async fn two_connections_keep_input_replies_pty_and_close_independent() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let mut a = Connection::start(left.target.clone(), Viewport::new(40, 13)).unwrap();
    let mut b = Connection::start(right.target.clone(), Viewport::new(61, 13)).unwrap();

    for (fixture, cols) in [(&mut left, 40), (&mut right, 61)] {
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(cols, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    for connection in [&mut a, &mut b] {
        assert_eq!(
            wait_status(connection, |s| *s != Status::Connecting).await,
            Status::Connected
        );
    }
    // 模拟仅拖动分隔条：总列数不变，两个远端收到不同尺寸。
    a.resize(Viewport::new(32, 13));
    b.resize(Viewport::new(69, 13));
    assert_eq!(left.event().await, Seen::Resize(32, 13));
    assert_eq!(right.event().await, Seen::Resize(69, 13));

    b.input(Input::Bytes(b"only-right".to_vec())).unwrap();
    assert_eq!(right.event().await, Seen::Bytes(b"only-right".to_vec()));
    a.input(Input::Bytes(b"only-left".to_vec())).unwrap();
    assert_eq!(left.event().await, Seen::Bytes(b"only-left".to_vec()));

    for (connection, own, other) in [
        (&a, "only-left", "only-right"),
        (&b, "only-right", "only-left"),
    ] {
        let snapshot = timeout(Duration::from_secs(5), async {
            loop {
                let history = connection
                    .request_history()
                    .unwrap()
                    .await
                    .unwrap()
                    .unwrap();
                if !history.find_literal(own, 1).is_empty() {
                    break history;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(snapshot.find_literal(other, 1).is_empty());
    }

    drop(a);
    left.done().await;
    b.input(Input::Bytes(b"still-right".to_vec())).unwrap();
    assert_eq!(right.event().await, Seen::Bytes(b"still-right".to_vec()));
    drop(b);
    right.done().await;
}

async fn wait_pane(pane: &mut PaneSession, size: Viewport, ready: impl Fn(&PaneSession) -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready(pane) {
            pane.poll(Some(size));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("窗格未进入预期状态");
}

fn has_marker(pane: &PaneSession, marker: &str) -> bool {
    pane.frame()
        .rows
        .iter()
        .flatten()
        .any(|run| run.text.contains(marker))
}

#[tokio::test]
async fn manual_reconnect_reuses_only_its_target_and_starts_clean() {
    let (mut left, mut right) =
        tokio::join!(Fixture::with_attempts(false, 2, false), Fixture::new(false));
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    let initial = Viewport::new(43, 15);
    let changed = Viewport::new(52, 15);

    // 尚未有布局时也能取消；布局出现后不能自行连接。
    assert!(!a.poll(None));
    assert!(a.disconnect());
    assert!(!a.poll(Some(initial)));
    assert!(a.reconnect());
    assert!(!a.reconnect());
    assert!(!a.poll(None));

    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, initial, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(43, 15));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }

    assert!(a.input(Input::Cursor(b'A')));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1bOA".to_vec()));
    assert!(a.input(Input::Bytes(b"old-frame".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"old-frame".to_vec()));
    wait_pane(&mut a, initial, |p| has_marker(p, "old-frame")).await;

    assert!(a.disconnect());
    assert_eq!(*a.status(), PaneStatus::Disconnecting);
    assert!(!a.reconnect());
    assert!(!a.input(Input::Bytes(b"after-stop".to_vec())));
    assert!(b.input(Input::Bytes(b"right-keeps-working".to_vec())));
    assert_eq!(
        right.event().await,
        Seen::Bytes(b"right-keeps-working".to_vec())
    );
    wait_pane(&mut a, changed, |p| *p.status() == PaneStatus::Closed(None)).await;
    assert_eq!(left.event().await, Seen::Closed);
    assert!(has_marker(&a, "old-frame"));

    assert!(a.reconnect());
    assert!(!has_marker(&a, "old-frame"));
    wait_pane(&mut a, changed, |p| {
        *p.status() == PaneStatus::Connected && has_marker(p, "fresh")
    })
    .await;
    assert_eq!(left.event().await, Seen::Auth);
    assert_eq!(left.event().await, Seen::Pty(52, 15));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(a.input(Input::Cursor(b'A')));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[A".to_vec()));
    assert_eq!(*b.status(), PaneStatus::Connected);

    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

#[tokio::test]
async fn reconnect_rejects_a_rotated_host_key_without_authenticating() {
    let mut fixture = Fixture::with_attempts(false, 2, true).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(43, 15);
    wait_pane(&mut pane, size, |p| *p.status() == PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(43, 15));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
    assert_eq!(fixture.event().await, Seen::Bytes(b"exit\r".to_vec()));
    wait_pane(&mut pane, size, |p| {
        *p.status() == PaneStatus::Closed(Some(0))
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(has_marker(&pane, "bye"));
    assert!(pane.reconnect());
    wait_pane(&mut pane, size, |p| {
        matches!(p.status(), PaneStatus::Failed(_))
    })
    .await;
    assert!(matches!(pane.status(), PaneStatus::Failed(error) if error.contains("指纹不匹配")));
    fixture.done().await; // 相同地址的新主机密钥不被信任；没有第二次 Seen::Auth。
}

#[tokio::test]
async fn paste_uses_only_its_live_session_mode() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let size = Viewport::new(45, 13);
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, size, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(45, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    assert!(a.input(Input::Bytes(b"enable-paste".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"enable-paste".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "PASTE-READY")).await;
    let text = Paste::new("第一行\r\n第二行".into()).unwrap().unwrap();
    assert!(a.input(Input::Paste(text.clone())));
    assert!(b.input(Input::Paste(text)));
    assert_eq!(
        left.event().await,
        Seen::Bytes("\x1b[200~第一行\n第二行\x1b[201~".as_bytes().to_vec())
    );
    assert!(b.input(Input::Bytes(b"right-marker".to_vec())));
    assert_eq!(right.event().await, Seen::Bytes(b"right-marker".to_vec()));
    // 收到同一队列的哨兵后，之前被拒绝的粘贴不可能延后进入网线。
    b.poll(Some(size));
    assert_eq!(b.take_notice(), Some(PasteError::NeedsBracketedMode));
    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

#[tokio::test]
async fn remote_mouse_is_scoped_to_live_mode_and_pty_size() {
    let (mut left, mut right) = tokio::join!(Fixture::new(false), Fixture::new(false));
    let size = Viewport::new(45, 13);
    let mut a = PaneSession::new(left.target.clone());
    let mut b = PaneSession::new(right.target.clone());
    for (pane, fixture) in [(&mut a, &mut left), (&mut b, &mut right)] {
        wait_pane(pane, size, |p| *p.status() == PaneStatus::Connected).await;
        assert_eq!(fixture.event().await, Seen::Auth);
        assert_eq!(fixture.event().await, Seen::Pty(45, 13));
        assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    }
    assert!(a.input(Input::Bytes(b"enable-mouse".to_vec())));
    assert_eq!(left.event().await, Seen::Bytes(b"enable-mouse".to_vec()));
    wait_pane(&mut a, size, |p| has_marker(p, "MOUSE-READY")).await;
    let mut mouse = MouseInput {
        at: CellPoint { row: 3, col: 4 },
        grid: Viewport::new(55, 13),
        kind: MouseKind::PrimaryDown,
        alt: false,
        control: false,
        local: false,
    };
    assert!(a.input(Input::Mouse(mouse))); // 旧布局不能点击当前远端应用。
    mouse.grid = size;
    assert!(a.input(Input::Mouse(mouse)));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[<0;5;4M".to_vec()));
    assert!(b.input(Input::Mouse(mouse))); // 右格未启用 SGR，不能收到转投。
    assert!(b.input(Input::Bytes(b"right-marker".to_vec())));
    assert_eq!(right.event().await, Seen::Bytes(b"right-marker".to_vec()));
    mouse.kind = MouseKind::PrimaryUp;
    assert!(a.input(Input::Mouse(mouse)));
    assert_eq!(left.event().await, Seen::Bytes(b"\x1b[<0;5;4m".to_vec()));
    drop(a);
    drop(b);
    left.done().await;
    right.done().await;
}

const SYNTHETIC_PASSPHRASE: &str = " \u{6d4b}\u{8bd5} fixture only ";

fn phrase(value: &str) -> KeyPassphrase {
    KeyPassphrase::new(value.to_owned()).unwrap()
}

#[test]
fn passphrase_constructor_limits_utf8_bytes_without_trimming() {
    assert!(KeyPassphrase::new(String::new()).is_none());
    assert!(KeyPassphrase::new(" ".into()).is_some());
    assert!(KeyPassphrase::new("é".repeat(2048)).is_some());
    assert!(KeyPassphrase::new("é".repeat(2049)).is_none());
}

#[tokio::test]
async fn encrypted_identity_requires_a_new_attempt_and_only_correct_phrase_authenticates() {
    let mut fixture = Fixture::with_key(false, 3, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.reconnect());
    assert!(!pane.input(Input::Bytes(b"not sent".to_vec())));
    assert!(pane.list(".").is_err());
    let first = pane.generation();

    assert!(pane.retry_with_passphrase(first, phrase(SYNTHETIC_PASSPHRASE.trim())));
    let second = pane.generation();
    assert_ne!(second, first);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRejected
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_passphrase(first, phrase(SYNTHETIC_PASSPHRASE)));
    assert_eq!(pane.generation(), second);

    assert!(pane.retry_with_passphrase(second, phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Connected).await;
    assert_eq!(fixture.event().await, Seen::Auth);
    assert_eq!(fixture.event().await, Seen::Pty(80, 24));
    assert_eq!(fixture.event().await, Seen::Bytes(b"\x1b[1;11R".to_vec()));
    assert!(pane.disconnect());
    wait_pane(&mut pane, size, |p| p.status() == &PaneStatus::Closed(None)).await;
    fixture.done().await;
}

#[tokio::test]
async fn retried_pin_is_checked_before_reading_identity_or_authenticating() {
    let mut fixture = Fixture::with_key(false, 2, true, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);

    // 第二次如果先读取私钥，会报文件缺失，而不是可信指纹不匹配。
    std::fs::remove_file(&fixture.target.identity).unwrap();
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(message) if message.contains("主机指纹不匹配")),
    )
    .await;
    fixture.done().await;
}

#[tokio::test]
async fn retry_never_uses_an_unencrypted_replacement_identity() {
    let mut fixture = Fixture::with_key(false, 2, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);

    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .write_openssh_file(&fixture.target.identity, LineEnding::LF)
        .unwrap();
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    wait_pane(
        &mut pane,
        size,
        |p| matches!(p.status(), PaneStatus::Failed(message) if message.contains("私钥已变更")),
    )
    .await;
    fixture.done().await;
}

#[tokio::test]
async fn prompt_and_queued_retry_can_be_cancelled_ignoring_stale_submissions() {
    let mut fixture = Fixture::with_key(false, 3, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    let size = Viewport::new(80, 24);
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    let cancelled = pane.generation();
    assert!(pane.disconnect());
    assert!(!pane.retry_with_passphrase(cancelled, phrase(SYNTHETIC_PASSPHRASE)));
    assert!(pane.reconnect());

    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert_eq!(fixture.event().await, Seen::Closed);
    assert!(!pane.retry_with_passphrase(cancelled, phrase(SYNTHETIC_PASSPHRASE)));
    assert!(pane.retry_with_passphrase(pane.generation(), phrase("wrong test phrase")));
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRejected
    })
    .await;
    let wrong = pane.generation();
    assert!(pane.disconnect());
    assert!(!pane.retry_with_passphrase(wrong, phrase(SYNTHETIC_PASSPHRASE)));
    fixture.done().await;

    let fixture = Fixture::with_key(false, 1, false, Some(SYNTHETIC_PASSPHRASE)).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    wait_pane(&mut pane, size, |p| {
        p.status() == &PaneStatus::PassphraseRequired
    })
    .await;
    assert!(pane.retry_with_passphrase(pane.generation(), phrase(SYNTHETIC_PASSPHRASE)));
    assert_eq!(pane.status(), &PaneStatus::WaitingForLayout);
    assert!(!pane.poll(None));
    assert!(pane.disconnect());
    assert!(!pane.poll(Some(size)));
    assert_eq!(pane.status(), &PaneStatus::Closed(None));
    fixture.done().await;
}
