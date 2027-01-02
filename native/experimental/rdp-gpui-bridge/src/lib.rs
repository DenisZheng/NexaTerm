//! Standalone GPUI desktop image/interaction bridge, not a terminal pane.
//! No dialer, saved credentials, production route, or automatic reconnect.
//! The host must wire exact active-tab/overlay lifecycle before enabling input.
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, Corners, Entity, EntityId, FocusHandle, ImageId,
    InteractiveElement, IntoElement, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    RenderImage, ScrollDelta, ScrollEvent, ScrollSource, Styled, Subscription, TouchPhase, Window,
    WindowId, canvas, component::WindowExt, div, point, px, rgb, size,
};
#[cfg(feature = "reviewed-logical-modifiers")]
use gpui_kit::{ClickEvent, InteractionOwnerWitness};
pub use rdp_first_frame_probe::session_adapter::{
    Access, CredentialReview, EndpointReview, FixtureRunner, ManualInput, NativeSession,
    RdpCredential, ReviewedEndpoint, SessionAttempt, SessionEnd, SessionError, SessionOwner,
};
#[cfg(feature = "reviewed-direct-dial")]
pub use rdp_first_frame_probe::session_adapter::{
    DirectEndpointReview, DirectRunner, DirectSessionAttempt, ReviewedDirectEndpoint,
};
use rdp_first_frame_probe::session_adapter::{
    FramePoll, FrameWitness, GuiSessionError, HorizontalWheelDirection, InputPoll, NavigationKey,
    VerticalWheelDirection,
};
#[cfg(feature = "reviewed-logical-modifiers")]
use rdp_first_frame_probe::session_adapter::{
    LogicalModifierLease, LogicalModifierTicket, ReviewedLogicalModifiers,
};
#[cfg(feature = "reviewed-logical-modifiers")]
use std::time::Instant;
use std::{cell::Cell, rc::Rc, sync::Arc, time::Duration};

const MAX_WIDTH: u16 = 1920;
const MAX_HEIGHT: u16 = 1080;
const POLL: Duration = Duration::from_millis(33);
const CLEANUP: Duration = Duration::from_secs(3);
const MAX_PENDING: usize = 1;
// Diagnostic only: bound the time a logical modifier can remain locally
// written/uncertain. Expiry closes, never guesses a release.
#[cfg(feature = "reviewed-logical-modifiers")]
const MODIFIER_DEADLINE: Duration = Duration::from_secs(8);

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
    fn accepts(self, receipt: PaintReceipt, stamp: FrameStamp) -> bool {
        self.visible && self.manual && receipt.scope == self.epoch && receipt.stamp == stamp
    }
}

/// Limited explicitly reviewed US nonextended Set-1 mapping from GPUI semantic
/// names. Not a general keyboard layout, IME, clipboard, extended, repeat or
/// chord path. Real hardware layout/scan-code verification remains required.
fn reviewed_us_scancode(key: &str, key_char: Option<&str>) -> Option<u8> {
    let special = match key {
        "escape" => 0x01,
        "backspace" => 0x0e,
        "tab" => 0x0f,
        "enter" | "return" => 0x1c,
        "space" => 0x39,
        _ => 0,
    };
    if special != 0 {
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
    if key_char.is_some_and(|ch| ch != key) || key.len() != 1 {
        return None;
    }
    for (row, base) in [
        ("1234567890", 0x02u8),
        ("qwertyuiop", 0x10),
        ("asdfghjkl", 0x1e),
        ("zxcvbnm", 0x2c),
    ] {
        if let Some(index) = row.find(key) {
            return base.checked_add(u8::try_from(index).ok()?);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReviewedKey {
    Basic(u8),
    Navigation(NavigationKey),
}
impl ReviewedKey {
    fn input(self, release: bool) -> ManualInput {
        match self {
            Self::Basic(code) => ManualInput::Key { code, release },
            Self::Navigation(key) => ManualInput::NavigationKey { key, release },
        }
    }
}

/// GPUI Windows reports immutable semantic names, not exact physical keypad
/// scan codes. Map only non-character navigation/function semantics to the
/// dedicated Set-1 keys. No IME text, F13+, modifier or special key sequences.
fn reviewed_key(key: &str, key_char: Option<&str>) -> Option<ReviewedKey> {
    if let Some(code) = reviewed_us_scancode(key, key_char) {
        return Some(ReviewedKey::Basic(code));
    }
    if key_char.is_some() {
        return None;
    }
    let key = match key {
        "left" => NavigationKey::Left,
        "right" => NavigationKey::Right,
        "up" => NavigationKey::Up,
        "down" => NavigationKey::Down,
        "home" => NavigationKey::Home,
        "end" => NavigationKey::End,
        "pageup" => NavigationKey::PageUp,
        "pagedown" => NavigationKey::PageDown,
        "insert" => NavigationKey::Insert,
        "delete" => NavigationKey::Delete,
        "f1" => NavigationKey::F1,
        "f2" => NavigationKey::F2,
        "f3" => NavigationKey::F3,
        "f4" => NavigationKey::F4,
        "f5" => NavigationKey::F5,
        "f6" => NavigationKey::F6,
        "f7" => NavigationKey::F7,
        "f8" => NavigationKey::F8,
        "f9" => NavigationKey::F9,
        "f10" => NavigationKey::F10,
        "f11" => NavigationKey::F11,
        "f12" => NavigationKey::F12,
        _ => return None,
    };
    Some(ReviewedKey::Navigation(key))
}

fn key_release_matches(
    held_name: &str,
    held: ReviewedKey,
    name: &str,
    key_char: Option<&str>,
    modified: bool,
) -> bool {
    !modified && held_name == name && reviewed_key(name, key_char) == Some(held)
}

/// One vertical pulse for a finite discrete pointer line event. No
/// mixed-axis, pixel/touch or momentum synthesis; platform
/// direction still needs real GUI acceptance.
fn vertical_wheel_direction(delta: ScrollDelta) -> Option<VerticalWheelDirection> {
    let ScrollDelta::Lines(delta) = delta else {
        return None;
    };
    if !delta.x.is_finite() || !delta.y.is_finite() || delta.x != 0. {
        return None;
    }
    match delta.y {
        y if y > 0. => Some(VerticalWheelDirection::Up),
        y if y < 0. => Some(VerticalWheelDirection::Down),
        _ => None,
    }
}

/// Accept only an exact unit horizontal line displacement. Never infer a
/// detent count from pixels, fractional, coalesced or diagonal displacement.
/// GPUI reports content displacement, opposite the horizontal wheel direction.
fn horizontal_wheel_direction(delta: ScrollDelta) -> Option<HorizontalWheelDirection> {
    let ScrollDelta::Lines(delta) = delta else {
        return None;
    };
    if !delta.x.is_finite() || !delta.y.is_finite() || delta.y != 0. {
        return None;
    }
    match delta.x {
        1. => Some(HorizontalWheelDirection::Left),
        -1. => Some(HorizontalWheelDirection::Right),
        _ => None,
    }
}

fn button_input(button: MouseButton, x: u16, y: u16, down: bool) -> Option<ManualInput> {
    match button {
        MouseButton::Left => Some(ManualInput::Left { x, y, down }),
        MouseButton::Right => Some(ManualInput::Right { x, y, down }),
        MouseButton::Middle => Some(ManualInput::Middle { x, y, down }),
        _ => None,
    }
}

fn release_matches(held: MouseButton, released: MouseButton, modified: bool) -> bool {
    held == released && !modified
}

/// Closing cannot be mistaken for a completed join; a failed/unconfirmed
/// receipt remains visible to the host and is not an automatic retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PaneStatus {
    Live,
    Closing,
    Closed(Result<SessionEnd, GuiSessionError>),
}

/// Only canonical logical-left Shift/Ctrl/Alt. No physical side detection,
/// modified key/chord dispatch, AltGr, Meta, IME or clipboard.
#[cfg(feature = "reviewed-logical-modifiers")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicalModifierChoice {
    Shift,
    Ctrl,
    Alt,
}
#[cfg(feature = "reviewed-logical-modifiers")]
impl LogicalModifierChoice {
    fn desired(self) -> ReviewedLogicalModifiers {
        ReviewedLogicalModifiers {
            shift: self == Self::Shift,
            ctrl: self == Self::Ctrl,
            alt: self == Self::Alt,
        }
    }
}
/// One explicit, separately reviewed action. A release must follow the
/// exact local-write receipt for that one held logical modifier.
#[cfg(feature = "reviewed-logical-modifiers")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicalModifierAction {
    Press(LogicalModifierChoice),
    Release(LogicalModifierChoice),
}
#[cfg(feature = "reviewed-logical-modifiers")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogicalModifierStatus {
    /// Session retired, closed, timed out or no longer owned; never neutral.
    Unavailable,
    /// No modifier lease in the current live diagnostic lane.
    Neutral,
    PressPending(LogicalModifierChoice),
    HeldLocally(LogicalModifierChoice),
    ReleasePending(LogicalModifierChoice),
}
#[cfg(feature = "reviewed-logical-modifiers")]
impl LogicalModifierStatus {
    fn admits(self, action: LogicalModifierAction) -> bool {
        match (self, action) {
            (Self::Neutral, LogicalModifierAction::Press(_)) => true,
            (Self::HeldLocally(held), LogicalModifierAction::Release(key)) => held == key,
            _ => false,
        }
    }
}
#[cfg(feature = "reviewed-logical-modifiers")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ModifierPollEffect {
    Wait,
    HoldLocally,
    NeutralAndDisarm,
    Close,
}
#[cfg(feature = "reviewed-logical-modifiers")]
fn modifier_poll_effect(status: LogicalModifierStatus, receipt: InputPoll) -> ModifierPollEffect {
    match (status, receipt) {
        (
            LogicalModifierStatus::PressPending(_) | LogicalModifierStatus::ReleasePending(_),
            InputPoll::Pending,
        ) => ModifierPollEffect::Wait,
        (LogicalModifierStatus::PressPending(_), InputPoll::WrittenLocally) => {
            ModifierPollEffect::HoldLocally
        }
        (LogicalModifierStatus::ReleasePending(_), InputPoll::WrittenLocally) => {
            ModifierPollEffect::NeutralAndDisarm
        }
        _ => ModifierPollEffect::Close,
    }
}
// A reviewed click must be an explicit left single-click down/up on a host
// control, not first/focus click, keyboard, touch or modified click. This is
// event-shape admission only; the host still proves its actual review action.
#[cfg(feature = "reviewed-logical-modifiers")]
fn reviewed_modifier_click(click: &ClickEvent) -> bool {
    matches!(click, ClickEvent::Mouse(mouse)
        if mouse.down.button == MouseButton::Left && mouse.up.button == MouseButton::Left
        && mouse.down.click_count == 1 && mouse.up.click_count == 1
        && !mouse.down.first_mouse
        && !mouse.down.modifiers.modified() && !mouse.up.modifiers.modified())
}

#[cfg(feature = "reviewed-logical-modifiers")]
#[derive(Clone, Copy, Debug, PartialEq)]
struct ModifierBinding {
    window: WindowId,
    pane: EntityId,
    paint: PaintReceipt,
    revision: u64,
}

/// Move-only, exact pane/frame/owner review. This is not itself authorization:
/// host must visibly present the action and revalidate its own ownership
/// before a distinct non-keyboard confirmation click. No queued target.
#[cfg(feature = "reviewed-logical-modifiers")]
pub struct LogicalModifierReview {
    binding: ModifierBinding,
    owner_scope: InteractionOwnerWitness,
    action: LogicalModifierAction,
    expires: Instant,
}
#[cfg(feature = "reviewed-logical-modifiers")]
impl LogicalModifierReview {
    pub fn action(&self) -> LogicalModifierAction {
        self.action
    }
}

#[cfg(feature = "reviewed-logical-modifiers")]
enum ModifierPhase {
    PressPending(LogicalModifierTicket),
    HeldLocally,
    ReleasePending(LogicalModifierTicket),
}
#[cfg(feature = "reviewed-logical-modifiers")]
struct ModifierLane {
    lease: LogicalModifierLease,
    owner_scope: InteractionOwnerWitness,
    binding: ModifierBinding,
    key: LogicalModifierChoice,
    phase: ModifierPhase,
    expires: Instant,
}
#[cfg(feature = "reviewed-logical-modifiers")]
enum SubmittedModifier {
    Press(ModifierLane),
    Release(LogicalModifierTicket),
}

pub struct RdpPane {
    owner: SessionOwner,
    session: Option<NativeSession>,
    host: HostScope,
    window_id: WindowId,
    pane_id: EntityId,
    focus: FocusHandle,
    projection: Option<Projected>,
    paint: Rc<Cell<Option<PaintReceipt>>>,
    paint_failed: Rc<Cell<bool>>,
    pending: Vec<u64>,
    key: Option<(String, ReviewedKey)>,
    button: Option<MouseButton>,
    #[cfg(feature = "reviewed-logical-modifiers")]
    modifier_lane: Option<ModifierLane>,
    #[cfg(feature = "reviewed-logical-modifiers")]
    modifier_revision: u64,
    status: PaneStatus,
    _hooks: Vec<Subscription>,
}

impl RdpPane {
    /// Host must move in the exact owner and session produced by the reviewed
    /// adapter. The host separately owns/runs the sealed runner future on a
    /// Tokio runtime; this constructor performs no network/credential action.
    /// Default is hidden and input disarmed.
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
            this.paint.set(None);
            if let Some(old) = this.projection.take() {
                cx.drop_image(old.image, None);
            }
            if let Some(mut session) = this.session.take() {
                session.request_stop();
                #[cfg(feature = "reviewed-logical-modifiers")]
                {
                    drop(this.modifier_lane.take());
                }
                this.owner.cancel_current();
                let deadline = cx.background_executor().timer(CLEANUP);
                cx.background_executor()
                    .spawn(async move {
                        let _ = session.join_bounded(deadline).await;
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
            key: None,
            button: None,
            #[cfg(feature = "reviewed-logical-modifiers")]
            modifier_lane: None,
            #[cfg(feature = "reviewed-logical-modifiers")]
            modifier_revision: 1,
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
        self.paint.set(None);
        if !self.host.change(visible, manual)
            || self.has_inflight()
            || self
                .session
                .as_ref()
                .is_some_and(|s| !s.revoke_manual(&self.owner))
        {
            self.request_close(window, cx);
            return;
        }
        cx.notify();
    }

    fn has_inflight(&self) -> bool {
        self.key.is_some()
            || self.button.is_some()
            || !self.pending.is_empty()
            || self.has_logical_modifier()
    }

    fn has_logical_modifier(&self) -> bool {
        #[cfg(feature = "reviewed-logical-modifiers")]
        {
            self.modifier_lane.is_some()
        }
        #[cfg(not(feature = "reviewed-logical-modifiers"))]
        {
            false
        }
    }

    fn revoke_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.paint.set(None);
        // Host must explicitly renew manual scope after blur/resize; no
        // automatic synthetic releases to a now-hidden or stale owner.
        if !self.host.change(self.host.visible, false)
            || self.has_inflight()
            || self
                .session
                .as_ref()
                .is_some_and(|s| !s.revoke_manual(&self.owner))
        {
            self.request_close(window, cx);
        } else {
            cx.notify();
        }
    }

    fn drop_projection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.paint.set(None);
        if let Some(old) = self.projection.take() {
            cx.drop_image(old.image, Some(window));
        }
    }

    /// Host should wait for PaneStatus::Closed before releasing this pane;
    /// worker receipt explicitly distinguishes unconfirmed network cleanup.
    pub fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        self.paint.set(None);
        self.host.manual = false;
        self.host.visible = false;
        self.pending.clear();
        self.key = None;
        self.button = None;
        session.request_stop();
        #[cfg(feature = "reviewed-logical-modifiers")]
        {
            drop(self.modifier_lane.take());
        }
        self.drop_projection(window, cx);
        self.status = PaneStatus::Closing;
        // Detached entity-weak join survives tab/window removal; if the view
        // no longer exists, actual receipt is not reported as confirmed UI.
        let deadline = cx.background_executor().timer(CLEANUP);
        cx.spawn(async move |weak, cx| {
            let result = session.join_bounded(deadline).await;
            let _ = weak.update(cx, |this, cx| {
                if matches!(this.status, PaneStatus::Closing) {
                    let result = if result.is_ok() && !session.release_joined(&mut this.owner) {
                        Err(GuiSessionError::ScopeUnconfirmed)
                    } else {
                        result
                    };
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

    fn receipt_poll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        #[cfg(feature = "reviewed-logical-modifiers")]
        if !self.poll_modifier_receipt(window, cx) {
            return false;
        }
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let mut i = 0;
        while i < self.pending.len() {
            match session.poll_input(&self.owner, self.pending[i]) {
                InputPoll::Pending => i += 1,
                InputPoll::WrittenLocally => {
                    self.pending.remove(i);
                }
                InputPoll::Unconfirmed => {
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

    fn send(&mut self, event: ManualInput, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.has_logical_modifier() {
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
        if !session.grant_manual_witness(&self.owner, &p.witness) {
            return false;
        }
        match session.submit_manual_witness(&self.owner, &p.witness, event) {
            Ok(receipt) => {
                self.pending.push(receipt);
                cx.stop_propagation();
                true
            }
            Err(GuiSessionError::InputBusy | GuiSessionError::InputRejected) => false,
            Err(_) => {
                self.request_close(window, cx);
                false
            }
        }
    }

    /// Query only the local adapter receipt state, never remote key state.
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn logical_modifier_status(&self) -> LogicalModifierStatus {
        if self.status != PaneStatus::Live
            || !self
                .session
                .as_ref()
                .is_some_and(|s| !s.worker_finished() && s.is_live_owner(&self.owner))
        {
            return LogicalModifierStatus::Unavailable;
        }
        let Some(lane) = self.modifier_lane.as_ref() else {
            return LogicalModifierStatus::Neutral;
        };
        if Instant::now() >= lane.expires {
            return LogicalModifierStatus::Unavailable;
        }
        match lane.phase {
            ModifierPhase::PressPending(_) => LogicalModifierStatus::PressPending(lane.key),
            ModifierPhase::HeldLocally => LogicalModifierStatus::HeldLocally(lane.key),
            ModifierPhase::ReleasePending(_) => LogicalModifierStatus::ReleasePending(lane.key),
        }
    }

    #[cfg(feature = "reviewed-logical-modifiers")]
    fn modifier_binding(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ModifierBinding> {
        if window.modifiers().modified()
            || self.key.is_some()
            || self.button.is_some()
            || !self.pending.is_empty()
        {
            return None;
        }
        let _ = self.current_projection(window, cx)?;
        Some(ModifierBinding {
            window: self.window_id,
            pane: self.pane_id,
            paint: self.paint.get()?,
            revision: self.modifier_revision,
        })
    }

    /// Prepare a one-action review while the exact pane is already focused,
    /// armed, and actually painted. Host should present it inline without
    /// changing owner/focus; a modal or stale frame invalidates this review.
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn review_logical_modifier(
        &self,
        action: LogicalModifierAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<LogicalModifierReview> {
        if !self.logical_modifier_status().admits(action) {
            return None;
        }
        let binding = self.modifier_binding(window, cx)?;
        if self.modifier_lane.as_ref().is_some_and(|lane| {
            !lane.owner_scope.is_current() || lane.binding.paint != binding.paint
        }) {
            return None;
        }
        Some(LogicalModifierReview {
            binding,
            owner_scope: window.interaction_owner_witness(cx)?,
            action,
            expires: Instant::now().checked_add(MODIFIER_DEADLINE)?,
        })
    }

    /// Apply one reviewed transition only from a separate explicit
    /// non-keyboard host confirmation click, after host ownership review.
    /// No physical modifier gesture or synthetic/replayed event inference.
    /// A locally written press is never followed by an automatic release.
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn confirm_logical_modifier(
        &mut self,
        review: LogicalModifierReview,
        click: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !reviewed_modifier_click(click)
            || review.binding.window != self.window_id
            || review.binding.pane != self.pane_id
            || review.binding.revision != self.modifier_revision
            || !self.logical_modifier_status().admits(review.action)
        {
            return false;
        }
        if Instant::now() >= review.expires
            || self.modifier_binding(window, cx) != Some(review.binding)
            || !review.owner_scope.is_current()
            || window.interaction_owner_witness(cx).is_none()
        {
            if self.has_logical_modifier() {
                self.request_close(window, cx);
            }
            return false;
        }
        let Some(next) = self.modifier_revision.checked_add(1) else {
            self.request_close(window, cx);
            return false;
        };
        let submitted = (|| -> Option<SubmittedModifier> {
            let (projection, _) = self.current_projection(window, cx)?;
            let session = self.session.as_ref()?;
            match review.action {
                LogicalModifierAction::Press(key) => {
                    let expires = Instant::now().checked_add(MODIFIER_DEADLINE)?;
                    if !session.grant_manual_witness(&self.owner, &projection.witness) {
                        return None;
                    }
                    let lease = session
                        .begin_logical_modifier_lease(&self.owner, &projection.witness)
                        .ok()?;
                    let ticket = session
                        .submit_logical_modifier(
                            &self.owner,
                            &projection.witness,
                            &lease,
                            key.desired(),
                        )
                        .ok()??;
                    Some(SubmittedModifier::Press(ModifierLane {
                        lease,
                        owner_scope: review.owner_scope,
                        binding: review.binding,
                        key,
                        phase: ModifierPhase::PressPending(ticket),
                        expires,
                    }))
                }
                LogicalModifierAction::Release(_) => {
                    let lane = self.modifier_lane.as_ref()?;
                    if Instant::now() >= lane.expires
                        || !lane.owner_scope.is_current()
                        || lane.binding.paint != review.binding.paint
                    {
                        return None;
                    }
                    let ticket = session
                        .submit_logical_modifier(
                            &self.owner,
                            &projection.witness,
                            &lane.lease,
                            ReviewedLogicalModifiers::default(),
                        )
                        .ok()??;
                    Some(SubmittedModifier::Release(ticket))
                }
            }
        })();
        let Some(submitted) = submitted else {
            self.request_close(window, cx);
            return false;
        };
        self.modifier_revision = next;
        match submitted {
            SubmittedModifier::Press(lane) => self.modifier_lane = Some(lane),
            SubmittedModifier::Release(ticket) => {
                // Keep the exact original lease through its release receipt.
                let Some(lane) = self.modifier_lane.as_mut() else {
                    self.request_close(window, cx);
                    return false;
                };
                lane.phase = ModifierPhase::ReleasePending(ticket);
            }
        }
        cx.stop_propagation();
        cx.notify();
        true
    }

    /// The caller can abandon the diagnostic lane only by closing its
    /// owning session. No synthetic release, automatic replay or rearm.
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn cancel_logical_modifier(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.modifier_lane.is_none() {
            return false;
        }
        self.request_close(window, cx);
        true
    }

    #[cfg(feature = "reviewed-logical-modifiers")]
    fn poll_modifier_receipt(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(lane) = self.modifier_lane.as_ref() else {
            return true;
        };
        // During a local receipt poll there is no dispatch. Repaint may
        // temporarily clear a paint receipt; a fresh exact paint is required
        // again for the next reviewed release. Owner/frame loss is terminal.
        let current = Instant::now() < lane.expires
            && !window.modifiers().modified()
            && self.physical_scope(window, cx)
            && lane.owner_scope.is_current()
            && self.host.epoch == lane.binding.paint.scope
            && self.key.is_none()
            && self.button.is_none()
            && self.pending.is_empty()
            && self
                .projection
                .as_ref()
                .zip(self.session.as_ref())
                .is_some_and(|(projection, session)| {
                    projection.stamp() == lane.binding.paint.stamp
                        && session.frame_witness_is_current(&self.owner, &projection.witness)
                });
        if !current {
            self.request_close(window, cx);
            return false;
        }
        let session = self.session.as_ref().unwrap();
        let (ticket, status) = match &lane.phase {
            ModifierPhase::PressPending(ticket) => {
                (ticket, LogicalModifierStatus::PressPending(lane.key))
            }
            ModifierPhase::ReleasePending(ticket) => {
                (ticket, LogicalModifierStatus::ReleasePending(lane.key))
            }
            ModifierPhase::HeldLocally => return true,
        };
        let receipt = session.poll_logical_modifier(&self.owner, &lane.lease, ticket);
        match modifier_poll_effect(status, receipt) {
            ModifierPollEffect::Wait => true,
            ModifierPollEffect::Close => {
                self.request_close(window, cx);
                false
            }
            ModifierPollEffect::HoldLocally => {
                self.modifier_lane.as_mut().unwrap().phase = ModifierPhase::HeldLocally;
                cx.notify();
                true
            }
            ModifierPollEffect::NeutralAndDisarm => {
                // Neutral local receipt is not remote delivery. Drop the
                // exact neutral lease, revoke manual grant and require
                // explicit host rearm before ANY further input.
                drop(self.modifier_lane.take());
                self.paint.set(None);
                if !self.host.change(self.host.visible, false)
                    || !self
                        .session
                        .as_ref()
                        .is_some_and(|s| s.revoke_manual(&self.owner))
                {
                    self.request_close(window, cx);
                    return false;
                }
                cx.notify();
                true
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

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_logical_modifier() {
            cx.stop_propagation();
            self.request_close(window, cx);
            return;
        }
        let modified = event.keystroke.modifiers.modified() || window.modifiers().modified();
        let name = &event.keystroke.key;
        let key_char = event.keystroke.key_char.as_deref();
        if let Some((held_name, held)) = &self.key {
            // Ignore only the matching held repeat. A second ambiguous down
            // must never be interpreted as a chord or change held identity.
            if !event.is_held
                || event.prefer_character_input
                || !key_release_matches(held_name, *held, name, key_char, modified)
            {
                self.request_close(window, cx);
            }
            return;
        }
        if event.is_held || event.prefer_character_input || modified || self.button.is_some() {
            return;
        }
        let Some(key) = reviewed_key(name, key_char) else {
            return;
        };
        if self.send(key.input(false), window, cx) {
            self.key = Some((name.clone(), key));
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_logical_modifier() {
            cx.stop_propagation();
            self.request_close(window, cx);
            return;
        }
        let Some((name, held)) = self.key.take() else {
            return;
        };
        if !key_release_matches(
            &name,
            held,
            &event.keystroke.key,
            event.keystroke.key_char.as_deref(),
            event.keystroke.modifiers.modified() || window.modifiers().modified(),
        ) || !self.send(held.input(true), window, cx)
        {
            // A remote may have accepted the down; never replay/emit a
            // synthetic up to another frame or owner. Terminate explicitly.
            self.request_close(window, cx);
        }
    }

    fn modifiers_changed(
        &mut self,
        _: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Windows GPUI reports aggregate modifier state rather than exact
        // left/right make/break. Never emit a modifier or guessed release.
        // If a remote key/button or pending receipt may exist, close instead
        // of deriving a chord from the ambiguous local transition.
        if self.has_inflight() {
            self.request_close(window, cx);
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.button.is_some() {
            // A second/ambiguous down must not alter the held remote button.
            self.request_close(window, cx);
            return;
        }
        if event.first_mouse || !self.focus.is_focused(window) {
            self.focus.focus(window, cx);
            self.paint.set(None);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if event.modifiers.modified() || window.modifiers().modified() || self.key.is_some() {
            return;
        }
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            return;
        };
        let Some(input) = button_input(event.button, x, y, true) else {
            return;
        };
        if self.send(input, window, cx) {
            self.button = Some(event.button);
        }
    }
    fn mouse_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.modifiers.modified() || window.modifiers().modified() || self.key.is_some() {
            if self.button.is_some() {
                self.request_close(window, cx);
            }
            return;
        }
        match self.button {
            Some(button) if event.pressed_button == Some(button) => {}
            Some(_) => {
                self.request_close(window, cx);
                return;
            }
            None if event.pressed_button.is_none() => {}
            None => return,
        }
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            if self.button.is_some() {
                self.request_close(window, cx);
            }
            return;
        };
        let _ = self.send(ManualInput::Move { x, y }, window, cx);
    }
    fn mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(button) = self.button.take() else {
            return;
        };
        let sent = if release_matches(
            button,
            event.button,
            event.modifiers.modified() || window.modifiers().modified(),
        ) {
            self.pointer_at(event.position, window, cx)
                .and_then(|(x, y)| button_input(button, x, y, false))
                .is_some_and(|input| self.send(input, window, cx))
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
            || self.key.is_some()
            || self.button.is_some()
        {
            return;
        }
        let vertical = vertical_wheel_direction(event.delta);
        let horizontal = horizontal_wheel_direction(event.delta);
        if vertical.is_none() && horizontal.is_none() {
            return;
        }
        let Some((x, y)) = self.pointer_at(event.position, window, cx) else {
            return;
        };
        let input = if let Some(direction) = vertical {
            ManualInput::VerticalWheel { x, y, direction }
        } else if let Some(direction) = horizontal {
            ManualInput::HorizontalWheel { x, y, direction }
        } else {
            return;
        };
        // Exactly one event through the same fresh painted owner witness;
        // busy detents are dropped, never accumulated or replayed.
        let _ = self.send(input, window, cx);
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

impl Render for RdpPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let prepaint = self.paint.clone();
        let painted = self.paint.clone();
        let paint_failed = self.paint_failed.clone();
        let image = canvas(
            move |_bounds, _, _| {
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
        let status = match self.status {
            PaneStatus::Live => {
                if self.projection.is_some() {
                    "RDP · reviewed NLA / strict bitmap"
                } else {
                    "RDP · waiting for first complete frame"
                }
            }
            PaneStatus::Closing => "RDP · closing…",
            PaneStatus::Closed(Ok(_)) => "RDP · closed",
            PaneStatus::Closed(Err(_)) => "RDP · attempt cleanup unconfirmed",
        };
        div()
            .id(("native-rdp-pane", self.pane_id))
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(rgb(0x101216))
            .text_color(rgb(0xc4cad2))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .child(div().flex_none().h(px(24.)).px_2().child(status))
            .child(
                div()
                    .id(("native-rdp-image", self.pane_id))
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_scroll(cx.listener(Self::scroll))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Right, cx.listener(Self::mouse_up))
                    .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::mouse_up))
                    .child(image),
            )
    }
}

// Separate tab lane: never masquerade a framebuffer as SshView. Existing
// Workspace's terminal Tab invariants stay untouched until integration.
const MAX_TABS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RdpTabId(u64);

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
    id: RdpTabId,
    pane: Entity<RdpPane>,
}

/// Narrow integration-ready tab lane. Host retains this instead of
/// appending RDP to a terminal Tab whose panes/Files/splits are SshView.
#[derive(Default)]
pub struct RdpTabLane {
    tabs: Vec<TabEntry>,
    next: u64,
    active: Option<RdpTabId>,
}

impl RdpTabLane {
    /// Check before opening/authenticating any new reviewed socket; this is
    /// a conservative preview cap, independent of terminal tab count.
    pub fn can_insert(&self) -> bool {
        self.tabs.len() < MAX_TABS && self.next < u64::MAX
    }
    pub fn active(&self) -> Option<RdpTabId> {
        self.active
    }
    pub fn ids(&self) -> impl Iterator<Item = RdpTabId> + '_ {
        self.tabs.iter().map(|tab| tab.id)
    }
    /// Accept exact already-started session+owner. Rejected objects are
    /// stopped and their worker join attempted independently; no false
    /// positive cleanup receipt is returned to the host.
    pub fn insert(
        &mut self,
        owner: SessionOwner,
        mut session: NativeSession,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<RdpTabId, TabInsertError> {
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
            let deadline = cx.background_executor().timer(CLEANUP);
            cx.background_executor()
                .spawn(async move {
                    let _ = session.join_bounded(deadline).await;
                })
                .detach();
            return Err(error);
        }
        // Checked above; IDs never recycle on close.
        self.next += 1;
        let id = RdpTabId(self.next);
        let pane = cx.new(|cx| RdpPane::new(owner, session, window, cx));
        self.tabs.push(TabEntry { id, pane });
        Ok(id)
    }
    /// Host performs explicit tab and manual interaction selection. All
    /// nonselected panes revoke manual scope BEFORE selected pane is armed.
    /// Merely rendering a hidden pane never enables its manual actions.
    pub fn activate(
        &mut self,
        id: RdpTabId,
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
    /// Host overlay/menu/profile-picker opened: visible image may remain,
    /// but input is revoked and no automatic re-arm occurs.
    pub fn disarm_active(&mut self, window: &mut Window, cx: &mut App) {
        if let Some(tab) = self.tabs.iter().find(|t| Some(t.id) == self.active) {
            tab.pane
                .update(cx, |pane, cx| pane.set_host_scope(true, false, window, cx));
        }
    }
    /// Host switches to an SSH/local/file tab; drop RDP input scope first.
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
    /// Experimental host hooks only; callers must render the explicit
    /// reviewed action and confirm on the same active pane/host scope.
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn logical_modifier_status(&self, id: RdpTabId, cx: &App) -> Option<LogicalModifierStatus> {
        if self.active != Some(id) {
            return None;
        }
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| tab.pane.read(cx).logical_modifier_status())
    }
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn review_logical_modifier(
        &self,
        id: RdpTabId,
        action: LogicalModifierAction,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<LogicalModifierReview> {
        if self.active != Some(id) {
            return None;
        }
        let tab = self.tabs.iter().find(|tab| tab.id == id)?;
        tab.pane.update(cx, |pane, cx| {
            pane.review_logical_modifier(action, window, cx)
        })
    }
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn confirm_logical_modifier(
        &self,
        id: RdpTabId,
        review: LogicalModifierReview,
        click: &ClickEvent,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.active != Some(id) {
            return false;
        }
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(|tab| {
                tab.pane.update(cx, |pane, cx| {
                    pane.confirm_logical_modifier(review, click, window, cx)
                })
            })
    }
    #[cfg(feature = "reviewed-logical-modifiers")]
    pub fn cancel_logical_modifier(&self, id: RdpTabId, window: &mut Window, cx: &mut App) -> bool {
        if self.active != Some(id) {
            return false;
        }
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .is_some_and(|tab| {
                tab.pane
                    .update(cx, |pane, cx| pane.cancel_logical_modifier(window, cx))
            })
    }

    pub fn status(&self, id: RdpTabId, cx: &App) -> Option<PaneStatus> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|tab| tab.pane.read(cx).status())
    }
    pub fn request_close(&mut self, id: RdpTabId, window: &mut Window, cx: &mut App) -> bool {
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
    pub fn remove_closed(&mut self, id: RdpTabId, policy: RemovePolicy, cx: &App) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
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
    result.is_ok() || policy == RemovePolicy::ReviewedUnconfirmed
}

#[cfg(test)]
mod tests {
    use super::{
        FrameStamp, HostScope, PaintReceipt, ProjectionError, Viewport, render_rgba,
        reviewed_us_scancode,
    };
    use gpui_kit::{Bounds, ImageId, point, px, size};

    #[test]
    fn gpui_projection_is_bgra_not_miscolored_rgba_and_exactly_bounded() {
        let image = render_rgba(2, 1, vec![1, 2, 3, 255, 9, 8, 7, 255]).unwrap();
        assert_eq!(image.frame_count(), 1);
        assert_eq!(image.as_bytes(0), Some(&[3, 2, 1, 255, 7, 8, 9, 255][..]));
        assert!(matches!(
            render_rgba(1921, 1, vec![]),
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
        for other in [
            FrameStamp {
                generation: 8,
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
        }
        assert!(scope.change(false, false));
        assert!(scope.change(true, true));
        assert!(!scope.accepts(receipt, stamp));
        scope.epoch = u64::MAX;
        assert!(!scope.change(true, true));
        assert!(!scope.visible && !scope.manual);
    }

    #[test]
    fn basic_manual_key_and_button_mapping_has_no_ime_or_chord_path() {
        assert_eq!(reviewed_us_scancode("a", Some("a")), Some(0x1e));
        assert_eq!(reviewed_us_scancode("left", None), None);
        assert_eq!(reviewed_us_scancode("a", Some("あ")), None);
        assert_eq!(reviewed_us_scancode("ab", None), None);
        assert_eq!(reviewed_us_scancode("control", None), None);
        assert_eq!(reviewed_us_scancode("enter", None), Some(0x1c));
        assert_eq!(reviewed_us_scancode("A", Some("A")), None);
    }
    #[test]
    fn tab_close_requires_join_and_explicit_unconfirmed_policy() {
        use super::{PaneStatus, RdpTabLane, RemovePolicy, allow_remove};
        use rdp_first_frame_probe::session_adapter::{GuiSessionError, SessionEnd};
        let lane = RdpTabLane::default();
        assert!(lane.can_insert() && lane.active().is_none() && lane.ids().count() == 0);
        for policy in [
            RemovePolicy::ConfirmedCleanupOnly,
            RemovePolicy::ReviewedUnconfirmed,
        ] {
            assert!(!allow_remove(PaneStatus::Live, policy));
            assert!(!allow_remove(PaneStatus::Closing, policy));
        }
        assert!(allow_remove(
            PaneStatus::Closed(Ok(SessionEnd::Stopped)),
            RemovePolicy::ConfirmedCleanupOnly
        ));
        assert!(!allow_remove(
            PaneStatus::Closed(Err(GuiSessionError::ScopeUnconfirmed)),
            RemovePolicy::ConfirmedCleanupOnly
        ));
        assert!(allow_remove(
            PaneStatus::Closed(Err(GuiSessionError::ScopeUnconfirmed)),
            RemovePolicy::ReviewedUnconfirmed
        ));
    }
}

#[cfg(test)]
mod pointer_gate_tests {
    use super::*;

    #[test]
    fn discrete_vertical_wheel_rejects_ambiguous_path() {
        assert_eq!(
            vertical_wheel_direction(ScrollDelta::Lines(point(0., 3.))),
            Some(VerticalWheelDirection::Up)
        );
        assert_eq!(
            vertical_wheel_direction(ScrollDelta::Lines(point(0., -0.5))),
            Some(VerticalWheelDirection::Down)
        );
        for delta in [
            ScrollDelta::Lines(point(2., 0.)),
            ScrollDelta::Lines(point(2., 2.)),
            ScrollDelta::Lines(point(0., 0.)),
            ScrollDelta::Lines(point(0., f32::NAN)),
            ScrollDelta::Lines(point(f32::INFINITY, 1.)),
            ScrollDelta::Pixels(point(px(0.), px(50.))),
        ] {
            assert_eq!(vertical_wheel_direction(delta), None);
        }
    }

    #[test]
    fn discrete_horizontal_wheel_rejects_ambiguous_path() {
        assert_eq!(
            horizontal_wheel_direction(ScrollDelta::Lines(point(1., 0.))),
            Some(HorizontalWheelDirection::Left)
        );
        assert_eq!(
            horizontal_wheel_direction(ScrollDelta::Lines(point(-1., 0.))),
            Some(HorizontalWheelDirection::Right)
        );
        for delta in [
            ScrollDelta::Lines(point(2., 0.)),
            ScrollDelta::Lines(point(0.5, 0.)),
            ScrollDelta::Lines(point(1., 1.)),
            ScrollDelta::Lines(point(0., 0.)),
            ScrollDelta::Lines(point(0., 1.)),
            ScrollDelta::Lines(point(f32::NAN, 0.)),
            ScrollDelta::Lines(point(1., f32::INFINITY)),
            ScrollDelta::Pixels(point(px(1.), px(0.))),
        ] {
            assert_eq!(horizontal_wheel_direction(delta), None);
        }
    }

    #[test]
    fn button_release_requires_exact_held_button_and_neutral_modifiers() {
        for held in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            assert!(button_input(held, 1, 2, true).is_some());
            for actual in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
                assert_eq!(release_matches(held, actual, false), held == actual);
                assert!(!release_matches(held, actual, true));
            }
        }
    }
}

#[cfg(test)]
mod navigation_gate_tests {
    use super::*;

    #[test]
    fn semantic_navigation_and_functions_never_admit_character_or_modifier_paths() {
        for (name, expected) in [
            ("left", NavigationKey::Left),
            ("right", NavigationKey::Right),
            ("up", NavigationKey::Up),
            ("down", NavigationKey::Down),
            ("home", NavigationKey::Home),
            ("end", NavigationKey::End),
            ("pageup", NavigationKey::PageUp),
            ("pagedown", NavigationKey::PageDown),
            ("insert", NavigationKey::Insert),
            ("delete", NavigationKey::Delete),
            ("f1", NavigationKey::F1),
            ("f2", NavigationKey::F2),
            ("f3", NavigationKey::F3),
            ("f4", NavigationKey::F4),
            ("f5", NavigationKey::F5),
            ("f6", NavigationKey::F6),
            ("f7", NavigationKey::F7),
            ("f8", NavigationKey::F8),
            ("f9", NavigationKey::F9),
            ("f10", NavigationKey::F10),
            ("f11", NavigationKey::F11),
            ("f12", NavigationKey::F12),
        ] {
            let held = ReviewedKey::Navigation(expected);
            assert_eq!(reviewed_key(name, None), Some(held));
            assert_eq!(reviewed_key(name, Some("a")), None);
            assert_eq!(reviewed_key(name, Some("")), None);
            assert!(key_release_matches(name, held, name, None, false));
            assert!(!key_release_matches(name, held, name, None, true));
            assert!(!key_release_matches(name, held, "a", None, false));
            assert!(!key_release_matches(name, held, name, Some("a"), false));
        }
        for name in [
            "shift",
            "control",
            "alt",
            "super",
            "meta",
            "capslock",
            "numlock",
            "pause",
            "printscreen",
            "menu",
            "back",
            "f13",
            "numpad1",
            "F1",
        ] {
            assert_eq!(reviewed_key(name, None), None);
        }
        assert_eq!(reviewed_key("a", Some("a")), Some(ReviewedKey::Basic(0x1e)));
        assert!(!key_release_matches(
            "a",
            ReviewedKey::Basic(0x1e),
            "a",
            Some("A"),
            false
        ));
    }
}

#[cfg(test)]
mod logical_modifier_model;

#[cfg(all(test, feature = "reviewed-logical-modifiers"))]
mod modifier_bridge_gate_tests {
    use super::*;
    use gpui_kit::MouseClickEvent;

    #[test]
    fn one_explicit_press_then_only_matching_local_receipted_release() {
        use LogicalModifierAction::{Press, Release};
        use LogicalModifierChoice::{Alt, Ctrl, Shift};
        use LogicalModifierStatus::{
            HeldLocally, Neutral, PressPending, ReleasePending, Unavailable,
        };
        for key in [Shift, Ctrl, Alt] {
            let desired = key.desired();
            assert_eq!(
                u8::from(desired.shift) + u8::from(desired.ctrl) + u8::from(desired.alt),
                1
            );
            assert!(Neutral.admits(Press(key)));
            assert!(!Neutral.admits(Release(key)));
            assert!(!PressPending(key).admits(Release(key)));
            assert!(!ReleasePending(key).admits(Press(key)));
            assert!(!HeldLocally(key).admits(Press(key)));
            assert!(HeldLocally(key).admits(Release(key)));
            assert!(!Unavailable.admits(Press(key)));
            assert!(!Unavailable.admits(Release(key)));
            for other in [Shift, Ctrl, Alt] {
                assert_eq!(HeldLocally(key).admits(Release(other)), key == other);
            }
        }
    }

    #[test]
    fn receipt_effect_never_autoreleases_or_claims_unknown_neutral() {
        use LogicalModifierChoice::Shift;
        use LogicalModifierStatus::{
            HeldLocally, Neutral, PressPending, ReleasePending, Unavailable,
        };
        for status in [PressPending(Shift), ReleasePending(Shift)] {
            assert_eq!(
                modifier_poll_effect(status, InputPoll::Pending),
                ModifierPollEffect::Wait
            );
            assert_eq!(
                modifier_poll_effect(status, InputPoll::Unconfirmed),
                ModifierPollEffect::Close
            );
        }
        assert_eq!(
            modifier_poll_effect(PressPending(Shift), InputPoll::WrittenLocally),
            ModifierPollEffect::HoldLocally
        );
        assert_eq!(
            modifier_poll_effect(ReleasePending(Shift), InputPoll::WrittenLocally),
            ModifierPollEffect::NeutralAndDisarm
        );
        for status in [Neutral, HeldLocally(Shift), Unavailable] {
            assert_eq!(
                modifier_poll_effect(status, InputPoll::WrittenLocally),
                ModifierPollEffect::Close
            );
        }
    }

    #[test]
    fn exact_review_binding_rejects_owner_frame_layout_revision_and_epoch_change() {
        let binding = ModifierBinding {
            window: WindowId::from(17),
            pane: EntityId::from(29),
            paint: PaintReceipt {
                scope: 7,
                stamp: FrameStamp {
                    generation: 9,
                    sequence: 13,
                    image: ImageId(19),
                },
                viewport: Viewport {
                    x: 0.,
                    y: 0.,
                    w: 100.,
                    h: 100.,
                },
            },
            revision: 11,
        };
        assert_eq!(binding, binding);
        assert_ne!(
            binding,
            ModifierBinding {
                window: WindowId::from(18),
                ..binding
            }
        );
        assert_ne!(
            binding,
            ModifierBinding {
                pane: EntityId::from(30),
                ..binding
            }
        );
        assert_ne!(
            binding,
            ModifierBinding {
                revision: 12,
                ..binding
            }
        );
        for paint in [
            PaintReceipt {
                scope: 8,
                ..binding.paint
            },
            PaintReceipt {
                stamp: FrameStamp {
                    generation: 10,
                    ..binding.paint.stamp
                },
                ..binding.paint
            },
            PaintReceipt {
                stamp: FrameStamp {
                    sequence: 14,
                    ..binding.paint.stamp
                },
                ..binding.paint
            },
            PaintReceipt {
                stamp: FrameStamp {
                    image: ImageId(20),
                    ..binding.paint.stamp
                },
                ..binding.paint
            },
            PaintReceipt {
                viewport: Viewport {
                    w: 101.,
                    ..binding.paint.viewport
                },
                ..binding.paint
            },
        ] {
            assert_ne!(binding, ModifierBinding { paint, ..binding });
        }
    }

    #[test]
    fn explicit_confirm_click_shape_does_not_admit_focus_or_modified_or_repeat() {
        let mut mouse = MouseClickEvent::default();
        mouse.down.button = MouseButton::Left;
        mouse.up.button = MouseButton::Left;
        mouse.down.click_count = 1;
        mouse.up.click_count = 1;
        mouse.down.first_mouse = false;
        assert!(reviewed_modifier_click(&ClickEvent::Mouse(mouse.clone())));
        assert!(!reviewed_modifier_click(&ClickEvent::default()));
        mouse.down.first_mouse = true;
        assert!(!reviewed_modifier_click(&ClickEvent::Mouse(mouse.clone())));
        mouse.down.first_mouse = false;
        mouse.down.modifiers.shift = true;
        assert!(!reviewed_modifier_click(&ClickEvent::Mouse(mouse.clone())));
        mouse.down.modifiers.shift = false;
        mouse.up.click_count = 2;
        assert!(!reviewed_modifier_click(&ClickEvent::Mouse(mouse.clone())));
        mouse.up.click_count = 1;
        mouse.up.button = MouseButton::Right;
        assert!(!reviewed_modifier_click(&ClickEvent::Mouse(mouse)));
    }
}
