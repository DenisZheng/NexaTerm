//! Standalone GPUI desktop image/interaction bridge, not a terminal pane.
//! No dialer, saved credentials, production route, or automatic reconnect.
//! The host must wire exact active-tab/overlay lifecycle before enabling input.
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, Corners, Entity, EntityId, FocusHandle, ImageId,
    InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, Modifiers, ModifiersChangedEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, RenderImage, ScrollDelta, ScrollEvent, ScrollSource, Styled, Subscription, TouchPhase,
    Window, WindowId, canvas, component::WindowExt, div, point, px, rgb, size,
};
#[cfg(feature = "reviewed-text-transport")]
pub use nexaterm_vnc_session_adapter::session_adapter::ReviewedTextOutcome;
pub use nexaterm_vnc_session_adapter::session_adapter::{
    Access, CredentialDecision, CredentialReview, EndpointReview, ManualInput, NativeSession,
    ReviewError, ReviewedEndpoint, SessionAttempt, SessionOwner, StartError, StartFailure,
    VncPassword,
};
use nexaterm_vnc_session_adapter::session_adapter::{
    FramePoll, FrameWitness, InputPoll, ManualReceipt, SessionError, SessionReceipt, WheelDirection,
};
#[cfg(feature = "reviewed-text-transport")]
use nexaterm_vnc_session_adapter::session_adapter::{ReviewedTextPoll, ReviewedTextReceipt};
#[cfg(feature = "reviewed-text-transport")]
use std::cell::RefCell;
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};

#[cfg(test)]
mod text_scope_model;

const MAX_WIDTH: u16 = 2048;
const MAX_HEIGHT: u16 = 1200;
const POLL: Duration = Duration::from_millis(33);
const MAX_PENDING: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProjectionError {
    InvalidShape,
    InvalidAlpha,
}

fn validate_rgba(width: u16, height: u16, pixels: &[u8]) -> Result<(), ProjectionError> {
    if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
        return Err(ProjectionError::InvalidShape);
    }
    let expected = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|v| v.checked_mul(4))
        .ok_or(ProjectionError::InvalidShape)?;
    if pixels.len() != expected {
        return Err(ProjectionError::InvalidShape);
    }
    if pixels.as_chunks::<4>().0.iter().any(|p| p[3] != 255) {
        return Err(ProjectionError::InvalidAlpha);
    }
    Ok(())
}

/// gpui-pre 0.3.16 RenderImage explicitly expects BGRA, despite image::Frame
/// carrying an RgbaImage container. Transfer the same owned allocation and
/// swap R/B in place; no encoding, JPEG/PNG, URL, texture/history or extra
/// retained CPU framebuffer. GPUI's image atlas owns its separate GPU copy.
fn render_rgba(
    width: u16,
    height: u16,
    mut pixels: Vec<u8>,
) -> Result<Arc<RenderImage>, ProjectionError> {
    validate_rgba(width, height, &pixels)?;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(u32::from(width), u32::from(height), pixels)
        .ok_or(ProjectionError::InvalidShape)?;
    let frames: smallvec::SmallVec<[image::Frame; 1]> =
        smallvec::SmallVec::from_iter([image::Frame::new(buffer)]);
    Ok(Arc::new(RenderImage::new(frames)))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Viewport {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Viewport {
    fn fit(bounds: Bounds<Pixels>, width: u16, height: u16) -> Option<Self> {
        let x = f32::from(bounds.origin.x);
        let y = f32::from(bounds.origin.y);
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if width == 0
            || height == 0
            || width > MAX_WIDTH
            || height > MAX_HEIGHT
            || ![x, y, w, h].iter().all(|v| v.is_finite())
            || w <= 0.0
            || h <= 0.0
        {
            return None;
        }
        let scale = (w / f32::from(width)).min(h / f32::from(height));
        let dw = f32::from(width) * scale;
        let dh = f32::from(height) * scale;
        let out = Self {
            x: x + (w - dw) / 2.0,
            y: y + (h - dh) / 2.0,
            w: dw,
            h: dh,
        };
        if ![out.x, out.y, out.w, out.h, out.x + out.w, out.y + out.h]
            .iter()
            .all(|v| v.is_finite())
            || out.w <= 0.0
            || out.h <= 0.0
        {
            return None;
        }
        Some(out)
    }
    fn bounds(self) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(self.x), px(self.y)),
            size: size(px(self.w), px(self.h)),
        }
    }
    /// Half-open letterboxed rectangle, never clamp outside clicks.
    fn pixel(self, p: Point<Pixels>, width: u16, height: u16) -> Option<(u16, u16)> {
        let x = f32::from(p.x);
        let y = f32::from(p.y);
        if !x.is_finite()
            || !y.is_finite()
            || x < self.x
            || y < self.y
            || x >= self.x + self.w
            || y >= self.y + self.h
        {
            return None;
        }
        let dx = ((x - self.x) / self.w * f32::from(width)).floor();
        let dy = ((y - self.y) / self.h * f32::from(height)).floor();
        if dx < 0.0 || dy < 0.0 || dx >= f32::from(width) || dy >= f32::from(height) {
            return None;
        }
        Some((dx as u16, dy as u16))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FrameStamp {
    generation: u64,
    attempt: u64,
    sequence: u64,
    image: ImageId,
}

struct Projected {
    witness: FrameWitness,
    image: Arc<RenderImage>,
}
impl Projected {
    fn stamp(&self) -> FrameStamp {
        FrameStamp {
            generation: self.witness.generation(),
            attempt: self.witness.attempt(),
            sequence: self.witness.sequence(),
            image: self.image.id,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
struct PaintReceipt {
    scope: u64,
    stamp: FrameStamp,
    viewport: Viewport,
}

#[derive(Clone, Copy)]
struct HostScope {
    epoch: u64,
    visible: bool,
    manual: bool,
}
impl HostScope {
    // No reuse even after tab visibility A→B→A or overlay open→close.
    fn change(&mut self, visible: bool, manual: bool) -> bool {
        let Some(next) = self.epoch.checked_add(1) else {
            self.visible = false;
            self.manual = false;
            return false;
        };
        self.epoch = next;
        self.visible = visible;
        self.manual = manual;
        true
    }
    fn accepts_paint(self, receipt: PaintReceipt, stamp: FrameStamp) -> bool {
        self.visible && receipt.scope == self.epoch && receipt.stamp == stamp
    }
    fn accepts(self, receipt: PaintReceipt, stamp: FrameStamp) -> bool {
        self.manual && self.accepts_paint(receipt, stamp)
    }
}

/// Basic unmodified keysyms only. No IME, clipboard, shortcuts, macro,
/// held-repeat, command/control/shift chord or automatic key generation.
fn basic_keysym(key: &str, key_char: Option<&str>) -> Option<u32> {
    let special = match key {
        "enter" | "return" => 0xff0d,
        "escape" => 0xff1b,
        "backspace" => 0xff08,
        "tab" => 0xff09,
        "delete" => 0xffff,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "insert" => 0xff63,
        "f1" => 0xffbe,
        "f2" => 0xffbf,
        "f3" => 0xffc0,
        "f4" => 0xffc1,
        "f5" => 0xffc2,
        "f6" => 0xffc3,
        "f7" => 0xffc4,
        "f8" => 0xffc5,
        "f9" => 0xffc6,
        "f10" => 0xffc7,
        "f11" => 0xffc8,
        "f12" => 0xffc9,
        "space" => 0x20,
        _ => 0,
    };
    if special != 0 {
        // Special keys are semantic; reject an unrelated typed character.
        if let Some(ch) = key_char
            && !matches!(
                (key, ch),
                ("space", " ") | ("enter", "\r") | ("return", "\r") | ("tab", "\t")
            )
        {
            return None;
        }
        return Some(special);
    }
    let bytes = key.as_bytes();
    if bytes.len() != 1
        || !(0x20..=0x7e).contains(&bytes[0])
        || key_char.is_some_and(|ch| ch != key)
    {
        return None;
    }
    Some(u32::from(bytes[0]))
}

// GPUI exposes aggregate modifier state, not left/right scancodes. Map
// logical Shift/Ctrl/Alt to deterministic left X11 keysyms; reject platform,
// function and ambiguous simultaneous changes rather than inventing presses.
const SHIFT: u8 = 1;
const CTRL: u8 = 2;
const ALT: u8 = 4;
fn logical_modifiers(m: Modifiers) -> Option<u8> {
    if m.platform || m.function {
        return None;
    }
    Some(u8::from(m.shift) | (u8::from(m.control) << 1) | (u8::from(m.alt) << 2))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModPlan {
    Ignore,
    Close,
    Send { next: u8, keysym: u32, down: bool },
}

#[derive(Default)]
struct ModifierState {
    neutral_seen: bool,
    tracked: u8,
}
impl ModifierState {
    fn observe_neutral(&mut self, actual: Option<u8>) {
        if self.tracked == 0 && actual == Some(0) {
            self.neutral_seen = true;
        }
    }
    fn plan(&mut self, actual: Option<u8>) -> ModPlan {
        let Some(actual) = actual else {
            self.neutral_seen = false;
            return if self.tracked == 0 {
                ModPlan::Ignore
            } else {
                ModPlan::Close
            };
        };
        if actual == self.tracked {
            self.observe_neutral(Some(actual));
            return ModPlan::Ignore;
        }
        if !self.neutral_seen {
            return if self.tracked == 0 {
                ModPlan::Ignore
            } else {
                ModPlan::Close
            };
        }
        let changed = actual ^ self.tracked;
        let keysym = match changed {
            SHIFT => 0xffe1, // Shift_L
            CTRL => 0xffe3,  // Control_L
            ALT => 0xffe9,   // Alt_L
            _ => {
                self.neutral_seen = false;
                return if self.tracked == 0 {
                    ModPlan::Ignore
                } else {
                    ModPlan::Close
                };
            }
        };
        ModPlan::Send {
            next: actual,
            keysym,
            down: actual & changed != 0,
        }
    }
    fn admitted(&mut self, next: u8) {
        self.tracked = next;
    }
    fn matches(&self, actual: Option<u8>) -> bool {
        actual == Some(self.tracked)
    }
    fn forget_neutral(&mut self) {
        self.neutral_seen = false;
    }
}

fn modifier_key(key: &str) -> bool {
    matches!(
        key,
        "shift"
            | "control"
            | "ctrl"
            | "alt"
            | "option"
            | "super"
            | "cmd"
            | "command"
            | "win"
            | "meta"
            | "fn"
            | "platform"
            | "function"
    )
}

fn key_identity(key: &str) -> String {
    // GPUI may expose a letter with different case when Shift changes.
    // The actual admitted keysym is separately retained for release.
    if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
        key.to_ascii_lowercase()
    } else {
        key.to_owned()
    }
}

/// Restrict chords to semantic navigation/function keys and unambiguous
/// ASCII. In particular do not turn alternate layouts, AltGr, dead-key or
/// IME-transformed text into a raw keysym. Shift punctuation is deliberately
/// unavailable since GPUI can change key identity on several platforms.
fn reviewed_keysym(key: &str, key_char: Option<&str>, mods: u8) -> Option<u32> {
    if mods == 0 {
        return basic_keysym(key, key_char);
    }
    if key.len() == 1 && key.as_bytes()[0].is_ascii_alphabetic() {
        let lower = key.as_bytes()[0].to_ascii_lowercase();
        let expected = if mods & SHIFT != 0 {
            lower.to_ascii_uppercase()
        } else {
            lower
        };
        if key_char.is_some_and(|ch| {
            let bytes = ch.as_bytes();
            bytes.len() != 1
                || (bytes[0] != expected && !(mods & CTRL != 0 && bytes[0] == lower - b'a' + 1))
        }) {
            return None;
        }
        // Send the base letter with separately admitted modifier(s). Retain
        // exactly this keysym for key-up even if Shift is released first.
        return Some(u32::from(lower));
    }
    if key.len() == 1 && mods & SHIFT != 0 {
        return None;
    }
    basic_keysym(key, key_char)
}

/// GPUI Windows/X11 source uses positive content displacement for up/left.
/// One bounded pulse per discrete pointer event, no remainder / momentum,
/// no guessed multi-axis ordering. Actual physical direction still needs
/// validation on each target platform.
fn wheel_direction(delta: ScrollDelta) -> Option<WheelDirection> {
    let ScrollDelta::Lines(delta) = delta else {
        return None;
    };
    if !delta.x.is_finite() || !delta.y.is_finite() {
        return None;
    }
    match (delta.x, delta.y) {
        (x, 0.) if x > 0. => Some(WheelDirection::Left),
        (x, 0.) if x < 0. => Some(WheelDirection::Right),
        (0., y) if y > 0. => Some(WheelDirection::Up),
        (0., y) if y < 0. => Some(WheelDirection::Down),
        _ => None,
    }
}

fn button_mask(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(1),
        MouseButton::Middle => Some(2),
        MouseButton::Right => Some(4),
        _ => None,
    }
}

/// Closing cannot be mistaken for a completed join; a failed/unconfirmed
/// receipt remains visible to the host and is not an automatic retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneStatus {
    Live,
    Closing,
    Closed(Result<SessionReceipt, SessionError>),
}

/// Inert, move-only exact outbound ASCII review draft. This contains no
/// approval or worker lease. A host must display the exact bytes and
/// destination (remote clipboard, not remote execution), then consume it
/// from the explicit confirmation callback. Do not log the text.
#[cfg(feature = "reviewed-text-transport")]
pub struct VncTextReview {
    tab: VncTabId,
    pane_identity: Arc<()>,
    pane: EntityId,
    window: WindowId,
    paint: PaintReceipt,
    text: String,
}

#[cfg(feature = "reviewed-text-transport")]
impl VncTextReview {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn tab(&self) -> VncTabId {
        self.tab
    }
}

pub struct VncPane {
    owner: SessionOwner,
    session: Option<NativeSession>,
    host: HostScope,
    window_id: WindowId,
    pane_id: EntityId,
    focus: FocusHandle,
    projection: Option<Projected>,
    paint: Rc<Cell<Option<PaintReceipt>>>,
    paint_failed: Rc<Cell<bool>>,
    pending: Vec<ManualReceipt>,
    #[cfg(feature = "reviewed-text-transport")]
    text_owner_identity: Arc<()>,
    #[cfg(feature = "reviewed-text-transport")]
    text_pending: Rc<RefCell<Option<ReviewedTextReceipt>>>,
    #[cfg(feature = "reviewed-text-transport")]
    text_outcome: Option<ReviewedTextOutcome>,
    key: Option<(String, u32)>,
    modifiers: ModifierState,
    button: Option<MouseButton>,
    status: PaneStatus,
    _hooks: Vec<Subscription>,
}

impl VncPane {
    /// Host must move in the exact owner and session produced by the reviewed
    /// adapter on a live Tokio runtime. This constructor itself performs no
    /// network/credential action. Default is hidden and input disarmed.
    pub fn new(
        owner: SessionOwner,
        session: NativeSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let window_id = window.window_handle().window_id();
        let pane_id = cx.entity_id();
        let blur = cx.on_focus_out(&focus, window, |this, _, window, cx| {
            this.revoke_scope(window, cx)
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.revoke_scope(window, cx);
            }
        });
        let visibility = cx.observe_window_visibility(window, |this, visibility, window, cx| {
            if !visibility.is_visible() {
                this.revoke_scope(window, cx);
            }
        });
        let bounds =
            cx.observe_window_bounds(window, |this, window, cx| this.revoke_scope(window, cx));
        let release = cx.on_release(|this, cx| {
            // Unexpected host drop: best-effort stop+join detached from entity.
            // No callback to a replacement owner, no false join receipt.
            #[cfg(feature = "reviewed-text-transport")]
            this.retire_text_receipt();
            this.paint.set(None);
            if let Some(old) = this.projection.take() {
                cx.drop_image(old.image, None);
            }
            if let Some(mut session) = this.session.take() {
                session.request_stop();
                this.owner.cancel_current();
                cx.background_executor()
                    .spawn(async move {
                        let _ = session.join().await;
                    })
                    .detach();
            }
        });
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |weak, cx| {
            loop {
                executor.timer(POLL).await;
                // Use the pinned window context explicitly. A hidden tab
                // is not in the current scene, but its worker still needs
                // bounded cleanup polling until the exact entity is gone.
                let result = cx.update(|window, app| {
                    weak.update(app, |this, cx| {
                        this.tick(window, cx);
                        !matches!(this.status, PaneStatus::Closed(_))
                    })
                });
                if !matches!(result, Ok(Ok(true))) {
                    break;
                }
            }
        })
        .detach();
        Self {
            owner,
            session: Some(session),
            host: HostScope {
                epoch: 1,
                visible: false,
                manual: false,
            },
            window_id,
            pane_id,
            focus,
            projection: None,
            paint: Rc::new(Cell::new(None)),
            paint_failed: Rc::new(Cell::new(false)),
            pending: Vec::with_capacity(MAX_PENDING),
            #[cfg(feature = "reviewed-text-transport")]
            text_owner_identity: Arc::new(()),
            #[cfg(feature = "reviewed-text-transport")]
            text_pending: Rc::new(RefCell::new(None)),
            #[cfg(feature = "reviewed-text-transport")]
            text_outcome: None,
            key: None,
            modifiers: ModifierState::default(),
            button: None,
            status: PaneStatus::Live,
            _hooks: vec![blur, activation, visibility, bounds, release],
        }
    }

    pub fn status(&self) -> PaneStatus {
        self.status
    }

    /// Host calls before switching tab/overlay, changing active pane, or
    /// releasing a view. Manual permission must additionally be an explicit
    /// reviewed interactive scope. No terminal/tab focus is inherited.
    pub fn set_host_scope(
        &mut self,
        visible: bool,
        manual: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let manual = visible
            && manual
            && self
                .session
                .as_ref()
                .is_some_and(|session| session.access() == Access::Interactive);
        if self.host.visible == visible && self.host.manual == manual {
            return;
        }
        #[cfg(feature = "reviewed-text-transport")]
        self.revoke_text_scope();
        self.paint.set(None);
        self.modifiers.forget_neutral();
        if !self.host.change(visible, manual) || self.has_inflight() {
            self.request_close(window, cx);
            return;
        }
        if manual && self.focus.is_focused(window) {
            self.modifiers
                .observe_neutral(logical_modifiers(window.modifiers()));
        }
        cx.notify();
    }

    fn has_inflight(&self) -> bool {
        #[cfg(feature = "reviewed-text-transport")]
        if self.text_pending.borrow().is_some() {
            return true;
        }
        self.key.is_some()
            || self.modifiers.tracked != 0
            || self.button.is_some()
            || !self.pending.is_empty()
    }

    fn revoke_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "reviewed-text-transport")]
        self.revoke_text_scope();
        self.paint.set(None);
        self.modifiers.forget_neutral();
        // Host must explicitly renew manual scope after blur/resize; no
        // automatic synthetic releases to a now-hidden or stale owner.
        if !self.host.change(self.host.visible, false) || self.has_inflight() {
            self.request_close(window, cx);
        } else {
            cx.notify();
        }
    }

    fn drop_projection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "reviewed-text-transport")]
        self.revoke_text_scope();
        self.paint.set(None);
        if let Some(old) = self.projection.take() {
            cx.drop_image(old.image, Some(window));
        }
    }

    /// Host should wait for PaneStatus::Closed before releasing this pane;
    /// worker receipt explicitly distinguishes unconfirmed network cleanup.
    pub fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(feature = "reviewed-text-transport")]
        self.retire_text_receipt();
        let Some(mut session) = self.session.take() else {
            return;
        };
        self.paint.set(None);
        self.host.manual = false;
        self.host.visible = false;
        self.pending.clear();
        self.key = None;
        self.modifiers = ModifierState::default();
        self.button = None;
        session.request_stop();
        self.drop_projection(window, cx);
        self.status = PaneStatus::Closing;
        // Detached entity-weak join survives tab/window removal; if the view
        // no longer exists, actual receipt is not reported as confirmed UI.
        cx.spawn(async move |weak, cx| {
            let result = session.join().await;
            let _ = weak.update(cx, |this, cx| {
                if matches!(this.status, PaneStatus::Closing) {
                    let _ = this.owner.release_joined(&session);
                    this.status = PaneStatus::Closed(result);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn exact_window(&self, window: &Window) -> bool {
        window.window_handle().window_id() == self.window_id
    }
    fn physical_scope(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.host.visible
            && self.host.manual
            && self.exact_window(window)
            && window.is_window_active()
            && window.visibility().is_visible()
            && self.focus.is_focused(window)
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }

    #[cfg(feature = "reviewed-text-transport")]
    fn revoke_text_scope(&self) {
        if let Some(receipt) = self.text_pending.borrow().as_ref() {
            receipt.revoke();
        }
    }

    #[cfg(feature = "reviewed-text-transport")]
    fn retire_text_receipt(&mut self) {
        // Revoke before owner/paint/session mutation. A pending or lost
        // receipt is unconfirmed, never a reason to resend or reconnect.
        if let Some(mut receipt) = self.text_pending.borrow_mut().take() {
            receipt.revoke();
            self.text_outcome = Some(match receipt.poll() {
                ReviewedTextPoll::Finished(outcome) => outcome,
                ReviewedTextPoll::Pending | ReviewedTextPoll::Consumed => {
                    ReviewedTextOutcome::Unconfirmed(None)
                }
            });
        }
    }

    #[cfg(feature = "reviewed-text-transport")]
    fn poll_text_receipt(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let outcome = {
            let mut pending = self.text_pending.borrow_mut();
            let outcome = match pending.as_mut().map(ReviewedTextReceipt::poll) {
                Some(ReviewedTextPoll::Finished(outcome)) => Some(outcome),
                Some(ReviewedTextPoll::Consumed) => Some(ReviewedTextOutcome::Unconfirmed(None)),
                Some(ReviewedTextPoll::Pending) | None => None,
            };
            if outcome.is_some() {
                pending.take();
            }
            outcome
        };
        if let Some(outcome) = outcome {
            self.text_outcome = Some(outcome);
            if outcome != ReviewedTextOutcome::WrittenLocally {
                self.request_close(window, cx);
                return false;
            }
            cx.notify(); // safe only after terminal local write/flush result
        }
        true
    }

    fn receipt_poll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        #[cfg(feature = "reviewed-text-transport")]
        if !self.poll_text_receipt(window, cx) {
            return false;
        }
        let mut i = 0;
        while i < self.pending.len() {
            match self.pending[i].poll() {
                InputPoll::Pending => i += 1,
                InputPoll::WrittenLocally => {
                    self.pending.remove(i);
                }
                InputPoll::Unconfirmed(_) | InputPoll::Consumed => {
                    self.request_close(window, cx);
                    return false;
                }
            }
        }
        true
    }

    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_none() {
            return;
        }
        if self.paint_failed.replace(false) {
            self.request_close(window, cx);
            return;
        }
        if !self.receipt_poll(window, cx) {
            return;
        }
        if !self.exact_window(window) || (!self.physical_scope(window, cx) && self.has_inflight()) {
            self.request_close(window, cx);
            return;
        }
        if self.modifiers.tracked != 0
            && !self
                .modifiers
                .matches(logical_modifiers(window.modifiers()))
        {
            self.request_close(window, cx);
            return;
        }
        let session = self.session.as_ref().unwrap();
        if session.worker_finished() || !session.is_live_owner(&self.owner) {
            self.request_close(window, cx);
            return;
        }
        if !self.host.visible {
            return;
        }
        match session.poll_frame(&self.owner) {
            FramePoll::Frame(frame) => {
                let (witness, pixels) = frame.into_render_parts();
                let (w, h) = witness.dimensions();
                let Ok(image) = render_rgba(w, h, pixels) else {
                    self.request_close(window, cx);
                    return;
                };
                // The worker can replace the frame while conversion occurs;
                // drop this CPU projection before publishing if now stale.
                if !session.frame_witness_is_current(&self.owner, &witness) {
                    self.drop_projection(window, cx);
                    cx.notify();
                    return;
                }
                self.drop_projection(window, cx);
                self.projection = Some(Projected { witness, image });
                cx.notify();
            }
            FramePoll::Retired => self.request_close(window, cx),
            FramePoll::Empty => {
                if self
                    .projection
                    .as_ref()
                    .is_some_and(|p| !session.frame_witness_is_current(&self.owner, &p.witness))
                {
                    self.drop_projection(window, cx);
                    cx.notify();
                }
            }
        }
    }

    /// Recheck actual paint witness, owner generation/attempt/frame, visible
    /// scope, focus and window/dialog/drag on every manual event.
    fn current_projection(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(&Projected, Viewport)> {
        if !self.physical_scope(window, cx) {
            return None;
        }
        let receipt = self.paint.get()?;
        let p = self.projection.as_ref()?;
        let session = self.session.as_ref()?;
        if !self.host.accepts(receipt, p.stamp())
            || !session.frame_witness_is_current(&self.owner, &p.witness)
        {
            return None;
        }
        Some((p, receipt.viewport))
    }

    #[cfg(feature = "reviewed-text-transport")]
    fn prepare_text_review(
        &self,
        tab: VncTabId,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<VncTextReview, SessionError> {
        if text.is_empty()
            || text.len() > 1024
            || !text.bytes().all(|b| (b' '..=b'~').contains(&b))
            || self.has_inflight()
            || self.text_outcome.is_some()
            || window.has_active_sheet(cx)
            || window.has_active_prompt()
            || self.paint_failed.get()
        {
            return Err(SessionError::InputRejected);
        }
        self.current_projection(window, cx)
            .ok_or(SessionError::InputRejected)?;
        let paint = self.paint.get().ok_or(SessionError::InputRejected)?;
        Ok(VncTextReview {
            tab,
            pane_identity: Arc::clone(&self.text_owner_identity),
            pane: self.pane_id,
            window: self.window_id,
            paint,
            text,
        })
    }

    #[cfg(feature = "reviewed-text-transport")]
    fn confirm_text_review(
        &mut self,
        review: VncTextReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), SessionError> {
        // The review is inert until this explicit confirm. Recheck the
        // actual recipient, paint, viewport and active interactive scope.
        // A new GPUI witness is captured only after the real review action;
        // an earlier display/redraw is not a positive authorization.
        if !Arc::ptr_eq(&review.pane_identity, &self.text_owner_identity)
            || review.pane != self.pane_id
            || review.window != self.window_id
            || self.paint.get() != Some(review.paint)
            || self.has_inflight()
            || self.text_outcome.is_some()
            || window.has_active_sheet(cx)
            || window.has_active_prompt()
            || self.paint_failed.get()
        {
            return Err(SessionError::InputRejected);
        }
        let (projection, _) = self
            .current_projection(window, cx)
            .ok_or(SessionError::InputRejected)?;
        let epoch = window
            .interaction_scope_witness(cx)
            .ok_or(SessionError::InputRejected)?;
        let session = self.session.as_ref().ok_or(SessionError::InputRejected)?;
        let receipt = session.submit_reviewed_ascii_text(
            &self.owner,
            &projection.witness,
            review.text,
            move || epoch.is_current(),
        )?;
        *self.text_pending.borrow_mut() = Some(receipt);
        // No notify, synthetic input, automatic send, or redraw while
        // awaiting the receipt. The strict GPUI epoch and prepaint will
        // revoke on dirtiness; the host must not hide/remove the review
        // or switch tabs and assume success.
        Ok(())
    }

    fn send(&mut self, event: ManualInput, window: &mut Window, cx: &mut Context<Self>) -> bool {
        #[cfg(feature = "reviewed-text-transport")]
        if self.text_pending.borrow().is_some() {
            self.revoke_text_scope();
            return false;
        }
        if !self.receipt_poll(window, cx) || self.pending.len() >= MAX_PENDING {
            return false;
        }
        let Some((p, _)) = self.current_projection(window, cx) else {
            return false;
        };
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        match session.submit_manual_witness(&self.owner, &p.witness, event) {
            Ok(receipt) => {
                self.pending.push(receipt);
                cx.stop_propagation();
                true
            }
            Err(SessionError::InputBusy | SessionError::InputRejected) => false,
            Err(_) => {
                self.request_close(window, cx);
                false
            }
        }
    }

    fn pointer_at(
        &self,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(u16, u16)> {
        let (p, viewport) = self.current_projection(window, cx)?;
        let (w, h) = p.witness.dimensions();
        viewport.pixel(pos, w, h)
    }

    fn modifier_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let actual = logical_modifiers(event.modifiers);
        if !self.physical_scope(window, cx) {
            if self.modifiers.tracked != 0 {
                self.request_close(window, cx);
            }
            self.modifiers.forget_neutral();
            return;
        }
        // CapsLock local and remote LED states are not synchronized.
        if event.capslock.on {
            self.modifiers.forget_neutral();
            if self.modifiers.tracked != 0 || self.key.is_some() {
                self.request_close(window, cx);
            }
            return;
        }
        match self.modifiers.plan(actual) {
            ModPlan::Ignore => {}
            ModPlan::Close => self.request_close(window, cx),
            ModPlan::Send { next, keysym, down } => {
                if self.send(ManualInput::Key { keysym, down }, window, cx) {
                    self.modifiers.admitted(next);
                } else {
                    self.modifiers.forget_neutral();
                    if self.modifiers.tracked != 0 || self.key.is_some() || self.button.is_some() {
                        self.request_close(window, cx);
                    }
                }
            }
        }
    }

    fn exact_modifiers(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let actual = logical_modifiers(window.modifiers());
        if !self.modifiers.matches(actual) {
            self.modifiers.forget_neutral();
            if self.modifiers.tracked != 0 || self.key.is_some() || self.button.is_some() {
                self.request_close(window, cx);
            }
            return false;
        }
        self.modifiers.observe_neutral(actual);
        true
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if modifier_key(&event.keystroke.key) || event.is_held {
            return; // aggregate ModifiersChangedEvent is the only mod source.
        }
        if !self.physical_scope(window, cx) || !self.exact_modifiers(window, cx) {
            return;
        }
        if event.prefer_character_input
            || window.capslock().on
            || logical_modifiers(event.keystroke.modifiers) != Some(self.modifiers.tracked)
        {
            if self.modifiers.tracked != 0 || self.key.is_some() {
                self.request_close(window, cx);
            }
            return;
        }
        if self.key.is_some() || self.button.is_some() {
            return;
        }
        let Some(keysym) = reviewed_keysym(
            &event.keystroke.key,
            event.keystroke.key_char.as_deref(),
            self.modifiers.tracked,
        ) else {
            // An altered character while remote modifiers are held could
            // mean AltGr/dead-key/IME; never retain a misleading chord.
            if self.modifiers.tracked != 0 {
                self.request_close(window, cx);
            }
            return;
        };
        if self.send(ManualInput::Key { keysym, down: true }, window, cx) {
            self.key = Some((key_identity(&event.keystroke.key), keysym));
        }
    }
    fn key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if modifier_key(&event.keystroke.key) {
            return;
        }
        let Some((key, keysym)) = self.key.take() else {
            return;
        };
        if key_identity(&event.keystroke.key) != key
            || !self.exact_modifiers(window, cx)
            || !self.send(
                ManualInput::Key {
                    keysym,
                    down: false,
                },
                window,
                cx,
            )
        {
            // Down may have reached remote. Never synthesize a release
            // across stale frames/owner or guess a different physical key.
            self.request_close(window, cx);
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.first_mouse || !self.focus.is_focused(window) {
            self.focus.focus(window, cx);
            self.modifiers.forget_neutral();
            self.modifiers
                .observe_neutral(logical_modifiers(window.modifiers()));
            self.paint.set(None);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if !self.exact_modifiers(window, cx) || self.key.is_some() || self.button.is_some() {
            return;
        }
        let Some(mask) = button_mask(event.button) else {
            return;
        };
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            return;
        };
        if self.send(
            ManualInput::Pointer {
                x,
                y,
                buttons: mask,
            },
            window,
            cx,
        ) {
            self.button = Some(event.button);
        }
    }
    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.exact_modifiers(window, cx) || self.key.is_some() {
            return;
        }
        let mask = match self.button {
            Some(button) if event.pressed_button == Some(button) => {
                button_mask(button).unwrap_or(0)
            }
            Some(_) => {
                self.request_close(window, cx);
                return;
            }
            None if event.pressed_button.is_none() => 0,
            None => return,
        };
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            return;
        };
        // A busy intermediate move is dropped, never queued or replayed.
        let _ = self.send(
            ManualInput::Pointer {
                x,
                y,
                buttons: mask,
            },
            window,
            cx,
        );
    }
    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(button) = self.button.take() else {
            return;
        };
        let sent = if button == event.button && self.exact_modifiers(window, cx) {
            self.pointer_at(event.position, window, cx)
                .is_some_and(|(x, y)| {
                    self.send(ManualInput::Pointer { x, y, buttons: 0 }, window, cx)
                })
        } else {
            false
        };
        if !sent {
            self.request_close(window, cx);
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.source != ScrollSource::Pointer
            || event.touch_phase != TouchPhase::Moved
            || event.modifiers.modified()
            || window.modifiers().modified()
            || self.modifiers.tracked != 0
            || self.key.is_some()
            || self.button.is_some()
        {
            return;
        }
        let Some(direction) = wheel_direction(event.delta) else {
            return;
        };
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            return;
        };
        // One received manual event -> one queued pulse (two wire messages
        // under the same absolute deadline). Busy pulses are dropped, not
        // accumulated or replayed.
        let _ = self.send(ManualInput::Wheel { x, y, direction }, window, cx);
    }

    /// Positive evidence only after the exact current authenticated worker
    /// frame was actually painted in the visible lane. Unlike manual input
    /// this does not require interactive scope or focus.
    fn authenticated_painted_frame(&self, window: &Window) -> bool {
        self.status == PaneStatus::Live
            && window.is_window_active()
            && !self.paint_failed.get()
            && self.paint_current(window).is_some_and(|(_, stamp)| {
                self.paint
                    .get()
                    .is_some_and(|receipt| self.host.accepts_paint(receipt, stamp))
            })
    }

    fn paint_current(&self, window: &Window) -> Option<(&Projected, FrameStamp)> {
        if !self.host.visible || !self.exact_window(window) || !window.visibility().is_visible() {
            return None;
        }
        let session = self.session.as_ref()?;
        let p = self.projection.as_ref()?;
        if !session.frame_witness_is_current(&self.owner, &p.witness) {
            return None;
        }
        Some((p, p.stamp()))
    }
}

impl Render for VncPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let prepaint = self.paint.clone();
        #[cfg(feature = "reviewed-text-transport")]
        let pending_text = self.text_pending.clone();
        let painted = self.paint.clone();
        let paint_failed = self.paint_failed.clone();
        let image = canvas(
            move |_bounds, _, _| {
                #[cfg(feature = "reviewed-text-transport")]
                if let Some(receipt) = pending_text.borrow().as_ref() {
                    receipt.revoke();
                }
                prepaint.set(None);
            },
            move |bounds, (), window, app| {
                // Actual paint phase, not render-time guessed layout.
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let (stamp, image, viewport, scope) = {
                    let pane = view.read(app);
                    let Some((p, stamp)) = pane.paint_current(window) else {
                        return;
                    };
                    let (w, h) = p.witness.dimensions();
                    let Some(viewport) = Viewport::fit(bounds, w, h) else {
                        return;
                    };
                    (stamp, Arc::clone(&p.image), viewport, pane.host.epoch)
                };
                if window
                    .paint_image(
                        bounds,
                        viewport.bounds(),
                        Corners::default(),
                        image,
                        0,
                        false,
                    )
                    .is_err()
                {
                    paint_failed.set(true);
                    return;
                }
                let pane = view.read(app);
                if pane.host.epoch == scope
                    && pane
                        .paint_current(window)
                        .is_some_and(|(_, now)| now == stamp)
                {
                    painted.set(Some(PaintReceipt {
                        scope,
                        stamp,
                        viewport,
                    }));
                }
            },
        )
        .size_full();
        let status=match self.status {
            PaneStatus::Live=>if self.projection.is_some(){"VNC · reviewed X509Vnc / Raw"}else{"VNC · waiting for first complete frame"},
            PaneStatus::Closing=>"VNC · closing…",
            PaneStatus::Closed(Ok(receipt)) if receipt.cleanup==nexaterm_vnc_session_adapter::session_adapter::SessionCleanup::Unconfirmed=>"VNC · closed; network cleanup unconfirmed",
            PaneStatus::Closed(Ok(_))=>"VNC · closed",
            PaneStatus::Closed(Err(_))=>"VNC · worker join failed",
        };
        div()
            .id(("native-vnc-pane", self.pane_id))
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(0x101216))
            .text_color(rgb(0xc4cad2))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifier_changed))
            .child(div().flex_none().h(px(24.)).px_2().child(status))
            .child(
                div()
                    .id(("native-vnc-image", self.pane_id))
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_scroll(cx.listener(Self::scroll))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Right, cx.listener(Self::mouse_up))
                    .child(image),
            )
    }
}

// Separate tab lane: never masquerade a framebuffer as SshView. Existing
// Workspace's terminal Tab invariants stay untouched until integration.
const MAX_TABS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VncTabId(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TabInsertError {
    Capacity,
    Exhausted,
    OwnerRetired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemovePolicy {
    ConfirmedCleanupOnly,
    /// Reserved for a current explicit user decision after displaying
    /// the unconfirmed cleanup/join failure receipt. Never default.
    ReviewedUnconfirmed,
}

struct TabEntry {
    id: VncTabId,
    pane: Entity<VncPane>,
}

/// Narrow integration-ready tab lane. Host retains this instead of
/// appending VNC to a terminal Tab whose panes/Files/splits are SshView.
#[derive(Default)]
pub struct VncTabLane {
    tabs: Vec<TabEntry>,
    next: u64,
    active: Option<VncTabId>,
}

impl VncTabLane {
    /// Check before opening/authenticating any new reviewed socket; this is
    /// a conservative preview cap, independent of terminal tab count.
    pub fn can_insert(&self) -> bool {
        self.tabs.len() < MAX_TABS && self.next < u64::MAX
    }
    pub fn active(&self) -> Option<VncTabId> {
        self.active
    }
    pub fn ids(&self) -> impl Iterator<Item = VncTabId> + '_ {
        self.tabs.iter().map(|tab| tab.id)
    }
    /// Accept exact already-started session+owner. Rejected objects are
    /// stopped and their worker join attempted independently; no false
    /// positive cleanup receipt is returned to the host.
    pub fn insert(
        &mut self,
        mut owner: SessionOwner,
        mut session: NativeSession,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<VncTabId, TabInsertError> {
        let failure = if self.tabs.len() >= MAX_TABS {
            Some(TabInsertError::Capacity)
        } else if self.next == u64::MAX {
            Some(TabInsertError::Exhausted)
        } else if !session.is_live_owner(&owner) {
            Some(TabInsertError::OwnerRetired)
        } else {
            None
        };
        if let Some(error) = failure {
            session.request_stop();
            owner.cancel_current();
            cx.background_executor()
                .spawn(async move {
                    let _ = session.join().await;
                })
                .detach();
            return Err(error);
        }
        // Checked above; IDs never recycle on close.
        self.next += 1;
        let id = VncTabId(self.next);
        let pane = cx.new(|cx| VncPane::new(owner, session, window, cx));
        self.tabs.push(TabEntry { id, pane });
        Ok(id)
    }
    /// Host performs explicit tab and manual interaction selection. All
    /// nonselected panes revoke manual scope BEFORE selected pane is armed.
    /// Merely rendering a hidden pane never enables its manual actions.
    pub fn activate(
        &mut self,
        id: VncTabId,
        manual_reviewed: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if !self.tabs.iter().any(|t| t.id == id) {
            return false;
        }
        for tab in &self.tabs {
            if tab.id != id {
                tab.pane
                    .update(cx, |pane, cx| pane.set_host_scope(false, false, window, cx));
            }
        }
        if let Some(tab) = self.tabs.iter().find(|t| t.id == id) {
            tab.pane.update(cx, |pane, cx| {
                pane.set_host_scope(true, manual_reviewed, window, cx)
            });
        }
        self.active = Some(id);
        true
    }
    /// Prepare an inert exact ASCII draft for display by an explicit host
    /// review action. It cannot open a dialog or touch either clipboard.
    #[cfg(feature = "reviewed-text-transport")]
    pub fn prepare_text_review(
        &self,
        id: VncTabId,
        text: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<VncTextReview, SessionError> {
        if self.active != Some(id) {
            return Err(SessionError::InputRejected);
        }
        let tab = self
            .tabs
            .iter()
            .find(|tab| tab.id == id)
            .ok_or(SessionError::InputRejected)?;
        tab.pane.update(cx, |pane, cx| {
            pane.prepare_text_review(id, text, window, cx)
        })
    }

    /// Consume only from an explicit, reviewed host action. No generic key
    /// or paste integration. The exact active pane is rechecked here and in
    /// the adapter before wire admission.
    #[cfg(feature = "reviewed-text-transport")]
    pub fn confirm_text_review(
        &self,
        review: VncTextReview,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<(), SessionError> {
        if self.active != Some(review.tab) {
            return Err(SessionError::InputRejected);
        }
        let tab = self
            .tabs
            .iter()
            .find(|tab| tab.id == review.tab)
            .ok_or(SessionError::InputRejected)?;
        tab.pane
            .update(cx, |pane, cx| pane.confirm_text_review(review, window, cx))
    }

    /// The terminal disposition belongs to this exact nonrecycled tab,
    /// even if hidden or closing. Never treat local completion as peer
    /// paste/execution or retry an unconfirmed receipt.
    #[cfg(feature = "reviewed-text-transport")]
    pub fn take_text_outcome(&self, id: VncTabId, cx: &mut App) -> Option<ReviewedTextOutcome> {
        self.tabs
            .iter()
            .find(|tab| tab.id == id)?
            .pane
            .update(cx, |pane, _| pane.text_outcome.take())
    }

    /// Host overlay/menu/profile-picker opened: visible image may remain,
    /// but input is revoked and no automatic re-arm occurs.
    pub fn disarm_active(&mut self, window: &mut Window, cx: &mut App) {
        if let Some(tab) = self.tabs.iter().find(|t| Some(t.id) == self.active) {
            tab.pane
                .update(cx, |pane, cx| pane.set_host_scope(true, false, window, cx));
        }
    }
    /// Host switches to an SSH/local/file tab; drop VNC input scope first.
    pub fn suspend(&mut self, window: &mut Window, cx: &mut App) {
        for tab in &self.tabs {
            tab.pane
                .update(cx, |pane, cx| pane.set_host_scope(false, false, window, cx));
        }
        self.active = None;
    }
    pub fn active_element(&self) -> Option<AnyElement> {
        self.tabs
            .iter()
            .find(|t| Some(t.id) == self.active)
            .map(|tab| tab.pane.clone().into_any_element())
    }
    /// Never infer a completed frame from lane insertion or Live status.
    /// The tab IDs never recycle, and the pane revalidates its owned worker
    /// generation, attempt, frame sequence and exact paint scope.
    pub fn has_authenticated_painted_frame(&self, id: VncTabId, window: &Window, cx: &App) -> bool {
        self.active == Some(id)
            && self
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .is_some_and(|tab| tab.pane.read(cx).authenticated_painted_frame(window))
    }

    pub fn status(&self, id: VncTabId, cx: &App) -> Option<PaneStatus> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|tab| tab.pane.read(cx).status())
    }
    pub fn request_close(&mut self, id: VncTabId, window: &mut Window, cx: &mut App) -> bool {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else {
            return false;
        };
        tab.pane
            .update(cx, |pane, cx| pane.request_close(window, cx));
        true
    }
    pub fn request_close_all(&mut self, window: &mut Window, cx: &mut App) {
        for tab in &self.tabs {
            tab.pane
                .update(cx, |pane, cx| pane.request_close(window, cx));
        }
    }
    /// Keep the exact closing tab until its completed worker receipt.
    /// Unconfirmed cleanup is not auto-removed or automatically replaced.
    pub fn remove_closed(&mut self, id: VncTabId, policy: RemovePolicy, cx: &App) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        #[cfg(feature = "reviewed-text-transport")]
        {
            let pane = self.tabs[index].pane.read(cx);
            if pane.text_pending.borrow().is_some() || pane.text_outcome.is_some() {
                // Host must collect the exact typed terminal result before
                // dropping its owning tab. No silent receipt discard.
                return false;
            }
        }
        if !allow_remove(self.tabs[index].pane.read(cx).status(), policy) {
            return false;
        }
        self.tabs.remove(index);
        if self.active == Some(id) {
            self.active = None;
        }
        true
    }
}

fn allow_remove(status: PaneStatus, policy: RemovePolicy) -> bool {
    let PaneStatus::Closed(result) = status else {
        return false;
    };
    match result {
        Ok(receipt)
            if receipt.cleanup
                != nexaterm_vnc_session_adapter::session_adapter::SessionCleanup::Unconfirmed =>
        {
            true
        }
        _ => policy == RemovePolicy::ReviewedUnconfirmed,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FrameStamp, HostScope, PaintReceipt, ProjectionError, Viewport, basic_keysym, button_mask,
        render_rgba,
    };
    use gpui_kit::{Bounds, ImageId, MouseButton, point, px, size};

    #[test]
    fn gpui_projection_is_bgra_not_miscolored_rgba_and_exactly_bounded() {
        let image = render_rgba(2, 1, vec![1, 2, 3, 255, 9, 8, 7, 255]).unwrap();
        assert_eq!(image.frame_count(), 1);
        assert_eq!(image.as_bytes(0), Some(&[3, 2, 1, 255, 7, 8, 9, 255][..]));
        assert!(matches!(
            render_rgba(2049, 1, vec![]),
            Err(ProjectionError::InvalidShape)
        ));
        assert!(matches!(
            render_rgba(2, 1, vec![0; 7]),
            Err(ProjectionError::InvalidShape)
        ));
        assert!(matches!(
            render_rgba(1, 1, vec![0; 5]),
            Err(ProjectionError::InvalidShape)
        ));
        assert!(matches!(
            render_rgba(1, 1, vec![1, 2, 3, 0]),
            Err(ProjectionError::InvalidAlpha)
        ));
    }

    #[test]
    fn actual_letterbox_maps_logical_pixels_without_edge_clamp() {
        let rect = Viewport::fit(
            Bounds {
                origin: point(px(10.), px(20.)),
                size: size(px(400.), px(400.)),
            },
            200,
            100,
        )
        .unwrap();
        assert_eq!(
            rect,
            Viewport {
                x: 10.,
                y: 120.,
                w: 400.,
                h: 200.
            }
        );
        assert_eq!(rect.pixel(point(px(10.), px(120.)), 200, 100), Some((0, 0)));
        assert_eq!(
            rect.pixel(point(px(409.), px(319.)), 200, 100),
            Some((199, 99))
        );
        for p in [
            point(px(10.), px(119.)),
            point(px(410.), px(200.)),
            point(px(0.), px(200.)),
            point(px(200.), px(320.)),
        ] {
            assert_eq!(rect.pixel(p, 200, 100), None);
        }
    }

    #[test]
    fn paint_scope_stale_owner_attempt_frame_and_a_b_a_never_rearm() {
        let mut scope = HostScope {
            epoch: 1,
            visible: true,
            manual: true,
        };
        let stamp = FrameStamp {
            generation: 7,
            attempt: 1,
            sequence: 3,
            image: ImageId(4),
        };
        let receipt = PaintReceipt {
            scope: 1,
            stamp,
            viewport: Viewport {
                x: 0.,
                y: 0.,
                w: 10.,
                h: 10.,
            },
        };
        assert!(scope.accepts(receipt, stamp));
        let view_only = HostScope {
            manual: false,
            ..scope
        };
        assert!(view_only.accepts_paint(receipt, stamp));
        assert!(!view_only.accepts(receipt, stamp));
        for other in [
            FrameStamp {
                generation: 8,
                ..stamp
            },
            FrameStamp {
                attempt: 2,
                ..stamp
            },
            FrameStamp {
                sequence: 4,
                ..stamp
            },
            FrameStamp {
                image: ImageId(5),
                ..stamp
            },
        ] {
            assert!(!scope.accepts(receipt, other));
            assert!(!view_only.accepts_paint(receipt, other));
        }
        assert!(scope.change(false, false));
        assert!(!scope.accepts_paint(receipt, stamp));
        assert!(scope.change(true, true));
        assert!(!scope.accepts(receipt, stamp));
        assert!(!scope.accepts_paint(receipt, stamp));
        scope.epoch = u64::MAX;
        assert!(!scope.change(true, true));
        assert!(!scope.visible && !scope.manual);
    }

    #[test]
    fn basic_manual_key_and_button_mapping_has_no_ime_or_chord_path() {
        assert_eq!(basic_keysym("a", Some("a")), Some(97));
        assert_eq!(basic_keysym("left", None), Some(0xff51));
        assert_eq!(basic_keysym("a", Some("あ")), None);
        assert_eq!(basic_keysym("ab", None), None);
        assert_eq!(basic_keysym("control", None), None);
        assert_eq!(button_mask(MouseButton::Left), Some(1));
        assert_eq!(button_mask(MouseButton::Middle), Some(2));
        assert_eq!(button_mask(MouseButton::Right), Some(4));
    }
    #[test]
    fn logical_modifier_transition_requires_fresh_neutral_and_exact_release() {
        use super::{ALT, CTRL, ModPlan, ModifierState, SHIFT, logical_modifiers};
        use gpui_kit::Modifiers;
        let mut state = ModifierState::default();
        // Held before pane focus: never synthesize an initial press.
        assert_eq!(state.plan(Some(CTRL)), ModPlan::Ignore);
        assert_eq!(state.plan(Some(0)), ModPlan::Ignore);
        assert_eq!(
            state.plan(Some(CTRL)),
            ModPlan::Send {
                next: CTRL,
                keysym: 0xffe3,
                down: true
            },
        );
        assert_eq!(state.tracked, 0); // admission not yet made
        state.admitted(CTRL);
        assert_eq!(
            state.plan(Some(CTRL | SHIFT)),
            ModPlan::Send {
                next: CTRL | SHIFT,
                keysym: 0xffe1,
                down: true
            },
        );
        state.admitted(CTRL | SHIFT);
        assert_eq!(
            state.plan(Some(SHIFT)),
            ModPlan::Send {
                next: SHIFT,
                keysym: 0xffe3,
                down: false
            },
        );
        state.admitted(SHIFT);
        assert_eq!(
            state.plan(Some(0)),
            ModPlan::Send {
                next: 0,
                keysym: 0xffe1,
                down: false
            },
        );
        state.admitted(0);
        assert_eq!(state.plan(Some(CTRL | ALT)), ModPlan::Ignore); // ambiguous transition
        assert_eq!(state.plan(Some(CTRL)), ModPlan::Ignore);
        assert_eq!(state.plan(Some(0)), ModPlan::Ignore);
        assert_eq!(
            state.plan(Some(ALT)),
            ModPlan::Send {
                next: ALT,
                keysym: 0xffe9,
                down: true
            }
        );
        state.admitted(ALT);
        assert_eq!(state.plan(None), ModPlan::Close);
        assert_eq!(state.plan(Some(0)), ModPlan::Close);
        // Aggregate platform/function modifier is deliberately unsupported.
        assert_eq!(
            logical_modifiers(Modifiers {
                platform: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            logical_modifiers(Modifiers {
                function: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            logical_modifiers(Modifiers {
                shift: true,
                control: true,
                ..Default::default()
            }),
            Some(SHIFT | CTRL)
        );
    }

    #[test]
    fn reviewed_chords_store_base_keysym_and_reject_ambiguous_characters() {
        use super::{ALT, CTRL, SHIFT, key_identity, modifier_key, reviewed_keysym};
        assert_eq!(reviewed_keysym("a", Some("A"), SHIFT), Some(97));
        assert_eq!(reviewed_keysym("a", Some("\u{1}"), CTRL), Some(97));
        assert_eq!(reviewed_keysym("a", None, CTRL | ALT), Some(97));
        assert_eq!(reviewed_keysym("A", Some("A"), SHIFT), Some(97));
        assert_eq!(key_identity("A"), key_identity("a"));
        assert_eq!(reviewed_keysym("f12", None, CTRL), Some(0xffc9));
        assert_eq!(reviewed_keysym("delete", None, CTRL | ALT), Some(0xffff));
        assert_eq!(reviewed_keysym("!", Some("!"), SHIFT), None);
        assert_eq!(reviewed_keysym("a", Some("ä"), ALT), None);
        assert_eq!(reviewed_keysym("a", Some("ab"), CTRL), None);
        assert!(modifier_key("platform"));
        assert!(!modifier_key("escape"));
    }

    #[test]
    fn discrete_wheel_direction_is_bounded_and_rejects_ambiguous_sources() {
        use super::{WheelDirection, wheel_direction};
        use gpui_kit::ScrollDelta;
        assert_eq!(
            wheel_direction(ScrollDelta::Lines(point(0., 3.))),
            Some(WheelDirection::Up)
        );
        assert_eq!(
            wheel_direction(ScrollDelta::Lines(point(0., -0.5))),
            Some(WheelDirection::Down)
        );
        assert_eq!(
            wheel_direction(ScrollDelta::Lines(point(7., 0.))),
            Some(WheelDirection::Left)
        );
        assert_eq!(
            wheel_direction(ScrollDelta::Lines(point(-7., 0.))),
            Some(WheelDirection::Right)
        );
        assert_eq!(wheel_direction(ScrollDelta::Lines(point(2., 2.))), None);
        assert_eq!(
            wheel_direction(ScrollDelta::Lines(point(f32::NAN, 0.))),
            None
        );
        assert_eq!(wheel_direction(ScrollDelta::Lines(point(0., 0.))), None);
        assert_eq!(
            wheel_direction(ScrollDelta::Pixels(point(px(0.), px(50.)))),
            None
        );
    }

    #[test]
    fn tab_close_requires_join_and_explicit_unconfirmed_policy() {
        use super::{PaneStatus, RemovePolicy, VncTabLane, allow_remove};
        use nexaterm_vnc_session_adapter::session_adapter::{
            SessionCleanup, SessionEnd, SessionError, SessionReceipt,
        };
        let lane = VncTabLane::default();
        assert!(lane.can_insert() && lane.active().is_none() && lane.ids().count() == 0);
        for policy in [
            RemovePolicy::ConfirmedCleanupOnly,
            RemovePolicy::ReviewedUnconfirmed,
        ] {
            assert!(!allow_remove(PaneStatus::Live, policy));
            assert!(!allow_remove(PaneStatus::Closing, policy));
        }
        let receipt = SessionReceipt {
            end: SessionEnd::Stopped,
            cleanup: SessionCleanup::Unconfirmed,
            completed_updates: 1,
            published_frames: 1,
            incremental_requests: 1,
        };
        assert!(!allow_remove(
            PaneStatus::Closed(Ok(receipt)),
            RemovePolicy::ConfirmedCleanupOnly
        ));
        assert!(allow_remove(
            PaneStatus::Closed(Ok(receipt)),
            RemovePolicy::ReviewedUnconfirmed
        ));
        assert!(allow_remove(
            PaneStatus::Closed(Ok(SessionReceipt {
                cleanup: SessionCleanup::Joined {
                    pixel_credit_after_close: Some(0)
                },
                ..receipt
            })),
            RemovePolicy::ConfirmedCleanupOnly
        ));
        assert!(!allow_remove(
            PaneStatus::Closed(Err(SessionError::WorkerJoinFailed)),
            RemovePolicy::ConfirmedCleanupOnly
        ));
    }
}
