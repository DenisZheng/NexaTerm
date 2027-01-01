//! Scoped, fixture-only worker. No spawn/detach, GUI, or production dial API.
use super::*;
use std::sync::Mutex;
mod reviewed_input;
use reviewed_input::{InputState, Recorded, Recorder, ReviewedEvent};
use tokio::sync::Notify;
use tokio::{
    sync::watch,
    time::{Instant, timeout_at},
};

#[derive(Clone)]
pub(super) struct Ticket {
    owner: Arc<()>,
    generation: u64,
    nonce: u64,
}
impl Ticket {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
            && self.generation == other.generation
            && self.nonce == other.nonce
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Stopped,
    OwnerRetired,
    Deadline,
    Failed,
}
struct Frame {
    ticket: Ticket,
    sequence: u64,
    pixels: Vec<u8>,
}
struct Latest {
    end: Option<End>,
    sequence: u64,
    frame: Option<Frame>,
    input: InputState,
}
pub(super) struct Session {
    ticket: Ticket,
    deadline: Instant,
    state: Mutex<Latest>,
    wake: watch::Sender<bool>,
    input_wake: Notify,
}
impl Session {
    fn new(deadline: Instant, generation: u64, nonce: u64) -> Self {
        Self {
            ticket: Ticket {
                owner: Arc::new(()),
                generation,
                nonce,
            },
            deadline,
            state: Mutex::new(Latest {
                end: None,
                sequence: 0,
                frame: None,
                input: InputState::default(),
            }),
            wake: watch::channel(false).0,
            input_wake: Notify::new(),
        }
    }
    fn end(&self, reason: End) -> End {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let result = *state.end.get_or_insert(reason);
        state.frame = None;
        state.input.clear();
        self.wake.send_replace(true);
        result
    }
    fn retire(&self, ticket: &Ticket, reason: End) -> bool {
        if !self.ticket.same(ticket) {
            return false;
        }
        self.end(reason);
        true
    }
    pub(super) fn publish(&self, ticket: &Ticket, pixels: &[u8]) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if !self.ticket.same(ticket)
            || state.end.is_some()
            || Instant::now() >= self.deadline
            || pixels.len() != BYTES
        {
            return false;
        }
        let Some(sequence) = state.sequence.checked_add(1) else {
            return false;
        };
        state.sequence = sequence;
        state.frame = Some(Frame {
            ticket: ticket.clone(),
            sequence,
            pixels: pixels.to_vec(),
        });
        true
    }
    fn take(&self, ticket: &Ticket) -> Option<Frame> {
        let mut state = self.state.lock().ok()?;
        if !self.ticket.same(ticket) || state.end.is_some() || Instant::now() >= self.deadline {
            return None;
        }
        state.frame.take()
    }
    fn current(&self, ticket: &Ticket, frame: &Frame) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        self.ticket.same(ticket)
            && ticket.same(&frame.ticket)
            && state.end.is_none()
            && Instant::now() < self.deadline
            && state.sequence == frame.sequence
    }
}
// When the scoped worker future exits or is dropped on cancellation/panic, no
// stale mailbox remains. Dropping the client future closes the sole owning TLS
// stream; nothing can reconnect or outlive the enclosing join.
struct WorkerLease<'a>(&'a Session);
impl Drop for WorkerLease<'_> {
    fn drop(&mut self) {
        self.0.end(End::Failed);
    }
}
async fn worker(
    session: &Session,
    tcp: TcpStream,
    root: CertificateDer<'static>,
    audit: Arc<Audit>,
) -> End {
    let _lease = WorkerLease(session);
    let mut wake = session.wake.subscribe();
    if *wake.borrow() {
        return session.end(End::Failed);
    }
    let end = tokio::select! {
        biased;
        _ = wake.changed() => End::Stopped,
        result = timeout_at(session.deadline, client(tcp, HOST, root, PASSWORD, audit, Some((session, &session.ticket)))) => {
            match result { Err(_) => End::Deadline, Ok(_) => End::Failed }
        }
    };
    session.end(end)
}
async fn next_frame(session: &Session) -> Result<Frame> {
    loop {
        if let Some(frame) = session.take(&session.ticket) {
            return Ok(frame);
        }
        ensure!(Instant::now() < session.deadline, "fixture frame deadline");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
async fn persistent_case(reason: End) -> Result<()> {
    persistent_case_with_input(reason, false).await
}
async fn persistent_case_with_input(reason: End, input: bool) -> Result<()> {
    let audit = Arc::new(Audit::default());
    let identity = make_identity()?;
    let root = identity.root.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = listener.local_addr()?;
    let recorder = Recorder::default();
    let mut server = RdpServer::builder()
        .with_addr(endpoint)
        .with_hybrid(
            tls_server(&identity)?,
            leaf_public_key(&identity.certificate)?,
        )
        .with_input_handler(recorder.clone())
        .with_display_handler(Display(audit.clone()))
        .with_max_request_size(RDP_MAX_PDU as u32)
        .with_negotiation_timeout(Duration::from_secs(5))
        .with_credential_validator(Some(Arc::new(Validator(audit.clone()))))
        .build();
    server.set_credssp_backend(CredsspBackend::Rust);
    server.set_credentials(Some(ServerCredentials {
        username: USER.into(),
        password: PASSWORD.into(),
        domain: None,
    }));
    drop(identity);
    let session = Session::new(Instant::now() + Duration::from_secs(6), 1, 1);
    let other = Session::new(session.deadline, 1, 1); // identical numeric identity, independent owner
    let server_audit = audit.clone();
    let server_job = async move {
        let (tcp, _) = listener.accept().await?;
        drop(listener);
        tokio::select! {
            _ = server.run_connection(tcp) => {},
            _ = async {
                while server_audit.disconnect.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {},
        }
        Ok::<_, anyhow::Error>(())
    };
    let client_job = async {
        let tcp = TcpStream::connect(endpoint).await?;
        Ok::<_, anyhow::Error>(worker(&session, tcp, root, audit.clone()).await)
    };
    let control_job = async {
        let first = next_frame(&session).await?;
        ensure!(first.sequence == 1 && session.current(&session.ticket, &first));
        ensure!(!session.current(&other.ticket, &first) && session.take(&other.ticket).is_none());
        ensure!(!session.retire(&other.ticket, End::Stopped));
        ensure!(session.take(&session.ticket).is_none());
        let key = ReviewedEvent::Key {
            code: 0x1e,
            release: false,
        };
        ensure!(
            session.submit(&session.ticket, &first, key).is_none(),
            "view-only must reject"
        );
        if input {
            ensure!(session.enable_input(&session.ticket, &first));
            ensure!(session.submit(&other.ticket, &first, key).is_none());
            ensure!(
                session
                    .submit(
                        &session.ticket,
                        &first,
                        ReviewedEvent::Move { x: WIDTH, y: 0 }
                    )
                    .is_none()
            );
            for (event, expected) in [
                (key, Recorded::Key(0x1e, false)),
                (
                    ReviewedEvent::Key {
                        code: 0x1e,
                        release: true,
                    },
                    Recorded::Key(0x1e, true),
                ),
                (ReviewedEvent::Move { x: 23, y: 31 }, Recorded::Move(23, 31)),
                (
                    ReviewedEvent::Left {
                        x: 23,
                        y: 31,
                        down: true,
                    },
                    Recorded::Left(23, 31, true),
                ),
                (
                    ReviewedEvent::Left {
                        x: 23,
                        y: 31,
                        down: false,
                    },
                    Recorded::Left(23, 31, false),
                ),
            ] {
                let id = session
                    .submit(&session.ticket, &first, event)
                    .ok_or_else(|| anyhow::anyhow!("valid reviewed input rejected"))?;
                ensure!(
                    session.submit(&session.ticket, &first, event).is_none(),
                    "bounded outstanding event"
                );
                session.await_receipt(id).await?;
                recorder.await_event(expected).await?;
            }
        }
        if reason == End::Deadline {
            // Static screen: no artificial refresh/reconnect. The worker stays
            // live, retaining no queued snapshot, until the absolute deadline.
            tokio::time::sleep(Duration::from_millis(150)).await;
            ensure!(session.current(&session.ticket, &first));
            tokio::time::sleep_until(session.deadline).await;
            ensure!(!session.current(&session.ticket, &first));
        } else if reason == End::Failed {
            audit.disconnect.store(1, Ordering::SeqCst);
            while session.current(&session.ticket, &first) {
                ensure!(
                    Instant::now() < session.deadline,
                    "disconnect did not revoke mailbox"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } else {
            audit.advance.store(1, Ordering::SeqCst);
            let next = next_frame(&session).await?;
            ensure!(next.sequence > first.sequence && !session.current(&session.ticket, &first));
            ensure!(session.current(&session.ticket, &next));
            if input {
                ensure!(
                    session.submit(&session.ticket, &first, key).is_none(),
                    "stale frame rejected"
                );
            }
            ensure!(
                next.pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .all(|(i, p)| {
                        let x = i % usize::from(WIDTH);
                        let y = i / usize::from(WIDTH);
                        p[..3]
                            == if (16..48).contains(&x) && (16..32).contains(&y) {
                                [0, 255, 0]
                            } else if x < usize::from(WIDTH) / 2 {
                                [255, 0, 0]
                            } else {
                                [0, 0, 255]
                            }
                    }),
                "incremental pixels and untouched neighbors mismatch"
            );
            ensure!(session.retire(&session.ticket, reason));
            ensure!(!session.current(&session.ticket, &next));
        }
        ensure!(session.take(&session.ticket).is_none());
        ensure!(!session.publish(&session.ticket, &first.pixels));
        Ok::<_, anyhow::Error>(())
    };
    // All three futures are owned by the same task. The outer timeout drops
    // all three on a hang; no JoinHandle or detached worker exists to leak.
    let (server_result, worker_result, control_result) = timeout(DEADLINE, async {
        tokio::join!(server_job, client_job, control_job)
    })
    .await?;
    server_result?;
    control_result?;
    ensure!(worker_result? == reason);
    ensure!(
        audit.accepted.load(Ordering::SeqCst) == 1
            && audit.unexpected_network.load(Ordering::SeqCst) == 0
    );
    ensure!(
        audit.frames.load(Ordering::SeqCst)
            == if matches!(reason, End::Deadline | End::Failed) {
                1
            } else {
                2
            }
    );
    ensure!(session.take(&session.ticket).is_none());
    ensure!(recorder.empty());
    Ok(())
}

#[tokio::test]
#[ignore = "synthetic loopback only, no egress"]
async fn same_stream_incremental_then_explicit_stop() {
    persistent_case(End::Stopped).await.unwrap();
}
#[tokio::test]
#[ignore = "synthetic loopback only, no egress"]
async fn same_stream_incremental_then_owner_retire() {
    persistent_case(End::OwnerRetired).await.unwrap();
}
#[tokio::test]
#[ignore = "synthetic loopback only, no egress"]
async fn static_frame_until_absolute_deadline_no_reconnect() {
    persistent_case(End::Deadline).await.unwrap();
}
#[tokio::test]
#[ignore = "synthetic loopback only, no egress"]
async fn disconnect_revokes_frame_without_reconnect() {
    persistent_case(End::Failed).await.unwrap();
}
#[tokio::test]
#[ignore = "synthetic loopback only, no egress"]
async fn reviewed_input_same_stream_exact_server_events() {
    persistent_case_with_input(End::Stopped, true)
        .await
        .unwrap();
}
