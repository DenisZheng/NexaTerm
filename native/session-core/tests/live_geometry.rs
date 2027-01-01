//! Isolated process-measured geometry and synthetic loopback protocols.
//! No actual host, account, OS command or terminal profile is used.
use russh::{
    Channel, ChannelId, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, Msg, Session},
};
use session_core::{
    Input, PaneSession, PaneStatus, Target, TargetAuth,
    live_display::{Error, GeometryReceipt, GeometryTask},
};
use std::{
    sync::{Arc, Once},
    time::Duration,
};
use terminal_runtime::{
    CellPoint, GeometryRequest, MouseInput, MouseKind, Viewport,
    display::{CellGeometry, CursorMode, DisplayConfig, Scheme, install_process_display},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::{sleep, timeout},
};

fn measured() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        install_process_display(
            DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
                .unwrap()
                .with_measured_geometry(CellGeometry::new(7.5, 18.25).unwrap()),
        )
        .unwrap();
    });
}
fn old() -> Viewport {
    Viewport::new(12, 4)
}
fn new() -> Viewport {
    Viewport::new(8, 4)
}
fn larger(pane: &PaneSession) -> GeometryRequest {
    GeometryRequest::new(
        pane.frame().display_revision,
        old(),
        16,
        CellGeometry::new(9.5, 24.25).unwrap(),
        76.0,
        97.0,
    )
    .unwrap()
}
fn smaller(pane: &PaneSession) -> GeometryRequest {
    GeometryRequest::new(
        pane.frame().display_revision,
        new(),
        12,
        CellGeometry::new(7.5, 18.25).unwrap(),
        90.0,
        73.0,
    )
    .unwrap()
}
async fn ready(pane: &mut PaneSession, size: Viewport) {
    timeout(Duration::from_secs(5), async {
        loop {
            pane.poll(Some(size));
            if *pane.status() == PaneStatus::Connected
                && pane
                    .frame()
                    .rows
                    .iter()
                    .flatten()
                    .any(|run| run.text.contains("last"))
            {
                break;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("fixture did not connect");
}
async fn applied(
    pane: &mut PaneSession,
    mut task: GeometryTask,
    size: Viewport,
) -> GeometryReceipt {
    timeout(Duration::from_secs(5), async {
        let mut receipt: Option<GeometryReceipt> = None;
        loop {
            // Real UI polls its old painted dimensions until a new frame.
            pane.poll(Some(size));
            if receipt.is_none() {
                receipt = task.poll().map(Result::unwrap);
            }
            if let Some(receipt) = receipt
                && pane.frame().display_revision == receipt.revision
                && pane.frame().display.measured_geometry() == Some(receipt.geometry)
                && pane.frame().grid_dimensions()
                    == (
                        usize::from(receipt.viewport.columns()),
                        usize::from(receipt.viewport.rows()),
                    )
            {
                return receipt;
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("exact geometry transaction not observed")
}

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Pty(u32, u32),
    Resize(u32, u32, u32, u32),
    Bytes(Vec<u8>),
}
struct Peer {
    user: PublicKey,
    seen: mpsc::UnboundedSender<Seen>,
}
impl server::Handler for Peer {
    type Error = russh::Error;
    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key == &self.user {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        self.auth_publickey_offered(user, key).await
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
        _: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        s: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.send(Seen::Pty(cols, rows)).unwrap();
        s.channel_success(id)
    }
    async fn shell_request(&mut self, id: ChannelId, s: &mut Session) -> Result<(), Self::Error> {
        s.channel_success(id)?;
        s.data(
            id,
            "old\r\nA甲e\u{301}ZWXYZ\r\nlast\x1b[?1000;1006h".as_bytes(),
        )
    }
    async fn window_change_request(
        &mut self,
        _: ChannelId,
        cols: u32,
        rows: u32,
        pw: u32,
        ph: u32,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.send(Seen::Resize(cols, rows, pw, ph)).unwrap();
        Ok(())
    }
    async fn data(
        &mut self,
        _: ChannelId,
        data: &[u8],
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.seen.send(Seen::Bytes(data.to_vec())).unwrap();
        Ok(())
    }
}
async fn event(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}
#[tokio::test]
async fn ssh_one_exact_window_change_and_frame_receipt_without_input() {
    measured();
    let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let user = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("fixture-key");
    user.write_openssh_file(&path, LineEnding::LF).unwrap();
    let mut public = user.public_key().clone();
    public.set_comment("");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = Target {
        address: listener.local_addr().unwrap().to_string(),
        user: "fixture".into(),
        auth: TargetAuth::PrivateKey(path),
        host_key: host.public_key().fingerprint(HashAlg::Sha256),
        proxy: None,
    };
    let (seen, mut rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let cfg = Arc::new(server::Config {
            keys: vec![host],
            ..Default::default()
        });
        let session = server::run_stream(cfg, stream, Peer { user: public, seen })
            .await
            .unwrap();
        let _ = session.await;
    });
    let mut pane = PaneSession::new(target);
    ready(&mut pane, old()).await;
    assert_eq!(event(&mut rx).await, Seen::Pty(12, 4));
    let stamp = pane.frame().grid_stamp();
    assert!(pane.frame().remote_mouse);
    assert_eq!(pane.frame().display.font_size(), 12);
    let req = larger(&pane);
    let generation = pane.generation();
    assert!(matches!(
        pane.request_live_geometry(generation.wrapping_add(1), req),
        Err(Error::Stale)
    ));
    let task = pane.request_live_geometry(generation, req).unwrap();
    assert!(matches!(
        pane.request_live_geometry(generation, req),
        Err(Error::Busy)
    ));
    let receipt = applied(&mut pane, task, old()).await;
    assert_eq!(receipt.generation, generation);
    assert_eq!(receipt.viewport, new());
    assert_eq!(receipt.font_size, 16);
    assert_eq!(receipt.revision, req.expected_revision() + 1);
    assert_eq!(event(&mut rx).await, Seen::Resize(8, 4, 0, 0));
    assert_ne!(pane.frame().grid_stamp(), stamp);
    let mut wide = false;
    let mut combining = false;
    for (row, runs) in pane.frame().rows.iter().enumerate() {
        for c in pane.frame().render_clusters(row, runs).unwrap() {
            wide |= c.text == "甲" && c.columns == 2;
            combining |= c.text == "e\u{301}" && c.columns == 1;
        }
    }
    assert!(wide && combining);
    assert!(matches!(
        pane.request_live_geometry(generation, req),
        Err(Error::Stale)
    ));
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    // Current geometry must work before an ordinary new-size watch update.
    let mut mouse = MouseInput {
        at: CellPoint { row: 0, col: 1 },
        grid: new(),
        kind: MouseKind::PrimaryDown,
        alt: false,
        control: false,
        local: false,
    };
    assert!(pane.input(Input::Mouse(mouse)));
    assert_eq!(event(&mut rx).await, Seen::Bytes(b"\x1b[<0;2;1M".to_vec()));
    mouse.kind = MouseKind::PrimaryUp;
    assert!(pane.input(Input::Mouse(mouse)));
    assert_eq!(event(&mut rx).await, Seen::Bytes(b"\x1b[<0;2;1m".to_vec()));
    for _ in 0..10 {
        pane.poll(Some(new()));
        sleep(Duration::from_millis(5)).await;
    }
    assert!(
        timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    // Returning to the pre-geometry dimensions must not be swallowed by
    // a stale ordinary-size watch value.
    pane.poll(Some(old()));
    assert_eq!(event(&mut rx).await, Seen::Resize(12, 4, 0, 0));
    drop(pane);
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn telnet_unnegotiated_grid_then_one_negotiated_naws() {
    measured();
    use session_core::{
        telnet::Config,
        telnet_protocol::{BackspaceMode, EnterMode},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config::new(
        "127.0.0.1",
        listener.local_addr().unwrap().port(),
        EnterMode::Cr,
        BackspaceMode::Del,
    )
    .unwrap();
    let mut pane = PaneSession::new_parked_telnet(config);
    let review = pane.pending_telnet_review().unwrap();
    assert!(pane.admit_telnet(pane.generation(), review, Some(old()), true));
    let (mut socket, _) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    socket.write_all(b"last").await.unwrap();
    ready(&mut pane, old()).await;
    let task = pane
        .request_live_geometry(pane.generation(), larger(&pane))
        .unwrap();
    assert_eq!(applied(&mut pane, task, old()).await.viewport, new());
    let mut byte = [0; 1];
    assert!(
        timeout(Duration::from_millis(100), socket.read_exact(&mut byte))
            .await
            .is_err()
    );
    socket.write_all(&[255, 253, 31]).await.unwrap();
    let mut hello = [0; 12];
    timeout(Duration::from_secs(5), socket.read_exact(&mut hello))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hello, [255, 251, 31, 255, 250, 31, 0, 8, 0, 4, 255, 240]);
    let task = pane
        .request_live_geometry(pane.generation(), smaller(&pane))
        .unwrap();
    assert_eq!(applied(&mut pane, task, new()).await.viewport, old());
    let mut naws = [0; 9];
    timeout(Duration::from_secs(5), socket.read_exact(&mut naws))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(naws, [255, 250, 31, 0, 12, 0, 4, 255, 240]);
    for _ in 0..10 {
        pane.poll(Some(old()));
        sleep(Duration::from_millis(5)).await;
    }
    assert!(
        timeout(Duration::from_millis(100), socket.read_exact(&mut byte))
            .await
            .is_err()
    );
}
