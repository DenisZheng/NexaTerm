//! Isolated process-measured geometry and synthetic loopback protocols.
//! No actual host, account or user shell/profile is used. The optional local
//! fixture executes only a synthetic Rust child and stty on its isolated slave.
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
    let old_revision = pane.frame().display_revision;
    timeout(Duration::from_secs(5), async {
        let mut receipt: Option<GeometryReceipt> = None;
        loop {
            // Keep exercising the old-size barrier until the new worker
            // frame is observed. If publication beats the receipt, never
            // repost the obsolete dimensions after consuming that frame.
            pane.poll((pane.frame().display_revision == old_revision).then_some(size));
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
        key: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key.public_key == &self.user {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key.public_key == &self.user {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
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
        let mut cfg = server::Config::default();
        cfg.keys = vec![host];
        let cfg = Arc::new(cfg);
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

// The existing reviewed-shell fixture runs a Rust test executable with exact
// argv and a synthetic cwd, not the user's default shell or startup files.
#[cfg(unix)]
const LOCAL_GEOMETRY_ARGS: [&str; 4] = [
    "--exact",
    "local_pty_geometry_fixture_child",
    "--ignored",
    "--nocapture",
];
#[cfg(unix)]
#[test]
#[ignore = "synthetic child only; runs on the isolated portable-pty slave"]
fn local_pty_geometry_fixture_child() {
    use std::io::{Read, Write};
    if !std::env::args_os()
        .skip(1)
        .eq(LOCAL_GEOMETRY_ARGS.iter().map(std::ffi::OsStr::new))
    {
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        std::fs::read(cwd.join(".geometry-fixture")).unwrap(),
        b"synthetic local geometry"
    );
    assert!(
        std::process::Command::new("/bin/stty")
            .args(["-icanon", "-echo", "min", "0", "time", "0"])
            .status()
            .unwrap()
            .success()
    );
    let check = |cols, rows| {
        let output = std::process::Command::new("/bin/stty")
            .arg("size")
            .stdin(std::process::Stdio::inherit())
            .output()
            .unwrap();
        assert!(output.status.success());
        let dims = std::str::from_utf8(&output.stdout)
            .unwrap()
            .split_whitespace()
            .map(|v| v.parse::<u16>().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(dims, [rows, cols]);
        let mut bytes = [0; 64];
        assert_eq!(
            std::io::stdin().read(&mut bytes).unwrap(),
            0,
            "unexpected local PTY input"
        );
    };
    let wait = |name| {
        let until = std::time::Instant::now() + Duration::from_secs(15);
        while !cwd.join(name).exists() {
            assert!(
                std::time::Instant::now() < until,
                "local geometry fixture timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    check(12, 4);
    print!("\r\nold\r\nA甲e\u{301}ZWXYZ\r\nlast");
    std::io::stdout().flush().unwrap();
    wait("check-new");
    check(9, 3);
    std::fs::write(cwd.join("new-checked"), b"actual PTY and no input").unwrap();
    wait("check-return");
    check(12, 4);
    std::fs::write(cwd.join("return-checked"), b"actual PTY and no input").unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "explicit Unix PTY-capable host; synthetic Rust child only, no user shell"]
async fn local_pty_measured_geometry_actual_slave_resize_and_no_input() {
    measured();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join(".geometry-fixture"), b"synthetic local geometry").unwrap();
    let review = session_core::local_profiles::ShellReview::custom(
        &std::env::current_exe().unwrap(),
        LOCAL_GEOMETRY_ARGS.iter().map(|s| (*s).into()).collect(),
        root,
    )
    .unwrap();
    let mut pane = PaneSession::new_parked_reviewed_local();
    let nonce = pane.pending_reviewed_local_review().unwrap();
    assert!(pane.admit_reviewed_local(0, nonce, Some(old()), review.confirm()));
    ready(&mut pane, old()).await;
    let before = pane.frame().grid_stamp();
    // Same actual 90 x 73 logical canvas: 7.5 x 18.25 -> 9.5 x 24.25.
    let req = GeometryRequest::new(
        pane.frame().display_revision,
        old(),
        16,
        CellGeometry::new(9.5, 24.25).unwrap(),
        90.0,
        73.0,
    )
    .unwrap();
    let target = Viewport::new(9, 3);
    assert_eq!(req.viewport(), target);
    let generation = pane.generation();
    assert!(matches!(
        pane.request_live_geometry(generation.wrapping_add(1), req),
        Err(Error::Stale)
    ));
    let task = pane.request_live_geometry(generation, req).unwrap();
    let receipt = applied(&mut pane, task, old()).await;
    assert_eq!(receipt.generation, generation);
    assert_eq!(receipt.revision, req.expected_revision() + 1);
    assert_eq!(receipt.viewport, target);
    assert_eq!(receipt.font_size, 16);
    assert_ne!(pane.frame().grid_stamp(), before);
    let clusters = pane
        .frame()
        .rows
        .iter()
        .enumerate()
        .flat_map(|(row, runs)| pane.frame().render_clusters(row, runs).unwrap())
        .collect::<Vec<_>>();
    assert!(clusters.iter().any(|c| c.text == "甲" && c.columns == 2));
    assert!(
        clusters
            .iter()
            .any(|c| c.text == "e\u{301}" && c.columns == 1)
    );
    assert!(matches!(
        pane.request_live_geometry(generation, req),
        Err(Error::Stale)
    ));
    std::fs::write(root.join("check-new"), b"check").unwrap();
    timeout(Duration::from_secs(5), async {
        while !root.join("new-checked").exists() {
            pane.poll(Some(target));
            assert_eq!(*pane.status(), PaneStatus::Connected);
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Ordinary resize back to the pretransaction dimensions must actually
    // reach the OS PTY (not be suppressed by the old watch value).
    timeout(Duration::from_secs(5), async {
        loop {
            pane.poll(Some(old()));
            if pane.frame().grid_dimensions() == (12, 4) {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(pane.frame().display.font_size(), 16);
    assert_eq!(pane.frame().display_revision, receipt.revision);
    std::fs::write(root.join("check-return"), b"check").unwrap();
    timeout(Duration::from_secs(5), async {
        while !pane.status().can_reconnect() {
            pane.poll(Some(old()));
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*pane.status(), PaneStatus::Closed(Some(0)));
    assert_eq!(
        std::fs::read(root.join("return-checked")).unwrap(),
        b"actual PTY and no input"
    );
}
