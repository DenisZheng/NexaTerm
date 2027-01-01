//! Explicit test-only input opt-in, typed bounded events, single outstanding
//! command and receipt. No Unicode/paste, key macros, wheel, relative input,
//! DVC, reconnect, or retry. Write receipt is local, never application ack.
use super::*;
use ironrdp_pdu::input::{
    fast_path::{FastPathInputEvent, KeyboardFlags},
    mouse::{MousePdu, PointerFlags},
};
use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use std::collections::VecDeque;

const INPUT_DEADLINE: Duration = Duration::from_millis(250);
#[derive(Clone, Copy)]
pub(super) enum ReviewedEvent {
    Key { code: u8, release: bool },
    Move { x: u16, y: u16 },
    Left { x: u16, y: u16, down: bool },
}
impl ReviewedEvent {
    fn wire(self) -> Option<FastPathInputEvent> {
        match self {
            Self::Key { code, release } if (1..=0x7f).contains(&code) => {
                Some(FastPathInputEvent::KeyboardEvent(
                    if release {
                        KeyboardFlags::RELEASE
                    } else {
                        KeyboardFlags::empty()
                    },
                    code,
                ))
            }
            Self::Move { x, y } if x < WIDTH && y < HEIGHT => {
                Some(FastPathInputEvent::MouseEvent(MousePdu {
                    flags: PointerFlags::MOVE,
                    number_of_wheel_rotation_units: 0,
                    x_position: x,
                    y_position: y,
                }))
            }
            Self::Left { x, y, down } if x < WIDTH && y < HEIGHT => {
                Some(FastPathInputEvent::MouseEvent(MousePdu {
                    flags: PointerFlags::LEFT_BUTTON
                        | if down {
                            PointerFlags::DOWN
                        } else {
                            PointerFlags::empty()
                        },
                    number_of_wheel_rotation_units: 0,
                    x_position: x,
                    y_position: y,
                }))
            }
            _ => None,
        }
    }
}
struct Command {
    id: u64,
    sequence: u64,
    ticket: Ticket,
    deadline: Instant,
    event: ReviewedEvent,
}
#[derive(Default)]
pub(super) struct InputState {
    supported: bool,
    enabled: bool,
    next: u64,
    pending: Option<Command>,
    in_flight: Option<u64>,
    receipt: Option<u64>,
}
impl InputState {
    pub(super) fn clear(&mut self) {
        self.enabled = false;
        self.pending = None;
        self.in_flight = None;
        self.receipt = None;
    }
}
impl Session {
    pub(in super::super) fn set_fastpath_supported(&self, supported: bool) {
        if let Ok(mut s) = self.state.lock() {
            s.input.supported = supported;
        }
    }
    pub(super) fn enable_input(&self, ticket: &Ticket, frame: &Frame) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if !self.ticket.same(ticket)
            || !ticket.same(&frame.ticket)
            || s.end.is_some()
            || Instant::now() >= self.deadline
            || s.sequence != frame.sequence
            || !s.input.supported
        {
            return false;
        }
        s.input.enabled = true;
        true
    }
    pub(super) fn submit(
        &self,
        ticket: &Ticket,
        frame: &Frame,
        event: ReviewedEvent,
    ) -> Option<u64> {
        event.wire()?;
        let mut s = self.state.lock().ok()?;
        let now = Instant::now();
        if !self.ticket.same(ticket)
            || !ticket.same(&frame.ticket)
            || s.end.is_some()
            || now >= self.deadline
            || frame.sequence != s.sequence
            || !s.input.enabled
            || !s.input.supported
            || s.input.pending.is_some()
            || s.input.in_flight.is_some()
            || s.input.receipt.is_some()
        {
            return None;
        }
        let id = s.input.next.checked_add(1)?;
        s.input.next = id;
        s.input.pending = Some(Command {
            id,
            sequence: frame.sequence,
            ticket: ticket.clone(),
            deadline: (now + INPUT_DEADLINE).min(self.deadline),
            event,
        });
        self.input_wake.notify_one();
        Some(id)
    }
    pub(in super::super) async fn input_ready(&self) {
        self.input_wake.notified().await;
    }
    fn take_command(&self) -> Option<Command> {
        let mut s = self.state.lock().ok()?;
        let cmd = s.input.pending.take()?;
        if s.end.is_some()
            || Instant::now() >= cmd.deadline
            || !self.ticket.same(&cmd.ticket)
            || cmd.sequence != s.sequence
            || !s.input.enabled
            || !s.input.supported
            || s.input.in_flight.is_some()
        {
            return None;
        }
        s.input.in_flight = Some(cmd.id);
        Some(cmd)
    }
    pub(in super::super) async fn service_input<W: FramedWrite>(
        &self,
        writer: &mut W,
    ) -> Result<()> {
        let Some(cmd) = self.take_command() else {
            return Ok(());
        };
        let Some(event) = cmd.event.wire() else {
            self.end(End::Failed);
            bail!("invalid typed command");
        };
        let mut encoded = ironrdp_session::encode_fastpath_input(&[event])?;
        ensure!(
            encoded.len() == 1 && encoded[0].len() <= 32,
            "unexpected input encoding size"
        );
        let bytes = encoded.pop().unwrap();
        // Only this active-session task can send a frame or read/publish new
        // graphics. Recheck exact owner, generation/nonce and deadline before
        // starting the non-cancel-safe write. The outer worker cancellation
        // drops the sole stream and clears in-flight; it never retries.
        {
            let s = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("poisoned session"))?;
            ensure!(
                s.end.is_none()
                    && s.input.in_flight == Some(cmd.id)
                    && s.input.enabled
                    && self.ticket.same(&cmd.ticket)
                    && s.sequence == cmd.sequence
                    && Instant::now() < cmd.deadline,
                "retired input command"
            );
        }
        match timeout_at(cmd.deadline, writer.write_all(&bytes)).await {
            Ok(Ok(())) => {}
            _ => {
                self.end(End::Failed);
                bail!("input write incomplete or deadline: close stream, no replay");
            }
        }
        let mut s = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned session"))?;
        ensure!(
            s.end.is_none()
                && s.input.in_flight == Some(cmd.id)
                && s.input.enabled
                && self.ticket.same(&cmd.ticket)
                && s.sequence == cmd.sequence
                && Instant::now() < cmd.deadline,
            "no local receipt for stale write"
        );
        s.input.in_flight = None;
        s.input.receipt = Some(cmd.id);
        Ok(())
    }
    pub(super) async fn await_receipt(&self, id: u64) -> Result<()> {
        let until = (Instant::now() + INPUT_DEADLINE).min(self.deadline);
        loop {
            {
                let mut s = self
                    .state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("poisoned session"))?;
                ensure!(s.end.is_none(), "session retired before local receipt");
                if s.input.receipt == Some(id) {
                    s.input.receipt = None;
                    return Ok(());
                }
            }
            ensure!(Instant::now() < until, "local receipt timeout");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recorded {
    Key(u8, bool),
    Move(u16, u16),
    Left(u16, u16, bool),
    Unexpected,
}
#[derive(Clone, Default)]
pub(super) struct Recorder(Arc<Mutex<(VecDeque<Recorded>, bool)>>);
impl Recorder {
    fn push(&self, event: Recorded) {
        let mut s = self.0.lock().unwrap();
        if s.0.len() >= 8 {
            s.1 = true;
        } else {
            s.0.push_back(event);
        }
    }
    pub(super) fn empty(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.0.is_empty() && !s.1
    }
    pub(super) async fn await_event(&self, expected: Recorded) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if let Some(event) = self.0.lock().unwrap().0.pop_front() {
                ensure!(event == expected, "unexpected decoded fixture input");
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "server did not decode expected fixture event"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}
impl RdpServerInputHandler for Recorder {
    fn keyboard(&mut self, e: KeyboardEvent) {
        self.push(match e {
            KeyboardEvent::Pressed {
                code,
                extended: false,
                extended1: false,
            } => Recorded::Key(code, false),
            KeyboardEvent::Released {
                code,
                extended: false,
                extended1: false,
            } => Recorded::Key(code, true),
            _ => Recorded::Unexpected,
        });
    }
    fn mouse(&mut self, e: MouseEvent) {
        self.push(match e {
            MouseEvent::Move { x, y } => Recorded::Move(x, y),
            MouseEvent::Button {
                x,
                y,
                button: MouseButton::Left,
                pressed,
            } => Recorded::Left(x, y, pressed),
            _ => Recorded::Unexpected,
        });
    }
    fn advanced_input_opened(&mut self) {
        self.push(Recorded::Unexpected);
    }
}

// A controllable test writer accepts a strict prefix and fails or stalls. The
// actual live service uses the same FramedWrite contract, no retry. No network
// partial-write injection claim from this test.
struct PartialWriter {
    written: Vec<u8>,
    stall: bool,
}
impl FramedWrite for PartialWriter {
    type WriteAllFut<'a> =
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + 'a>>;
    fn write_all<'a>(&'a mut self, bytes: &'a [u8]) -> Self::WriteAllFut<'a> {
        Box::pin(async move {
            self.written.extend_from_slice(&bytes[..1]);
            if self.stall {
                std::future::pending().await
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "fixture partial",
                ))
            }
        })
    }
}
fn ready() -> (Session, Frame) {
    let session = Session::new(Instant::now() + Duration::from_secs(2), 1, 1);
    session.set_fastpath_supported(true);
    assert!(session.publish(&session.ticket, &vec![0; BYTES]));
    let frame = session.take(&session.ticket).unwrap();
    assert!(session.enable_input(&session.ticket, &frame));
    (session, frame)
}
#[tokio::test]
async fn stale_or_expired_pending_never_writes() {
    for stale in [false, true] {
        let (session, frame) = ready();
        assert!(
            session
                .submit(&session.ticket, &frame, ReviewedEvent::Move { x: 1, y: 2 })
                .is_some()
        );
        if stale {
            assert!(session.publish(&session.ticket, &frame.pixels));
        } else {
            tokio::time::sleep(INPUT_DEADLINE + Duration::from_millis(10)).await;
        }
        let mut writer = PartialWriter {
            written: Vec::new(),
            stall: false,
        };
        session.service_input(&mut writer).await.unwrap();
        assert!(writer.written.is_empty());
        assert!(session.state.lock().unwrap().input.receipt.is_none());
    }
}
#[tokio::test]
async fn partial_write_or_timeout_fails_closed_no_receipt_no_replay() {
    for stall in [false, true] {
        let (session, frame) = ready();
        assert!(
            session
                .submit(&session.ticket, &frame, ReviewedEvent::Move { x: 1, y: 2 })
                .is_some()
        );
        let mut writer = PartialWriter {
            written: Vec::new(),
            stall,
        };
        assert!(session.service_input(&mut writer).await.is_err());
        assert_eq!(writer.written.len(), 1);
        assert!(session.state.lock().unwrap().input.receipt.is_none());
        assert!(!session.current(&session.ticket, &frame));
        assert!(
            session
                .submit(&session.ticket, &frame, ReviewedEvent::Move { x: 1, y: 2 })
                .is_none()
        );
        session.service_input(&mut writer).await.unwrap();
        assert_eq!(writer.written.len(), 1);
    }
}

#[tokio::test]
async fn retirement_during_inflight_drops_write_and_clears_mailbox() {
    let (session, frame) = ready();
    assert!(
        session
            .submit(&session.ticket, &frame, ReviewedEvent::Move { x: 1, y: 2 })
            .is_some()
    );
    let mut writer = PartialWriter {
        written: Vec::new(),
        stall: true,
    };
    let mut wake = session.wake.subscribe();
    let run = async {
        let _lease = WorkerLease(&session);
        tokio::select! {
            biased;
            _ = wake.changed() => {},
            _ = session.service_input(&mut writer) => panic!("stalled write unexpectedly completed"),
        }
    };
    let revoke = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(session.retire(&session.ticket, End::OwnerRetired));
    };
    tokio::join!(run, revoke);
    assert_eq!(writer.written.len(), 1);
    assert!(!session.current(&session.ticket, &frame));
    assert!(session.state.lock().unwrap().input.receipt.is_none());
    session.service_input(&mut writer).await.unwrap();
    assert_eq!(writer.written.len(), 1);
}
