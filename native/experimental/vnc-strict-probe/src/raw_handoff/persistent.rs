//! Owned persistent session runtime. Same authenticated stream, same
//! audited Raw decoder and leases. No additional security or wire codec.
use super::*;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::sleep_until,
};
use vnc::X11Event;

const INPUT_WINDOW: Duration = Duration::from_millis(250);
// Fixed explicit experiment lease: never auto-extend or reconnect. Production
// may replace this with a reviewed foreground-session lease, not peer traffic.
const SESSION_LEASE: Duration = Duration::from_secs(30 * 60);

/// Explicit directional wheel pulse; exact two RFB pointer messages
/// press and release. Never leave a wheel bit held in ordinary Pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WheelDirection {
    Up,
    Down,
    Left,
    Right,
}
impl WheelDirection {
    fn mask(self) -> u8 {
        match self {
            Self::Up => 8,
            Self::Down => 16,
            Self::Left => 32,
            Self::Right => 64,
        }
    }
}

/// Only explicit, reviewed RFB key/pointer/wheel events. Never clipboard
/// or arbitrary compound macros.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixtureInput {
    Key {
        keysym: u32,
        down: bool,
    },
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// One discrete wheel pulse, no persistent buttons or unbounded count.
    Wheel {
        x: u16,
        y: u16,
        direction: WheelDirection,
    },
}

impl FixtureInput {
    fn wire_events(self) -> [Option<X11Event>; 2] {
        match self {
            Self::Key { keysym, down } => [Some(X11Event::KeyEvent((keysym, down).into())), None],
            Self::Pointer { x, y, buttons } => {
                [Some(X11Event::PointerEvent((x, y, buttons).into())), None]
            }
            Self::Wheel { x, y, direction } => [
                Some(X11Event::PointerEvent((x, y, direction.mask()).into())),
                Some(X11Event::PointerEvent((x, y, 0).into())),
            ],
        }
    }
}

// Text is deliberately absent from the public manual-event enum. The
// worker-side reviewed path is explicitly feature gated. A host must supply
// the real active-paint lifetime guard; the synthetic test mint is test-only.
enum InputPayload {
    Manual(FixtureInput),
    #[cfg(any(test, feature = "reviewed-text-transport"))]
    ReviewedText(TextRequest),
}

#[cfg(any(test, feature = "reviewed-text-transport"))]
struct TextRequest {
    text: vnc::client::connection::ReviewedAsciiText,
    identity: Arc<()>,
    live: TextLease,
    scope_current: Arc<dyn Fn() -> bool + Send + Sync>,
}

// Sole queue/worker half cancels on every drop, including stale admission,
// closed worker queue or a cancelled async operation.
#[cfg(any(test, feature = "reviewed-text-transport"))]
struct TextLease(Arc<std::sync::atomic::AtomicBool>);

#[cfg(any(test, feature = "reviewed-text-transport"))]
impl Drop for TextLease {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(test, feature = "reviewed-text-transport"))]
pub(crate) struct ScopedTextReview {
    text: Option<vnc::client::connection::ReviewedAsciiText>,
    identity: Arc<()>,
    sequence: u64,
    live: Arc<std::sync::atomic::AtomicBool>,
    scope_current: Arc<dyn Fn() -> bool + Send + Sync>,
}

#[cfg(any(test, feature = "reviewed-text-transport"))]
impl ScopedTextReview {
    pub(crate) fn revoke(&self) {
        self.live.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(test, feature = "reviewed-text-transport"))]
impl Drop for ScopedTextReview {
    fn drop(&mut self) {
        self.revoke();
    }
}

struct InputRequest {
    event: InputPayload,
    expected_sequence: u64,
    deadline: Instant,
    receipt: oneshot::Sender<Result<(), FrameError>>,
}

const REFRESH_INTERVAL: Duration = Duration::from_millis(125);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEnd {
    Stopped,
    OwnerRetired,
    Failed(FrameError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionCleanup {
    NoDecoderStarted,
    /// Both fork worker handles returned normally before the deadline and
    /// the event queue was drained; not a TLS close_notify assertion.
    Joined {
        pixel_credit_after_close: Option<usize>,
    },
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionReceipt {
    pub end: SessionEnd,
    pub cleanup: SessionCleanup,
    pub completed_updates: u64,
    pub published_frames: u64,
    // Locally written/flushed incremental requests, NOT proof of peer receipt.
    pub incremental_requests: u64,
}

/// Owned complete snapshot. No Clone, no history in the session, and no
/// decoder credit. Presentation must check the original live session and
/// owner again, particularly if a renderer has retained an older snapshot.
pub struct FixtureSessionFrame {
    identity: Arc<()>,
    proof: AuthProof,
    generation: u64,
    attempt: u64,
    sequence: u64,
    width: u16,
    height: u16,
    pixels: Vec<u8>,
}

impl FixtureSessionFrame {
    pub fn proof(&self) -> AuthProof {
        self.proof
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn attempt(&self) -> u64 {
        self.attempt
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    #[cfg(test)]
    pub fn bgra(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub(crate) fn into_pixel_parts(mut self) -> (Self, Vec<u8>) {
        let pixels = std::mem::take(&mut self.pixels);
        (self, pixels)
    }
}

struct Latest {
    live: bool,
    sequence: u64,
    frame: Option<FixtureSessionFrame>,
}

type Mailbox = Arc<Mutex<Latest>>;

fn retire(mailbox: &Mailbox) {
    // Even a panic/poisoning must not leave consumable pixels.
    let mut slot = mailbox.lock().unwrap_or_else(|error| error.into_inner());
    slot.live = false;
    slot.frame = None;
}

struct WorkerMailbox(Mailbox);

impl Drop for WorkerMailbox {
    fn drop(&mut self) {
        retire(&self.0);
    }
}

/// Sole session controller. Its output is one latest complete frame, not
/// an unbounded stream. Explicit shutdown/join proves the app worker returned;
/// inspect the separate decoder/network cleanup receipt. Dropping this handle
/// signals cancellation and clears the slot, but does not prove a join.
#[must_use = "retain the session and explicitly shut it down/join it"]
pub struct FixtureSession {
    identity: Arc<()>,
    ticket: OwnerTicket,
    mailbox: Mailbox,
    stop: watch::Sender<bool>,
    worker: Option<JoinHandle<SessionReceipt>>,
    input: Option<mpsc::Sender<InputRequest>>,
    lease_deadline: Instant,
}

impl FixtureSession {
    pub(crate) fn same_live_owner(&self, owner: &FixtureOwner) -> bool {
        self.ticket.receiver.same_channel(&owner.state.subscribe())
            && self.ticket.live()
            && !*self.stop.borrow()
            && Instant::now() < self.lease_deadline
    }

    /// Moves out the sole current snapshot. The caller owns this copy; do not
    /// cache a history. No old frame remains queued when a newer one arrives.
    pub fn take_latest(&self, owner: &FixtureOwner) -> Option<FixtureSessionFrame> {
        let mut slot = self.mailbox.try_lock().ok()?;
        if !slot.live || !self.same_live_owner(owner) {
            return None;
        }
        slot.frame.take()
    }

    /// Check immediately at presentation on the owner/UI thread. A retained
    /// A snapshot cannot be validated after B was published, or by another
    /// owner/session with identical numeric generation and sequence.
    pub fn frame_is_current(&self, owner: &FixtureOwner, frame: &FixtureSessionFrame) -> bool {
        let Ok(slot) = self.mailbox.try_lock() else {
            return false;
        };
        slot.live
            && self.same_live_owner(owner)
            && Arc::ptr_eq(&self.identity, &frame.identity)
            && slot.sequence == frame.sequence
    }

    /// Admit at most one queued event; requires the actual current reviewed
    /// framebuffer and the original owner. A closed receipt is unconfirmed,
    /// never a request to retry. No pre-first-frame admission.
    pub fn submit_input(
        &self,
        owner: &FixtureOwner,
        frame: &FixtureSessionFrame,
        event: FixtureInput,
    ) -> Result<oneshot::Receiver<Result<(), FrameError>>, FrameError> {
        if !self.frame_is_current(owner, frame) {
            return Err(FrameError::InputRejected);
        }
        match event {
            FixtureInput::Key { keysym: 0, .. } => return Err(FrameError::InputRejected),
            FixtureInput::Pointer { x, y, buttons }
                if x >= frame.width || y >= frame.height || buttons & !0x07 != 0 =>
            {
                return Err(FrameError::InputRejected);
            }
            FixtureInput::Wheel { x, y, .. } if x >= frame.width || y >= frame.height => {
                return Err(FrameError::InputRejected);
            }
            _ => {}
        }
        let sender = self.input.as_ref().ok_or(FrameError::InputRejected)?;
        let (receipt, receiver) = oneshot::channel();
        sender
            .try_send(InputRequest {
                event: InputPayload::Manual(event),
                expected_sequence: frame.sequence,
                deadline: Instant::now() + INPUT_WINDOW,
                receipt,
            })
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(_) => FrameError::InputBusy,
                mpsc::error::TrySendError::Closed(_) => FrameError::InputRejected,
            })?;
        Ok(receiver)
    }

    /// Fixture-only explicit review; no GUI or clipboard route. Bind exact
    /// validated text to the actual authenticated session and frame. A
    /// production mint must additionally prove the active painted interactive
    /// tab and synchronously revoke on every GUI ownership transition.
    #[cfg(test)]
    pub(crate) fn fixture_review_text(
        &self,
        owner: &FixtureOwner,
        frame: &FixtureSessionFrame,
        text: String,
    ) -> Result<ScopedTextReview, FrameError> {
        self.review_text_with_scope(owner, frame, text, || true)
    }

    /// Exact reviewed text bound to this actual owner/frame and a revocable
    /// UI lifetime witness. The host must never substitute a cached bool.
    #[cfg(any(test, feature = "reviewed-text-transport"))]
    pub(crate) fn review_text_with_scope(
        &self,
        owner: &FixtureOwner,
        frame: &FixtureSessionFrame,
        text: String,
        scope_current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<ScopedTextReview, FrameError> {
        if self.input.is_none() || !self.frame_is_current(owner, frame) || !scope_current() {
            return Err(FrameError::InputRejected);
        }
        let text = vnc::client::connection::ReviewedAsciiText::from_reviewed_text(text)
            .map_err(|_| FrameError::InputRejected)?;
        Ok(ScopedTextReview {
            text: Some(text),
            identity: Arc::clone(&self.identity),
            sequence: frame.sequence,
            live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            scope_current: Arc::new(scope_current),
        })
    }

    /// Consume the reviewed bytes even on rejection or queue-full. Retain
    /// only the revocation half on the caller thread. Never resend.
    #[cfg(any(test, feature = "reviewed-text-transport"))]
    pub(crate) fn submit_text_review(
        &self,
        owner: &FixtureOwner,
        frame: &FixtureSessionFrame,
        review: &mut ScopedTextReview,
    ) -> Result<oneshot::Receiver<Result<(), FrameError>>, FrameError> {
        use std::sync::atomic::Ordering;
        let Some(text) = review.text.take() else {
            return Err(FrameError::InputRejected);
        };
        if !review.live.load(Ordering::Acquire)
            || !(review.scope_current)()
            || !Arc::ptr_eq(&self.identity, &review.identity)
            || review.sequence != frame.sequence
            || !self.frame_is_current(owner, frame)
        {
            review.revoke();
            return Err(FrameError::InputRejected);
        }
        let Some(sender) = self.input.as_ref() else {
            review.revoke();
            return Err(FrameError::InputRejected);
        };
        let (receipt, receiver) = oneshot::channel();
        let submitted = sender.try_send(InputRequest {
            event: InputPayload::ReviewedText(TextRequest {
                text,
                identity: Arc::clone(&review.identity),
                live: TextLease(Arc::clone(&review.live)),
                scope_current: Arc::clone(&review.scope_current),
            }),
            expected_sequence: review.sequence,
            deadline: Instant::now() + INPUT_WINDOW,
            receipt,
        });
        if let Err(error) = submitted {
            review.revoke();
            return Err(match error {
                mpsc::error::TrySendError::Full(_) => FrameError::InputBusy,
                mpsc::error::TrySendError::Closed(_) => FrameError::InputRejected,
            });
        }
        Ok(receiver)
    }

    /// Test only: model an old witness already in the bounded queue
    /// after a newer frame was published. The public admission path rejects
    /// such a witness; the worker must independently reject this race.
    #[cfg(test)]
    pub(crate) fn fixture_enqueue_stale_input(
        &self,
        expected_sequence: u64,
        event: FixtureInput,
    ) -> oneshot::Receiver<Result<(), FrameError>> {
        let (receipt, receiver) = oneshot::channel();
        self.input
            .as_ref()
            .unwrap()
            .try_send(InputRequest {
                event: InputPayload::Manual(event),
                expected_sequence,
                deadline: Instant::now() + INPUT_WINDOW,
                receipt,
            })
            .ok()
            .unwrap();
        receiver
    }

    pub(crate) fn worker_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(|worker| worker.is_finished())
    }

    pub fn request_stop(&self) {
        // Revocation is visible before attempting the short mailbox mutex.
        // Never wait on its worker from the synchronous UI path.
        self.stop.send_replace(true);
        if let Ok(mut slot) = self.mailbox.try_lock() {
            slot.live = false;
            slot.frame = None;
        }
    }

    /// Wait for the actual app worker. Cancellation of this await retains
    /// the JoinHandle in the controller so it may be joined later.
    pub async fn join(&mut self) -> Result<SessionReceipt, FrameError> {
        let joined = self
            .worker
            .as_mut()
            .ok_or(FrameError::WorkerJoinFailed)?
            .await;
        self.worker = None;
        retire(&self.mailbox);
        joined.map_err(|_| FrameError::WorkerJoinFailed)
    }

    pub async fn shutdown(&mut self) -> Result<SessionReceipt, FrameError> {
        self.request_stop();
        self.join().await
    }
}

impl Drop for FixtureSession {
    fn drop(&mut self) {
        // Drop cannot async join. Retire the mailbox and wake the sole
        // worker to execute its bounded decoder/network cleanup.
        self.request_stop();
    }
}

impl FixtureAuthenticated {
    /// Explicit single persistent view-only session on the already verified
    /// TLS stream. No reconnect/re-auth, keyboard/pointer, clipboard or resize.
    #[cfg(test)]
    pub fn start_session(self) -> Result<FixtureSession, FrameError> {
        self.start_session_with_windows(FRAME_WINDOW, REFRESH_INTERVAL)
    }

    /// Explicit opt-in to reviewed interactive input; uses the same strict
    /// authenticated Raw connection. No reconnect or implicit retry.
    #[cfg(test)]
    pub fn start_interactive_session(self) -> Result<FixtureSession, FrameError> {
        self.start_session_with_mode(FRAME_WINDOW, REFRESH_INTERVAL, true)
    }

    // Only local tests can shorten the windows. No public rate knob.
    #[cfg(test)]
    pub(crate) fn start_session_with_windows(
        self,
        window: Duration,
        interval: Duration,
    ) -> Result<FixtureSession, FrameError> {
        self.start_session_with_mode(window, interval, false)
    }

    #[cfg(test)]
    pub(crate) fn start_session_with_mode(
        self,
        window: Duration,
        interval: Duration,
        interactive: bool,
    ) -> Result<FixtureSession, FrameError> {
        self.start_session_with_lease(window, interval, SESSION_LEASE, interactive)
    }

    #[cfg(test)]
    pub(crate) fn start_session_with_lease(
        self,
        window: Duration,
        interval: Duration,
        lease: Duration,
        interactive: bool,
    ) -> Result<FixtureSession, FrameError> {
        self.start_session_with_pixels(
            window,
            interval,
            lease,
            interactive,
            PixelOrder::FixtureBgra,
        )
    }

    /// Product-shaped standalone adapter uses worker-owned RGBA snapshots,
    /// not a second complete framebuffer copy on the GPUI thread.
    pub(crate) fn start_adapter_session(
        self,
        interactive: bool,
    ) -> Result<FixtureSession, FrameError> {
        self.start_session_with_pixels(
            FRAME_WINDOW,
            REFRESH_INTERVAL,
            SESSION_LEASE,
            interactive,
            PixelOrder::Rgba,
        )
    }

    fn start_session_with_pixels(
        self,
        window: Duration,
        interval: Duration,
        lease: Duration,
        interactive: bool,
        pixel_order: PixelOrder,
    ) -> Result<FixtureSession, FrameError> {
        self.ticket.require_live()?;
        let now = Instant::now();
        let lease_deadline = now
            .checked_add(lease)
            .filter(|end| *end > now)
            .ok_or(FrameError::SessionLeaseExpired)?;
        if now >= self.handoff_deadline {
            return Err(FrameError::HandoffDeadline);
        }
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| FrameError::WorkerJoinFailed)?;
        let ticket = OwnerTicket {
            receiver: self.ticket.receiver.clone(),
            expected: self.ticket.expected,
        };
        let identity = Arc::new(());
        let mailbox = Arc::new(Mutex::new(Latest {
            live: true,
            sequence: 0,
            frame: None,
        }));
        let (stop, stopped) = watch::channel(false);
        let (input_tx, input_rx) = mpsc::channel(1);
        let worker = runtime.spawn(run_session(
            self,
            WorkerMailbox(Arc::clone(&mailbox)),
            Arc::clone(&identity),
            stopped,
            input_rx,
            SessionMode {
                interactive,
                window,
                interval,
                lease_deadline,
                pixel_order,
            },
        ));
        Ok(FixtureSession {
            identity,
            ticket,
            mailbox,
            stop,
            worker: Some(worker),
            input: interactive.then_some(input_tx),
            lease_deadline,
        })
    }
}

fn check_live(ticket: &OwnerTicket, stop: &watch::Receiver<bool>) -> Result<(), FrameError> {
    ticket.require_live()?;
    if stop.is_closed() || *stop.borrow() {
        Err(FrameError::SessionStopped)
    } else {
        Ok(())
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !stop.is_closed() && !*stop.borrow() {
        if stop.changed().await.is_err() {
            break;
        }
    }
}

async fn guarded<T>(
    ticket: &mut OwnerTicket,
    stop: &mut watch::Receiver<bool>,
    operation: impl Future<Output = T>,
) -> Result<T, FrameError> {
    check_live(ticket, stop)?;
    let result = tokio::select! {
        biased;
        _ = ticket.retired() => return Err(FrameError::OwnerRetired),
        _ = stopped(stop) => return Err(FrameError::SessionStopped),
        result = operation => result,
    };
    check_live(ticket, stop)?;
    Ok(result)
}

fn end(error: FrameError) -> SessionEnd {
    match error {
        FrameError::OwnerRetired => SessionEnd::OwnerRetired,
        FrameError::SessionStopped => SessionEnd::Stopped,
        error => SessionEnd::Failed(error),
    }
}

#[derive(Clone, Copy)]
enum PixelOrder {
    #[cfg(test)]
    FixtureBgra,
    Rgba,
}

struct SessionMode {
    interactive: bool,
    window: Duration,
    interval: Duration,
    lease_deadline: Instant,
    pixel_order: PixelOrder,
}

async fn run_session(
    token: FixtureAuthenticated,
    mailbox: WorkerMailbox,
    identity: Arc<()>,
    mut stop: watch::Receiver<bool>,
    mut input: mpsc::Receiver<InputRequest>,
    mode: SessionMode,
) -> SessionReceipt {
    let SessionMode {
        interactive,
        window,
        interval,
        lease_deadline,
        pixel_order,
    } = mode;
    let FixtureAuthenticated {
        authenticated,
        mut ticket,
        handoff_deadline,
    } = token;
    let mut receipt = SessionReceipt {
        end: SessionEnd::Failed(FrameError::InitFailed),
        cleanup: SessionCleanup::NoDecoderStarted,
        completed_updates: 0,
        published_frames: 0,
        incremental_requests: 0,
    };
    let proof = authenticated.proof();
    let init = async {
        check_live(&ticket, &stop)?;
        if Instant::now() >= handoff_deadline {
            return Err(FrameError::HandoffDeadline);
        }
        if Instant::now() >= lease_deadline {
            return Err(FrameError::SessionLeaseExpired);
        }
        // No postcheck inside this select: retain any successfully created
        // client so the cleanup below can join its workers even if ownership
        // changed just as initialization completed.
        tokio::select! {
            biased;
            _ = ticket.retired() => Err(FrameError::OwnerRetired),
            _ = stopped(&mut stop) => Err(FrameError::SessionStopped),
            result = timeout_at(handoff_deadline.min(lease_deadline), VncClient::from_authenticated_raw_stream_with_update_start(authenticated._tls)) => {
                result.map_err(|_| if Instant::now() >= lease_deadline {
                    FrameError::SessionLeaseExpired
                } else { FrameError::HandoffDeadline })?.map_err(|_| FrameError::InitFailed)
            },
        }
    }
    .await;
    let client = match init {
        Ok(client) => client,
        Err(error) => {
            receipt.end = end(error);
            return receipt;
        }
    };
    let mut accumulator = FirstFrameAccumulator::default();
    let result = if Instant::now() >= handoff_deadline {
        Err(FrameError::HandoffDeadline)
    } else {
        let mut updates = SessionUpdates {
            proof,
            identity: &identity,
            mailbox: &mailbox.0,
            ticket: &mut ticket,
            stop: &mut stop,
            input: &mut input,
            interactive,
            accumulator: &mut accumulator,
            receipt: &mut receipt,
            window,
            interval,
            lease_deadline,
            pixel_order,
        };
        updates.run(&client).await
    };
    // No stale frame remains readable during slow/failed cleanup.
    retire(&mailbox.0);
    input.close();
    while input.try_recv().is_ok() {}
    receipt.end = match result {
        Err(error) => end(error),
        Ok(()) => SessionEnd::Failed(FrameError::WorkerJoinFailed),
    };
    let close_deadline = Instant::now() + CLOSE_WINDOW;
    let close = timeout_at(close_deadline, client.close_and_join_raw_workers()).await;
    if matches!(close, Ok(Ok(()))) && Instant::now() < close_deadline {
        let credit = accumulator
            .metrics
            .as_ref()
            .map(|metrics| metrics.snapshot().current_bytes);
        receipt.cleanup = if credit.is_some_and(|bytes| bytes != 0) {
            receipt.end = SessionEnd::Failed(FrameError::LeaseRetained);
            SessionCleanup::Unconfirmed
        } else if Instant::now() >= close_deadline {
            SessionCleanup::Unconfirmed
        } else {
            SessionCleanup::Joined {
                pixel_credit_after_close: credit,
            }
        };
    } else {
        receipt.cleanup = SessionCleanup::Unconfirmed;
        // Preserve the actual stop/failure reason separately from lack of
        // joined-worker evidence: no positive cleanup claim.
    }
    drop(client);
    receipt
}

struct SessionUpdates<'a> {
    proof: AuthProof,
    identity: &'a Arc<()>,
    mailbox: &'a Mailbox,
    ticket: &'a mut OwnerTicket,
    stop: &'a mut watch::Receiver<bool>,
    input: &'a mut mpsc::Receiver<InputRequest>,
    interactive: bool,
    accumulator: &'a mut FirstFrameAccumulator,
    receipt: &'a mut SessionReceipt,
    window: Duration,
    interval: Duration,
    lease_deadline: Instant,
    pixel_order: PixelOrder,
}

impl SessionUpdates<'_> {
    fn check_deadline(&self, deadline: Instant) -> Result<(), FrameError> {
        if Instant::now() >= self.lease_deadline {
            return Err(FrameError::SessionLeaseExpired);
        }
        check_frame_deadline(deadline)
    }

    fn timeout_error(&self) -> FrameError {
        if Instant::now() >= self.lease_deadline {
            FrameError::SessionLeaseExpired
        } else {
            FrameError::FrameDeadline
        }
    }

    async fn run(&mut self, client: &VncClient) -> Result<(), FrameError> {
        // Initial nonincremental image retains the original admission
        // deadline. Only the already-known desktop may wait dormant.
        let mut wait_deadline = (Instant::now() + self.window).min(self.lease_deadline);
        let mut request_begin = None;
        loop {
            self.check_deadline(wait_deadline)?;
            let (changed, deadline) = self
                .collect_update(client, request_begin, wait_deadline)
                .await?;
            self.check_deadline(deadline)?;
            self.receipt.completed_updates = self
                .receipt
                .completed_updates
                .checked_add(1)
                .ok_or(FrameError::UpdateCounterExhausted)?;
            if changed {
                self.publish(deadline)?;
            }

            // Pace refreshes. Exactly one outstanding request; any event in
            // this gap, including an update-start marker, is unsolicited.
            let refresh_at = (Instant::now() + self.interval).min(self.lease_deadline);
            loop {
                let input = &mut *self.input;
                let interactive = self.interactive;
                let next = guarded(self.ticket, self.stop, async {
                    tokio::select! {
                        biased;
                        result = client.recv_event_with_lease() => {
                            match result {
                                Ok(_) => Err(FrameError::UnsolicitedUpdate),
                                Err(_) => Err(FrameError::DecoderClosed),
                            }
                        }
                        _ = sleep_until(refresh_at) => Ok(None),
                        req = input.recv(), if interactive => {
                            req.map(Some).ok_or(FrameError::SessionStopped)
                        }
                    }
                })
                .await??;
                let Some(request) = next else {
                    break;
                };
                self.send_input(client, request, self.lease_deadline)
                    .await?;
            }
            self.check_deadline(self.lease_deadline)?;
            check_live(self.ticket, self.stop)?;
            let begin = Instant::now();
            let send_deadline = (begin + self.window).min(self.lease_deadline);
            // Guard the actual network write, not just a queued request:
            // expiry/owner retirement before the writer begins sends zero
            // bytes. A partial write cannot be recalled or retried.
            let ticket = OwnerTicket {
                receiver: self.ticket.receiver.clone(),
                expected: self.ticket.expected,
            };
            let stop = self.stop.clone();
            // Prefer a ready local write receipt over a simultaneous
            // revocation, so already-confirmed writes remain accountable.
            // The operation itself checks live before enqueue and on wire.
            let sent = tokio::select! {
                biased;
                result = client.refresh_strict_raw(send_deadline, move ||
                    ticket.live() && !stop.is_closed() && !*stop.borrow()) => result,
                _ = self.ticket.retired() => return Err(FrameError::OwnerRetired),
                _ = stopped(self.stop) => return Err(FrameError::SessionStopped),
            };
            if sent.is_err() {
                check_live(self.ticket, self.stop)?;
                return Err(if Instant::now() >= send_deadline {
                    self.timeout_error()
                } else {
                    FrameError::RefreshFailed
                });
            }
            self.receipt.incremental_requests = self
                .receipt
                .incremental_requests
                .checked_add(1)
                .ok_or(FrameError::UpdateCounterExhausted)?;
            check_live(self.ticket, self.stop)?;
            self.check_deadline(send_deadline)?;
            // After initial coverage the absence of a peer update is normal.
            // Do not issue another request, even if the screen stays static.
            request_begin = Some(begin);
            wait_deadline = self.lease_deadline;
        }
    }

    async fn send_input(
        &mut self,
        client: &VncClient,
        request: InputRequest,
        frame_deadline: Instant,
    ) -> Result<(), FrameError> {
        let InputRequest {
            event,
            expected_sequence,
            deadline,
            receipt,
        } = request;
        let deadline = deadline.min(frame_deadline);
        // It may have been current at the UI admission but a complete new
        // frame could be published while the request was queued. This worker
        // exclusively publishes frames; while it writes the event(s) no
        // other task can advance this sequence. Fail before wire admission.
        let result = if expected_sequence != self.receipt.published_frames {
            Err(FrameError::InputRejected)
        } else {
            match event {
                #[cfg(any(test, feature = "reviewed-text-transport"))]
                InputPayload::ReviewedText(request) => {
                    self.send_reviewed_text(client, request, deadline).await
                }
                InputPayload::Manual(event) => {
                    let mut result = Ok(());
                    for event in event.wire_events().into_iter().flatten() {
                        let ticket = OwnerTicket {
                            receiver: self.ticket.receiver.clone(),
                            expected: self.ticket.expected,
                        };
                        let stop = self.stop.clone();
                        // Every half of a wheel pulse uses the same owner guard and
                        // absolute deadline. Never retry a partial pulse; close and
                        // report unconfirmed if either half fails.
                        let write = guarded(
                            self.ticket,
                            self.stop,
                            client.input_strict_raw(event, deadline, move || {
                                ticket.live() && !stop.is_closed() && !*stop.borrow()
                            }),
                        )
                        .await;
                        result = match write {
                            Ok(Ok(())) if Instant::now() < deadline => Ok(()),
                            Ok(_) => Err(FrameError::InputUnconfirmed),
                            Err(error) => Err(error),
                        };
                        if result.is_err() {
                            break;
                        }
                    }
                    result
                }
            }
        };
        let _ = receipt.send(result);
        if matches!(result, Err(FrameError::InputUnconfirmed)) {
            self.check_deadline(frame_deadline)?;
        }
        result
    }

    /// Same strict vendor writer and absolute input/session deadline.
    /// This worker alone publishes frames; sequence cannot advance while
    /// this await is in progress. Every underlying write and flush poll still
    /// rechecks exact live owner, stop and the one-way scope lease. No public
    /// generic CopyText bypass and no automatic replay. If cancellation races
    /// a write/flush poll already in progress, the receipt is unconfirmed.
    #[cfg(any(test, feature = "reviewed-text-transport"))]
    async fn send_reviewed_text(
        &mut self,
        client: &VncClient,
        request: TextRequest,
        deadline: Instant,
    ) -> Result<(), FrameError> {
        use std::sync::atomic::Ordering;
        if !self.interactive
            || !Arc::ptr_eq(self.identity, &request.identity)
            || !request.live.0.load(Ordering::Acquire)
            || !(request.scope_current)()
            || Instant::now() >= deadline
        {
            return Err(FrameError::InputRejected);
        }
        let ticket = OwnerTicket {
            receiver: self.ticket.receiver.clone(),
            expected: self.ticket.expected,
        };
        let stop = self.stop.clone();
        let live = request.live;
        let write_guard = Arc::clone(&live.0);
        let scope_current = request.scope_current;
        let worker_scope = Arc::clone(&scope_current);
        let write = guarded(
            self.ticket,
            self.stop,
            client.send_reviewed_ascii_text_strict_raw(request.text, deadline, move || {
                write_guard.load(Ordering::Acquire)
                    && worker_scope()
                    && ticket.live()
                    && !stop.is_closed()
                    && !*stop.borrow()
                    && Instant::now() < deadline
            }),
        )
        .await;
        // The operation's sole permit is spent regardless of outcome. After
        // vendor admission even an owner/stop error may follow partial wire
        // publication. Preserve conservative unconfirmed result and close.
        let still_live = live.0.swap(false, Ordering::AcqRel);
        match write {
            Ok(Ok(())) if still_live && scope_current() && Instant::now() < deadline => Ok(()),
            _ => Err(FrameError::InputUnconfirmed),
        }
    }

    async fn collect_update(
        &mut self,
        client: &VncClient,
        request_begin: Option<Instant>,
        wait_deadline: Instant,
    ) -> Result<(bool, Instant), FrameError> {
        let mut changed = false;
        let mut update_deadline = None;
        loop {
            let deadline = update_deadline.unwrap_or(wait_deadline);
            self.check_deadline(deadline)?;
            enum Next {
                Event(LeasedVncEvent),
                Input(InputRequest),
            }
            let input = &mut *self.input;
            let interactive = self.interactive && self.receipt.published_frames != 0;
            let next = guarded(self.ticket, self.stop, timeout_at(deadline, async {
                tokio::select! {
                    biased;
                    ev = client.recv_event_with_lease() => ev.map(Next::Event).map_err(|_| FrameError::DecoderClosed),
                    req = input.recv(), if interactive => req.map(Next::Input).ok_or(FrameError::SessionStopped),
                }
            })).await?;
            let next = next.map_err(|_| self.timeout_error())??;
            self.check_deadline(deadline)?;
            match next {
                Next::Input(req) => self.send_input(client, req, deadline).await?,
                Next::Event(event) => {
                    if let VncEvent::StrictRawUpdateStarted(started) = event.event() {
                        if update_deadline.is_some()
                            || *started > Instant::now()
                            || request_begin.is_some_and(|begin| *started < begin)
                        {
                            return Err(FrameError::UnsolicitedUpdate);
                        }
                        let started_deadline = (*started + self.window).min(wait_deadline);
                        self.check_deadline(started_deadline)?;
                        update_deadline = Some(started_deadline);
                        continue;
                    }
                    if update_deadline.is_none()
                        && !matches!(event.event(), VncEvent::SetResolution(_))
                    {
                        // No Raw pixels or completion without the ordered
                        // first-byte marker from the strict timed adapter.
                        return Err(if matches!(event.event(), VncEvent::Error(_)) {
                            FrameError::DecoderClosed
                        } else {
                            FrameError::InvalidFrame
                        });
                    }
                    changed |= matches!(event.event(), VncEvent::RawImage(..));
                    if self.accumulator.accept(event)? {
                        let deadline = update_deadline.ok_or(FrameError::InvalidFrame)?;
                        self.check_deadline(deadline)?;
                        return Ok((changed, deadline));
                    }
                }
            }
        }
    }

    fn publish(&mut self, deadline: Instant) -> Result<(), FrameError> {
        check_live(self.ticket, self.stop)?;
        self.check_deadline(deadline)?;
        let frame = self
            .accumulator
            .buffer
            .as_ref()
            .filter(|frame| frame.complete())
            .ok_or(FrameError::IncompleteFrame)?;
        let sequence = self
            .receipt
            .published_frames
            .checked_add(1)
            .ok_or(FrameError::UpdateCounterExhausted)?;
        // At most working framebuffer + previous mailbox + new snapshot,
        // not an unbounded queue. No decoder lease stored in the mailbox.
        let mut pixels = frame.bgra.clone();
        match self.pixel_order {
            #[cfg(test)]
            PixelOrder::FixtureBgra => {}
            PixelOrder::Rgba => {
                for pixel in pixels.as_chunks_mut::<4>().0 {
                    pixel.swap(0, 2);
                }
            }
        }
        check_live(self.ticket, self.stop)?;
        self.check_deadline(deadline)?;
        let snapshot = FixtureSessionFrame {
            identity: Arc::clone(self.identity),
            proof: self.proof,
            generation: self.ticket.expected.generation,
            attempt: self
                .ticket
                .expected
                .active_attempt
                .ok_or(FrameError::OwnerRetired)?,
            sequence,
            width: frame.width,
            height: frame.height,
            pixels,
        };
        let mut slot = self.mailbox.lock().map_err(|_| FrameError::InvalidFrame)?;
        check_live(self.ticket, self.stop)?;
        self.check_deadline(deadline)?;
        if !slot.live {
            return Err(FrameError::SessionStopped);
        }
        slot.frame = Some(snapshot);
        slot.sequence = sequence;
        // Check again while the slot is locked, including any synchronous
        // copy/deallocation. A late/retired publication is never available.
        if let Err(error) = self
            .check_deadline(deadline)
            .and_then(|()| check_live(self.ticket, self.stop))
        {
            slot.live = false;
            slot.frame = None;
            return Err(error);
        }
        self.receipt.published_frames = sequence;
        Ok(())
    }
}
