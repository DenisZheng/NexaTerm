//! Synthetic loopback SSH/PTy receipt fixture; never executes a shell command.
use russh::{
    Channel, ChannelId, Pty,
    keys::{Algorithm, HashAlg, PrivateKey, PublicKey, ssh_key::LineEnding},
    server::{self, Auth, Session},
};
use session_core::{
    Input, PaneSession, PaneStatus, Target, TargetAuth,
    macro_protocol::WriteOutcome,
    multi_exec::CommandText,
    reviewed_input::{Admission, Receipt, Task},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use terminal_runtime::Viewport;
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};

struct Peer {
    key: PublicKey,
    seen: mpsc::UnboundedSender<Vec<u8>>,
    gate: Option<Arc<Notify>>,
    channel: Option<Channel<server::Msg>>,
    echo: bool,
    resize_count: Arc<AtomicUsize>,
}
impl server::Handler for Peer {
    type Error = russh::Error;
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key.public_key == &self.key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channel = Some(channel);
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
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channel.take();
        session.channel_success(id)
    }
    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(id)
    }
    async fn window_change_request(
        &mut self,
        _: ChannelId,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.resize_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let _ = self.seen.send(data.to_vec());
        if let Some(gate) = self.gate.take() {
            gate.notified().await;
        }
        if self.echo {
            // Fixture-only marker: prove outgoing bytes are not logged as
            // receive output. No shell command or real remote process runs.
            let reply = if data == b"outgoing-fixture-marker" {
                b"actual-server-output".to_vec()
            } else if data == b"display-fixture-style" {
                b"\x1b[31mI\x1b[38;2;248;113;113mT\x1b[32mO\x1b[0m\x1b]4;2;rgb:11/22/33\x07\x1b[4 q"
                    .to_vec()
            } else {
                data.to_vec()
            };
            session.data(id, reply)?;
        }
        Ok(())
    }
}
struct Fixture {
    target: Target,
    _tmp: tempfile::TempDir,
    seen: mpsc::UnboundedReceiver<Vec<u8>>,
    task: JoinHandle<()>,
    resize_count: Arc<AtomicUsize>,
}
impl Fixture {
    async fn start(window: u32, gate: Option<Arc<Notify>>, attempts: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let host = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let identity = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let path = tmp.path().join("fixture-key");
        identity.write_openssh_file(&path, LineEnding::LF).unwrap();
        let mut key = identity.public_key().clone();
        key.set_comment("");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = Target {
            address: listener.local_addr().unwrap().to_string(),
            user: "fixture".into(),
            auth: TargetAuth::PrivateKey(path),
            host_key: host.public_key().fingerprint(HashAlg::Sha256),
            proxy: None,
        };
        let mut cfg = server::Config::default();
        cfg.keys = vec![host];
        cfg.window_size = window;
        cfg.auth_rejection_time = Duration::ZERO;
        let cfg = Arc::new(cfg);
        let (seen, events) = mpsc::unbounded_channel();
        let resize_count = Arc::new(AtomicUsize::new(0));
        let counter = resize_count.clone();
        let task = tokio::spawn(async move {
            for _ in 0..attempts {
                let (stream, _) = listener.accept().await.unwrap();
                let peer = Peer {
                    key: key.clone(),
                    seen: seen.clone(),
                    gate: gate.clone(),
                    channel: None,
                    echo: gate.is_none(),
                    resize_count: counter.clone(),
                };
                if let Ok(session) = server::run_stream(cfg.clone(), stream, peer).await {
                    let _ = session.await;
                }
            }
        });
        Self {
            target,
            _tmp: tmp,
            seen: events,
            task,
            resize_count,
        }
    }
    async fn bytes(&mut self) -> Vec<u8> {
        timeout(Duration::from_secs(5), self.seen.recv())
            .await
            .unwrap()
            .unwrap()
    }
    async fn gather(&mut self, len: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        while bytes.len() < len {
            bytes.extend(self.bytes().await);
        }
        bytes
    }
    async fn done(&mut self) {
        timeout(Duration::from_secs(6), &mut self.task)
            .await
            .unwrap()
            .unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn size() -> Viewport {
    Viewport::new(80, 24)
}
async fn wait_pane(pane: &mut PaneSession, ready: impl Fn(&PaneStatus) -> bool) {
    timeout(Duration::from_secs(8), async {
        loop {
            pane.poll(Some(size()));
            if ready(pane.status()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}
async fn receipt(task: &mut Task) -> Receipt {
    timeout(Duration::from_secs(8), async {
        loop {
            if let Some(r) = task.poll() {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap()
}
fn command(text: &str) -> CommandText {
    CommandText::new(text, true).unwrap()
}

#[tokio::test]
async fn reviewed_input_actual_utf8_cr_and_late_generation_receipt_isolation() {
    let mut f = Fixture::start(2 * 1024 * 1024, None, 2).await;
    let mut pane = PaneSession::new(f.target.clone());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    let generation = pane.generation();
    assert!(matches!(
        pane.reviewed_ssh_input(generation + 1, command("stale")),
        Err(Admission::Stale)
    ));
    let mut task = pane
        .reviewed_ssh_input(generation, command("  echo 雪  "))
        .ok()
        .unwrap();
    assert!(matches!(
        pane.reviewed_ssh_input(generation, command("busy")),
        Err(Admission::Busy)
    ));
    assert_eq!(
        f.gather("  echo 雪  \r".len()).await,
        "  echo 雪  \r".as_bytes()
    );
    assert!(pane.disconnect());
    wait_pane(&mut pane, |s| matches!(s, PaneStatus::Closed(_))).await;
    assert!(pane.reconnect());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    let now = pane.generation();
    assert_ne!(now, generation);
    assert!(matches!(
        pane.reviewed_ssh_input(generation, command("old")),
        Err(Admission::Stale)
    ));
    let mut next = pane
        .reviewed_ssh_input(now, command("echo next"))
        .ok()
        .unwrap();
    assert_ne!(task.lane(), next.lane());
    // Previously confirmed channel receipt stays bound to old generation.
    assert_eq!(
        receipt(&mut task).await,
        Receipt {
            lane: task.lane(),
            id: 1,
            generation,
            outcome: WriteOutcome::ChannelAccepted
        }
    );
    assert!(task.poll().is_none());
    assert_eq!(
        receipt(&mut next).await,
        Receipt {
            lane: next.lane(),
            id: 1,
            generation: now,
            outcome: WriteOutcome::ChannelAccepted
        }
    );
    assert_eq!(f.gather("echo next\r".len()).await, b"echo next\r");
    assert!(pane.disconnect());
    wait_pane(&mut pane, |s| matches!(s, PaneStatus::Closed(_))).await;
    f.done().await;
}

#[tokio::test]
async fn reviewed_input_cancel_before_worker_claim_while_ordinary_write_backpressured() {
    let gate = Arc::new(Notify::new());
    let mut f = Fixture::start(32, Some(gate.clone()), 1).await;
    let mut pane = PaneSession::new(f.target.clone());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    // The peer stalls its data handler while the ordinary multi-chunk write
    // is in progress, so the reviewed lane cannot claim yet.
    let filler = vec![b'f'; 256];
    assert!(pane.input(Input::Bytes(filler.clone())));
    let first = f.bytes().await;
    assert_eq!(first, vec![b'f'; 32]);
    let generation = pane.generation();
    let mut task = pane
        .reviewed_ssh_input(generation, command("must not write"))
        .ok()
        .unwrap();
    assert!(task.cancel());
    gate.notify_one();
    let mut all = first;
    all.extend(f.gather(filler.len() - all.len()).await);
    assert_eq!(all, filler);
    assert_eq!(
        receipt(&mut task).await,
        Receipt {
            lane: task.lane(),
            id: 1,
            generation,
            outcome: WriteOutcome::NotAdmitted
        }
    );
    let mut next = pane
        .reviewed_ssh_input(generation, command("allowed"))
        .ok()
        .unwrap();
    assert_eq!(
        receipt(&mut next).await.outcome,
        WriteOutcome::ChannelAccepted
    );
    assert_eq!(f.gather("allowed\r".len()).await, b"allowed\r");
    assert!(pane.disconnect());
    wait_pane(&mut pane, |s| matches!(s, PaneStatus::Closed(_))).await;
    f.done().await;
}

#[tokio::test]
async fn reviewed_input_after_partial_channel_admission_close_is_potentially_written() {
    let gate = Arc::new(Notify::new());
    let mut f = Fixture::start(16, Some(gate.clone()), 1).await;
    let mut pane = PaneSession::new(f.target.clone());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    let generation = pane.generation();
    let mut task = pane
        .reviewed_ssh_input(generation, command(&"x".repeat(512)))
        .ok()
        .unwrap();
    assert_eq!(f.bytes().await, vec![b'x'; 16]);
    assert!(!task.cancel());
    assert!(pane.disconnect());
    assert_eq!(
        receipt(&mut task).await,
        Receipt {
            lane: task.lane(),
            id: 1,
            generation,
            outcome: WriteOutcome::PotentiallyWritten
        }
    );
    gate.notify_one();
    wait_pane(&mut pane, |s| {
        matches!(s, PaneStatus::Closed(_) | PaneStatus::Failed(_))
    })
    .await;
    f.done().await;
}

#[tokio::test]
async fn reviewed_input_actual_channel_timeout_after_partial_is_not_success() {
    let gate = Arc::new(Notify::new());
    let mut f = Fixture::start(16, Some(gate.clone()), 1).await;
    let mut pane = PaneSession::new(f.target.clone());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    let generation = pane.generation();
    let mut task = pane
        .reviewed_ssh_input(generation, command(&"z".repeat(512)))
        .ok()
        .unwrap();
    assert_eq!(f.bytes().await, vec![b'z'; 16]);
    assert_eq!(
        receipt(&mut task).await.outcome,
        WriteOutcome::PotentiallyWritten
    );
    gate.notify_one();
    wait_pane(&mut pane, |s| matches!(s, PaneStatus::Failed(_))).await;
    assert!(matches!(
        pane.reviewed_ssh_input(generation, command("no retry")),
        Err(Admission::NotConnected)
    ));
    f.done().await;
}

#[tokio::test]
async fn output_log_actual_shell_receive_only_and_exact_generation() {
    use session_core::session_log::{Admission, DEFAULT_LOG_BYTES, PreparedDestination};
    let mut fixture = Fixture::start(2 * 1024 * 1024, None, 2).await;
    let mut pane = PaneSession::new(fixture.target.clone());
    assert!(pane.bind_output_log_pane(101));
    assert!(!pane.bind_output_log_pane(202));
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    async fn wait_render(pane: &mut PaneSession, marker: &str) {
        timeout(Duration::from_secs(5), async {
            loop {
                pane.poll(Some(size()));
                if pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|r| r.text.as_str())
                        .collect::<String>()
                        .contains(marker)
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn wait_log(pane: &PaneSession) -> session_core::session_log::Status {
        timeout(Duration::from_secs(5), async {
            loop {
                let status = pane.output_log_status().unwrap();
                if !status.state.active() {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }
    assert!(pane.input(Input::Bytes(b"before-capture".to_vec())));
    assert_eq!(fixture.gather(14).await, b"before-capture");
    wait_render(&mut pane, "before-capture").await;
    let tmp = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let root = tmp.path().canonicalize().unwrap();
    #[cfg(windows)]
    let root = tmp.path().to_path_buf();
    let first = root.join("first.log");
    let invalid = root.join("wrong.log");
    let owner = pane.output_log_owner().unwrap();
    let mut wrong = owner;
    wrong.pane = 202;
    let review = PreparedDestination::prepare(invalid.clone())
        .unwrap()
        .review(wrong, true, DEFAULT_LOG_BYTES)
        .unwrap();
    assert!(matches!(
        pane.start_output_log(review),
        Err(Admission::Stale)
    ));
    assert!(!invalid.exists());
    let review = PreparedDestination::prepare(first.clone())
        .unwrap()
        .review(owner, true, DEFAULT_LOG_BYTES)
        .unwrap();
    let ticket = pane.start_output_log(review).unwrap();
    let second = root.join("second.log");
    let review = PreparedDestination::prepare(second.clone())
        .unwrap()
        .review(owner, true, DEFAULT_LOG_BYTES)
        .unwrap();
    assert!(matches!(
        pane.start_output_log(review),
        Err(Admission::Busy)
    ));
    assert!(!second.exists());
    assert!(pane.input(Input::Bytes(b"outgoing-fixture-marker".to_vec())));
    assert_eq!(
        fixture.gather(b"outgoing-fixture-marker".len()).await,
        b"outgoing-fixture-marker"
    );
    wait_render(&mut pane, "actual-server-output").await;
    pane.stop_output_log(ticket).unwrap();
    let status = wait_log(&pane).await;
    assert_eq!(status.state, session_core::session_log::State::Stopped);
    assert!(pane.input(Input::Bytes(b"after-capture".to_vec())));
    assert_eq!(fixture.gather(13).await, b"after-capture");
    wait_render(&mut pane, "after-capture").await;
    assert_eq!(std::fs::read(&first).unwrap(), b"actual-server-output");
    pane.clear_output_log(ticket).unwrap();
    let review = PreparedDestination::prepare(second.clone())
        .unwrap()
        .review(owner, true, DEFAULT_LOG_BYTES)
        .unwrap();
    let second_ticket = pane.start_output_log(review).unwrap();
    assert!(pane.input(Input::Bytes(b"closing-fixture".to_vec())));
    assert_eq!(fixture.gather(15).await, b"closing-fixture");
    wait_render(&mut pane, "closing-fixture").await;
    assert!(pane.disconnect());
    wait_pane(&mut pane, |s| matches!(s, PaneStatus::Closed(_))).await;
    assert_eq!(wait_log(&pane).await.ticket, second_ticket);
    assert_eq!(std::fs::read(&second).unwrap(), b"closing-fixture");
    assert!(pane.reconnect());
    wait_pane(&mut pane, |s| s == &PaneStatus::Connected).await;
    let newer = pane.output_log_owner().unwrap();
    assert_ne!(owner.generation, newer.generation);
    let review = PreparedDestination::prepare(invalid.clone())
        .unwrap()
        .review(newer, true, DEFAULT_LOG_BYTES)
        .unwrap();
    assert!(matches!(
        pane.start_output_log(review),
        Err(Admission::Busy)
    ));
    pane.clear_output_log(second_ticket).unwrap();
    let review = PreparedDestination::prepare(invalid.clone())
        .unwrap()
        .review(owner, true, DEFAULT_LOG_BYTES)
        .unwrap();
    assert!(matches!(
        pane.start_output_log(review),
        Err(Admission::Stale)
    ));
    assert!(!invalid.exists());
    assert!(pane.disconnect());
    fixture.done().await;
}

#[tokio::test]
async fn reviewed_fixed_special_keys_actual_bytes_and_distinct_panes() {
    use session_core::reviewed_input::SpecialKey;
    let mut a = Fixture::start(2 * 1024 * 1024, None, 1).await;
    let mut b = Fixture::start(2 * 1024 * 1024, None, 1).await;
    let mut pane_a = PaneSession::new(a.target.clone());
    let mut pane_b = PaneSession::new(b.target.clone());
    wait_pane(&mut pane_a, |s| s == &PaneStatus::Connected).await;
    wait_pane(&mut pane_b, |s| s == &PaneStatus::Connected).await;
    let generation = pane_a.generation();
    assert!(matches!(
        pane_a.reviewed_ssh_special_key(generation + 1, SpecialKey::Interrupt),
        Err(Admission::Stale)
    ));
    for (key, byte) in [
        (SpecialKey::Interrupt, 3),
        (SpecialKey::Suspend, 26),
        (SpecialKey::Eof, 4),
    ] {
        let mut task = pane_a.reviewed_ssh_special_key(generation, key).unwrap();
        assert!(matches!(
            pane_a.reviewed_ssh_special_key(generation, key),
            Err(Admission::Busy)
        ));
        assert_eq!(a.bytes().await, vec![byte]);
        assert_eq!(
            receipt(&mut task).await.outcome,
            WriteOutcome::ChannelAccepted
        );
        assert!(task.poll().is_none());
    }
    // No trailing CR, duplicate, stale-generation or sibling channel byte.
    assert!(
        timeout(Duration::from_millis(150), a.seen.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(150), b.seen.recv())
            .await
            .is_err()
    );
    let mut task = pane_b
        .reviewed_ssh_special_key(pane_b.generation(), SpecialKey::Eof)
        .unwrap();
    assert_eq!(b.bytes().await, vec![4]);
    assert_eq!(
        receipt(&mut task).await.outcome,
        WriteOutcome::ChannelAccepted
    );
    assert!(
        timeout(Duration::from_millis(100), a.seen.recv())
            .await
            .is_err()
    );
    pane_a.disconnect();
    pane_b.disconnect();
    a.done().await;
    b.done().await;
}

#[tokio::test]
async fn same_grid_live_visual_actual_two_ssh_panes_without_resize_or_new_bytes() {
    use session_core::live_display::Error;
    use terminal_runtime::display::{CursorMode, RenderCursorShape, Scheme, VisualSettings};
    let mut a = Fixture::start(2 * 1024 * 1024, None, 2).await;
    let mut b = Fixture::start(2 * 1024 * 1024, None, 1).await;
    let mut pa = PaneSession::new(a.target.clone());
    let mut pb = PaneSession::new(b.target.clone());
    wait_pane(&mut pa, |s| s == &PaneStatus::Connected).await;
    wait_pane(&mut pb, |s| s == &PaneStatus::Connected).await;
    let generation = pa.generation();
    assert!(pa.live_display_ready(generation));
    assert!(pa.input(Input::Bytes(b"display-fixture-style".to_vec())));
    assert_eq!(a.bytes().await, b"display-fixture-style");
    timeout(Duration::from_secs(5), async {
        loop {
            pa.poll(Some(size()));
            if pa
                .frame()
                .rows
                .iter()
                .flatten()
                .any(|r| r.text.contains('I') && r.foreground == Some([0xf8, 0x71, 0x71]))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let before = pa.snapshot();
    let count_a = a.resize_count.load(Ordering::SeqCst);
    let count_b = b.resize_count.load(Ordering::SeqCst);
    let visual = VisualSettings {
        scheme: Scheme::NexaTerm,
        cursor: CursorMode::Bar,
        cursor_blink: true,
    };
    assert!(matches!(
        pa.request_live_display(generation + 1, 0, visual),
        Err(Error::Stale)
    ));
    let mut task = pa.request_live_display(generation, 0, visual).unwrap();
    let r = timeout(Duration::from_secs(5), async {
        loop {
            pa.poll(Some(size()));
            if let Some(r) = task.poll() {
                break r.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (r.generation, r.revision, r.visual),
        (generation, 1, visual)
    );
    pa.poll(Some(size()));
    assert_eq!(pa.frame().display_revision, 1);
    assert_eq!(pa.frame().grid_dimensions(), before.grid_dimensions());
    assert_eq!(pa.frame().cursor_cell, before.cursor_cell);
    assert_eq!(pa.frame().cursor_shape, RenderCursorShape::Underline);
    assert!(
        !pa.frame().cursor_blinking,
        "explicit steady remote style overrides default blink"
    );
    assert!(
        pa.frame()
            .rows
            .iter()
            .flatten()
            .any(|r| r.text.contains('I') && r.foreground == Some([0xef, 0x44, 0x44]))
    );
    assert!(
        pa.frame()
            .rows
            .iter()
            .flatten()
            .any(|r| r.text.contains('T') && r.foreground == Some([0xf8, 0x71, 0x71]))
    );
    assert!(
        pa.frame()
            .rows
            .iter()
            .flatten()
            .any(|r| r.text.contains('O') && r.foreground == Some([0x11, 0x22, 0x33]))
    );
    assert!(matches!(
        pa.request_live_display(generation, 0, visual),
        Err(Error::Stale)
    ));
    pb.poll(Some(size()));
    assert_eq!(pb.frame().display_revision, 0);
    assert_eq!(pb.frame().display.scheme, Scheme::Native);
    assert!(
        timeout(Duration::from_millis(120), a.seen.recv())
            .await
            .is_err()
    );
    assert!(
        timeout(Duration::from_millis(120), b.seen.recv())
            .await
            .is_err()
    );
    assert_eq!(a.resize_count.load(Ordering::SeqCst), count_a);
    assert_eq!(b.resize_count.load(Ordering::SeqCst), count_b);
    assert!(pa.input(Input::Bytes(b"same-channel".to_vec())));
    assert_eq!(a.bytes().await, b"same-channel");
    pa.disconnect();
    wait_pane(&mut pa, |s| matches!(s, PaneStatus::Closed(_))).await;
    assert!(pa.reconnect());
    wait_pane(&mut pa, |s| s == &PaneStatus::Connected).await;
    assert_ne!(pa.generation(), generation);
    assert_eq!(pa.frame().display_revision, 0);
    assert!(matches!(
        pa.request_live_display(generation, 1, visual),
        Err(Error::Stale)
    ));
    pa.disconnect();
    pb.disconnect();
    a.done().await;
    b.done().await;
}
