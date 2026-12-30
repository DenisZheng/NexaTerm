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
use std::{sync::Arc, time::Duration};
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
}
impl server::Handler for Peer {
    type Error = russh::Error;
    async fn auth_publickey(&mut self, user: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        Ok(if user == "fixture" && key == &self.key {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        _: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.channel = Some(channel);
        Ok(true)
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
            session.data(id, data.to_vec())?;
        }
        Ok(())
    }
}
struct Fixture {
    target: Target,
    _tmp: tempfile::TempDir,
    seen: mpsc::UnboundedReceiver<Vec<u8>>,
    task: JoinHandle<()>,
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
        let cfg = Arc::new(server::Config {
            keys: vec![host],
            window_size: window,
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        });
        let (seen, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for _ in 0..attempts {
                let (stream, _) = listener.accept().await.unwrap();
                let peer = Peer {
                    key: key.clone(),
                    seen: seen.clone(),
                    gate: gate.clone(),
                    channel: None,
                    echo: gate.is_none(),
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
