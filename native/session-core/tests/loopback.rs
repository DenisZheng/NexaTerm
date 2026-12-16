//! 只监听回环地址。运行时生成密钥；服务端没有执行系统命令的能力。
use std::sync::Arc;
use std::time::Duration;

use russh::{
    Channel, ChannelId, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, Msg, Session},
};
use session_core::{Connection, Input, Status, Target};
use terminal_runtime::Viewport;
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
        _: Channel<Msg>,
        _: &mut Session,
    ) -> Result<bool, Self::Error> {
        Ok(true)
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
        session.data(id, b"fixture $ \x1b[6".as_slice())?;
        session.data(id, b"n\x1b[?1h".as_slice())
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
        let _ = self.seen.send(Seen::Bytes(data.to_vec()));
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
}

impl Fixture {
    async fn new(reject_pty: bool) -> Self {
        let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let user_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let identity = tmp.path().join("test-key");
        user_key
            .write_openssh_file(&identity, LineEnding::LF)
            .unwrap();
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
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Ok(session) = server::run_stream(
                cfg,
                stream,
                Peer {
                    user_key,
                    seen: seen.clone(),
                    reject_pty,
                },
            )
            .await
            {
                let _ = session.await;
            }
            let _ = seen.send(Seen::Closed);
        });
        Self {
            _tmp: tmp,
            target,
            events,
            task,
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

    drop(a);
    left.done().await;
    b.input(Input::Bytes(b"still-right".to_vec())).unwrap();
    assert_eq!(right.event().await, Seen::Bytes(b"still-right".to_vec()));
    drop(b);
    right.done().await;
}
