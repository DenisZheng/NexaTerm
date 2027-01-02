//! Internal owner-bound handoff/runtime, shared by the standalone session
//! adapter and synthetic proof tests. Never exports the exact TLS stream,
//! decoder client or authority for a replacement owner.
#[cfg(feature = "reviewed-direct-dial")]
use super::authenticate_reviewed_direct;
use super::{
    AUTH_WINDOW, AuthProof, AuthenticatedVnc, FixtureCredentialError, FixtureVncSecret,
    PreAuthProof, ProbeError, authenticate_with_gate,
};
use rustls::{RootCertStore, pki_types::ServerName};
#[cfg(feature = "reviewed-direct-dial")]
use std::net::SocketAddr;
use std::{future::Future, time::Duration};
#[cfg(test)]
use tokio::time::timeout;
use tokio::{
    net::TcpStream,
    sync::watch,
    time::{Instant, timeout_at},
};
use vnc::{
    Rect, VncClient, VncEvent,
    event_memory::{LeasedVncEvent, PixelBudgetMetrics},
};

mod persistent;
#[cfg(feature = "reviewed-text-transport")]
pub(crate) use persistent::ScopedTextReview;
pub use persistent::{
    FixtureInput, FixtureSession, FixtureSessionFrame, SessionCleanup, SessionEnd, SessionReceipt,
    WheelDirection,
};

const HANDOFF_WINDOW: Duration = Duration::from_secs(2);
const FRAME_WINDOW: Duration = Duration::from_secs(5);
const CLOSE_WINDOW: Duration = Duration::from_secs(2);
const MAX_WIDTH: u16 = 2048;
const MAX_HEIGHT: u16 = 1200;
const MAX_PIXELS: usize = 2048 * 1200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameError {
    Auth(ProbeError),
    OwnerRetired,
    OwnerBusy,
    OwnerEpochExhausted,
    HandoffDeadline,
    InitFailed,
    FrameDeadline,
    DecoderClosed,
    InvalidFrame,
    IncompleteFrame,
    LeaseRetained,
    CloseFailed,
    SessionStopped,
    WorkerJoinFailed,
    RefreshFailed,
    InputRejected,
    InputBusy,
    InputUnconfirmed,
    SessionLeaseExpired,
    UnsolicitedUpdate,
    UpdateCounterExhausted,
    #[cfg(feature = "reviewed-direct-dial")]
    DirectDialFailed,
    #[cfg(feature = "reviewed-direct-dial")]
    DirectStartDeadline,
    #[cfg(feature = "reviewed-direct-dial")]
    DirectEndpointMismatch,
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct OwnerEpoch {
    generation: u64,
    active_attempt: Option<u64>,
}

/// Synthetic owner: one exact channel identity, monotonic generation and
/// attempt number. No Clone and no implicit retry. Dropping the only sender
/// retires every outstanding ticket, even if another owner has the same
/// numeric generation. A fresh attempt requires an explicit action.
pub struct FixtureOwner {
    state: watch::Sender<OwnerEpoch>,
    next_attempt: u64,
}

impl FixtureOwner {
    pub fn new(generation: u64) -> Self {
        let (state, _) = watch::channel(OwnerEpoch {
            generation,
            active_attempt: None,
        });
        Self {
            state,
            next_attempt: 0,
        }
    }

    pub fn generation(&self) -> u64 {
        self.state.borrow().generation
    }

    pub fn advance_generation(&mut self) -> Result<u64, FrameError> {
        let generation = self
            .generation()
            .checked_add(1)
            .ok_or(FrameError::OwnerEpochExhausted)?;
        self.state.send_replace(OwnerEpoch {
            generation,
            active_attempt: None,
        });
        Ok(generation)
    }

    /// Retire the current attempt. Already written application bytes cannot
    /// be recalled; no additional fixture frame may be published.
    pub fn cancel(&mut self) {
        self.state.send_modify(|state| state.active_attempt = None);
    }

    pub fn begin_attempt(
        &mut self,
        expected_generation: u64,
    ) -> Result<FixtureAttempt, FrameError> {
        let current = *self.state.borrow();
        if current.generation != expected_generation {
            return Err(FrameError::OwnerRetired);
        }
        if current.active_attempt.is_some() {
            return Err(FrameError::OwnerBusy);
        }
        let attempt = self
            .next_attempt
            .checked_add(1)
            .ok_or(FrameError::OwnerEpochExhausted)?;
        self.next_attempt = attempt;
        let epoch = OwnerEpoch {
            generation: expected_generation,
            active_attempt: Some(attempt),
        };
        self.state.send_replace(epoch);
        Ok(FixtureAttempt {
            ticket: OwnerTicket {
                receiver: self.state.subscribe(),
                expected: epoch,
            },
        })
    }
}

struct OwnerTicket {
    receiver: watch::Receiver<OwnerEpoch>,
    expected: OwnerEpoch,
}

impl OwnerTicket {
    fn live(&self) -> bool {
        // A closed sender can leave the last value readable, so equality
        // alone does not prove the owner still exists.
        !self.receiver.is_closed() && *self.receiver.borrow() == self.expected
    }

    fn require_live(&self) -> Result<(), FrameError> {
        if self.live() {
            Ok(())
        } else {
            Err(FrameError::OwnerRetired)
        }
    }

    async fn retired(&mut self) {
        while self.live() {
            if self.receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// One explicit, unforgeable fixture attempt. Only its owning ticket can
/// authenticate, and the resulting token cannot be rebound to a new owner.
pub struct FixtureAttempt {
    ticket: OwnerTicket,
}

impl FixtureAttempt {
    pub async fn authenticate<F, Fut>(
        self,
        stream: TcpStream,
        identity: ServerName<'static>,
        roots: RootCertStore,
        supply_secret: F,
    ) -> Result<FixtureAuthenticated, FrameError>
    where
        F: FnOnce(PreAuthProof) -> Fut,
        Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
    {
        self.authenticate_with_handoff_window(
            stream,
            identity,
            roots,
            supply_secret,
            HANDOFF_WINDOW,
        )
        .await
    }

    /// Opt-in, no supplied socket or injectable connector. One numeric dial
    /// in this exact ticket, followed by verified TLS/VNC auth on that socket.
    /// The caller supplies an absolute deadline created at reservation time.
    #[cfg(feature = "reviewed-direct-dial")]
    pub(super) async fn dial_reviewed_direct<F, Fut>(
        self,
        endpoint: SocketAddr,
        identity: ServerName<'static>,
        roots: RootCertStore,
        supply_secret: F,
        deadline: Instant,
    ) -> Result<FixtureAuthenticated, FrameError>
    where
        F: FnOnce(PreAuthProof) -> Fut,
        Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
    {
        let mut ticket = self.ticket;
        ticket.require_live()?;
        if Instant::now() >= deadline {
            return Err(FrameError::DirectStartDeadline);
        }
        let gate = OwnerTicket {
            receiver: ticket.receiver.clone(),
            expected: ticket.expected,
        };
        // A single candidate SocketAddr, never a host name, proxy or list.
        // The biased retirement branch covers pending connect and all
        // subsequent handshake/provider I/O. Recheck after ready results.
        let authenticated = tokio::select! {
            biased;
            _ = ticket.retired() => return Err(FrameError::OwnerRetired),
            result = timeout_at(deadline, async move {
                gate.require_live()?;
                if Instant::now() >= deadline {
                    return Err(FrameError::DirectStartDeadline);
                }
                let stream = TcpStream::connect(endpoint)
                    .await
                    .map_err(|_| FrameError::DirectDialFailed)?;
                gate.require_live()?;
                if Instant::now() >= deadline {
                    return Err(FrameError::DirectStartDeadline);
                }
                if stream.peer_addr().ok() != Some(endpoint) {
                    return Err(FrameError::DirectEndpointMismatch);
                }
                authenticate_reviewed_direct(
                    stream, identity, roots, supply_secret, deadline, move || gate.live(),
                )
                    .await
                    .map_err(|error| match error {
                        ProbeError::AttemptRetired => FrameError::OwnerRetired,
                        ProbeError::Deadline => FrameError::DirectStartDeadline,
                        other => FrameError::Auth(other),
                    })
            }) => result.map_err(|_| FrameError::DirectStartDeadline)??,
        };
        ticket.require_live()?;
        if Instant::now() >= deadline {
            return Err(FrameError::DirectStartDeadline);
        }
        Ok(FixtureAuthenticated {
            authenticated,
            ticket,
            // Worker initialization cannot extend the reviewed startup
            // deadline. The existing stricter handoff window also applies.
            handoff_deadline: (Instant::now() + HANDOFF_WINDOW).min(deadline),
        })
    }

    // Private shorter window enables deterministic expiry fixtures; callers
    // cannot enlarge the public deadline.
    pub(super) async fn authenticate_with_handoff_window<F, Fut>(
        self,
        stream: TcpStream,
        identity: ServerName<'static>,
        roots: RootCertStore,
        supply_secret: F,
        window: Duration,
    ) -> Result<FixtureAuthenticated, FrameError>
    where
        F: FnOnce(PreAuthProof) -> Fut,
        Fut: Future<Output = Result<FixtureVncSecret, FixtureCredentialError>>,
    {
        let mut ticket = self.ticket;
        ticket.require_live()?;
        let gate = OwnerTicket {
            receiver: ticket.receiver.clone(),
            expected: ticket.expected,
        };
        let authenticated = tokio::select! {
            biased;
            _ = ticket.retired() => return Err(FrameError::OwnerRetired),
            result = authenticate_with_gate(stream, identity, roots, supply_secret, AUTH_WINDOW, move || gate.live()) =>
                result.map_err(|error| if error == ProbeError::AttemptRetired {
                    FrameError::OwnerRetired
                } else {
                    FrameError::Auth(error)
                })?,
        };
        ticket.require_live()?;
        Ok(FixtureAuthenticated {
            authenticated,
            ticket,
            handoff_deadline: Instant::now() + window,
        })
    }
}

/// Owned exact auth stream plus the original owner ticket and short deadline.
/// No public raw stream accessor, Clone, Debug, rebind, or automatic refresh.
pub struct FixtureAuthenticated {
    authenticated: AuthenticatedVnc,
    ticket: OwnerTicket,
    handoff_deadline: Instant,
}

impl FixtureAuthenticated {
    #[cfg(test)]
    pub async fn first_frame(self) -> Result<FixtureFirstFrame, FrameError> {
        self.first_frame_with_window(FRAME_WINDOW).await
    }

    #[cfg(test)]
    pub(super) async fn first_frame_with_window(
        self,
        window: Duration,
    ) -> Result<FixtureFirstFrame, FrameError> {
        let Self {
            authenticated,
            mut ticket,
            handoff_deadline,
        } = self;
        ticket.require_live()?;
        if Instant::now() >= handoff_deadline {
            return Err(FrameError::HandoffDeadline);
        }
        let proof = authenticated.proof();
        // The private TLS stream from SecurityResult=0 is moved once, with
        // no replay/trampoline/unsafe Sync and no new dial. The audited fork
        // starts precisely at ClientInit (fixed shared/BGRA/Raw/2 channels).
        let client = tokio::select! {
            biased;
            _ = ticket.retired() => return Err(FrameError::OwnerRetired),
            result = timeout_at(handoff_deadline, VncClient::from_authenticated_raw_stream(authenticated._tls)) => {
                result.map_err(|_| FrameError::HandoffDeadline)?.map_err(|_| FrameError::InitFailed)?
            },
        };

        let mut frame = FirstFrameAccumulator::default();
        // The absolute frame deadline covers synchronous composition,
        // collection and the final closed/leased/owner-bound receipt.
        let frame_deadline = Instant::now() + window;
        let result = if Instant::now() >= handoff_deadline {
            Err(FrameError::HandoffDeadline)
        } else if !ticket.live() {
            Err(FrameError::OwnerRetired)
        } else {
            tokio::select! {
                biased;
                _ = ticket.retired() => Err(FrameError::OwnerRetired),
                result = timeout_at(frame_deadline, collect_first_frame(&client, &mut frame, frame_deadline)) => match result {
                    Ok(result) => result,
                    Err(_) => Err(FrameError::FrameDeadline),
                },
            }
        };
        // Even on error/cancel/timeout after init, close and drain the
        // bounded event channel. The fork close alone is not a joined task
        // or TLS close_notify receipt; the peer EOF is separately asserted
        // by fixtures. Drop is the fail-closed backstop on future cancellation.
        let cleanup = close_and_drain(&client).await;
        drop(client);
        cleanup?;
        result?;
        let outstanding = frame
            .metrics
            .as_ref()
            .ok_or(FrameError::LeaseRetained)?
            .snapshot()
            .current_bytes;
        if outstanding != 0 {
            return Err(FrameError::LeaseRetained);
        }
        let frame = frame.buffer.take().ok_or(FrameError::IncompleteFrame)?;
        if !frame.complete() {
            return Err(FrameError::IncompleteFrame);
        }
        // Last synchronous recipient/deadline checks, after complete
        // coverage and cleanup/lease accounting. Cooperative timeout
        // alone cannot preempt an already-ready CPU composition loop.
        // A real UI must recheck its pane/generation at presentation.
        check_frame_deadline(frame_deadline)?;
        ticket.require_live()?;
        check_frame_deadline(frame_deadline)?;
        Ok(FixtureFirstFrame {
            proof,
            generation: ticket.expected.generation,
            attempt: ticket
                .expected
                .active_attempt
                .ok_or(FrameError::OwnerRetired)?,
            width: frame.width,
            height: frame.height,
            covered_pixels: frame.covered_pixels,
            bgra: frame.bgra,
            pixel_credit_after_close: outstanding,
        })
    }
}

/// First **complete** known fixture frame, never partial. Only bounded BGRA
/// bytes, exact auth and synthetic generation receipts. No arbitrary decoder
/// events, VncClient, raw TLS stream or credentials exposed.
#[cfg(test)]
pub struct FixtureFirstFrame {
    pub proof: AuthProof,
    pub generation: u64,
    pub attempt: u64,
    pub width: u16,
    pub height: u16,
    pub covered_pixels: usize,
    bgra: Vec<u8>,
    pub pixel_credit_after_close: usize,
}

#[cfg(test)]
impl FixtureFirstFrame {
    pub fn bgra(&self) -> &[u8] {
        &self.bgra
    }
}

#[derive(Default)]
struct FirstFrameAccumulator {
    buffer: Option<FrameBuffer>,
    metrics: Option<PixelBudgetMetrics>,
}

struct FrameBuffer {
    width: u16,
    height: u16,
    bgra: Vec<u8>,
    covered: Vec<u8>,
    covered_pixels: usize,
}

impl FrameBuffer {
    fn new(width: u16, height: u16) -> Result<Self, FrameError> {
        if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
            return Err(FrameError::InvalidFrame);
        }
        let pixels = usize::from(width)
            .checked_mul(usize::from(height))
            .filter(|&n| n <= MAX_PIXELS)
            .ok_or(FrameError::InvalidFrame)?;
        let bytes = pixels.checked_mul(4).ok_or(FrameError::InvalidFrame)?;
        Ok(Self {
            width,
            height,
            bgra: vec![0; bytes],
            covered: vec![0; pixels.div_ceil(8)],
            covered_pixels: 0,
        })
    }

    fn complete(&self) -> bool {
        self.covered_pixels == usize::from(self.width) * usize::from(self.height)
    }

    fn bytes_for_rect(&self, rect: Rect) -> Result<usize, FrameError> {
        if rect.width == 0
            || rect.height == 0
            || rect
                .x
                .checked_add(rect.width)
                .is_none_or(|x| x > self.width)
            || rect
                .y
                .checked_add(rect.height)
                .is_none_or(|y| y > self.height)
        {
            return Err(FrameError::InvalidFrame);
        }
        usize::from(rect.width)
            .checked_mul(usize::from(rect.height))
            .and_then(|n| n.checked_mul(4))
            .ok_or(FrameError::InvalidFrame)
    }

    /// Composites already-decoded Raw pixels; this is not a wire decoder.
    /// Every byte range is checked, overlaps count only once, BGRA opacity
    /// is explicit because RFB's unused channel is not alpha.
    fn apply(&mut self, rect: Rect, data: &[u8]) -> Result<(), FrameError> {
        if self.bytes_for_rect(rect)? != data.len() {
            return Err(FrameError::InvalidFrame);
        }
        let width = usize::from(self.width);
        let rect_width = usize::from(rect.width);
        for (i, source) in data.as_chunks::<4>().0.iter().enumerate() {
            let y = usize::from(rect.y) + i / rect_width;
            let x = usize::from(rect.x) + i % rect_width;
            let pixel = y * width + x; // bounded by the checked rectangle/frame
            let dest = self
                .bgra
                .get_mut(pixel * 4..pixel * 4 + 4)
                .ok_or(FrameError::InvalidFrame)?;
            dest[..3].copy_from_slice(&source[..3]);
            dest[3] = 255;
            let mask = 1_u8 << (pixel % 8);
            let covered = self
                .covered
                .get_mut(pixel / 8)
                .ok_or(FrameError::InvalidFrame)?;
            if *covered & mask == 0 {
                *covered |= mask;
                self.covered_pixels += 1;
            }
        }
        Ok(())
    }
}

impl FirstFrameAccumulator {
    fn accept(&mut self, event: LeasedVncEvent) -> Result<bool, FrameError> {
        let (event, lease) = event.into_parts();
        match event {
            VncEvent::SetResolution(screen) if self.buffer.is_none() && lease.is_none() => {
                self.buffer = Some(FrameBuffer::new(screen.width, screen.height)?);
                Ok(false)
            }
            VncEvent::RawImage(rect, data) => {
                let buffer = self.buffer.as_mut().ok_or(FrameError::InvalidFrame)?;
                let lease = lease.ok_or(FrameError::InvalidFrame)?;
                if lease.bytes() != buffer.bytes_for_rect(rect)? || data.len() != lease.bytes() {
                    return Err(FrameError::InvalidFrame);
                }
                if self.metrics.is_none() {
                    self.metrics = Some(lease.metrics());
                }
                buffer.apply(rect, &data)?;
                // Preserve actual pixel credit until the only copy of the
                // decoder payload has been consumed into the bounded buffer.
                drop(data);
                drop(lease);
                Ok(false)
            }
            VncEvent::FramebufferUpdateComplete if lease.is_none() => {
                if self.buffer.as_ref().is_some_and(FrameBuffer::complete) {
                    Ok(true)
                } else {
                    // An empty or partly covered update can be well-framed
                    // but is not a known first image.
                    Err(FrameError::IncompleteFrame)
                }
            }
            VncEvent::Error(_) => Err(FrameError::DecoderClosed),
            _ => Err(FrameError::InvalidFrame),
        }
    }
}

fn check_frame_deadline(deadline: Instant) -> Result<(), FrameError> {
    if Instant::now() >= deadline {
        Err(FrameError::FrameDeadline)
    } else {
        Ok(())
    }
}

#[cfg(test)]
async fn collect_first_frame(
    client: &VncClient,
    frame: &mut FirstFrameAccumulator,
    deadline: Instant,
) -> Result<(), FrameError> {
    loop {
        check_frame_deadline(deadline)?;
        let event = client
            .recv_event_with_lease()
            .await
            .map_err(|_| FrameError::DecoderClosed)?;
        check_frame_deadline(deadline)?;
        let complete = frame.accept(event)?;
        // The await may have been immediately ready, and framebuffer
        // copying is synchronous. Recheck even for a complete update.
        check_frame_deadline(deadline)?;
        if complete {
            return Ok(());
        }
    }
}

#[cfg(test)]
async fn close_and_drain(client: &VncClient) -> Result<(), FrameError> {
    timeout(CLOSE_WINDOW, async {
        client.close().await.map_err(|_| FrameError::CloseFailed)?;
        while let Ok(event) = client.recv_event_with_lease().await {
            drop(event);
        }
        Ok(())
    })
    .await
    .map_err(|_| FrameError::CloseFailed)?
}

#[cfg(test)]
mod deadline_tests {
    use super::*;

    #[test]
    fn absolute_deadline_rejects_expired_ready_work_without_relying_on_a_timer_poll() {
        assert_eq!(
            check_frame_deadline(Instant::now()),
            Err(FrameError::FrameDeadline)
        );
        assert_eq!(
            check_frame_deadline(Instant::now() + Duration::from_secs(1)),
            Ok(())
        );
    }
}
