//! Opt-in native RDP workspace lane. Separate from terminal/profile/SSH
//! panes. No saved credentials or automatic connections / restoration.
use super::*;
use crate::localization::{UiMessage, active, tr};
use gpui_kit::component::input::{Input, InputEvent};
use nexaterm_rdp_gpui_bridge::{
    Access, CredentialReview, DirectEndpointReview, NativeSession, PaneStatus, RdpCredential,
    RdpTabId, RdpTabLane, RemovePolicy, SessionError, SessionOwner,
};
use rdp_first_frame_probe::session_adapter::{Mode, Route};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use session_core::profiles::protocol_templates::{
    PreparedProtocolTemplate, ProtocolDraft, ProtocolKind, ProtocolStore, ProtocolTemplate,
    StrictDesktopUsageEvidence, StrictDesktopUsageTicket, StrictRdpAccess, StrictRdpDraft,
    StrictRdpResolution,
};
use session_core::profiles::ui_preferences::Locale;
use std::thread::JoinHandle;
use std::{
    net::SocketAddr,
    sync::mpsc::{self, Receiver, TryRecvError},
};
use tokio::sync::oneshot;
use zeroize::Zeroizing;

const MAX_CA_PEM_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ActionStamp {
    mode: u64,
    action: u64,
}

/// Monotonic mode and action stamps. Never reuse a cancelled setup/attempt
/// when the user leaves and re-enters the desktop surface.
#[derive(Default)]
struct Gate {
    mode: u64,
    action: u64,
    visible: bool,
}
impl Gate {
    fn enter(&mut self) -> bool {
        if self.visible {
            return false;
        }
        let Some(next) = self.mode.checked_add(1) else {
            return false;
        };
        self.mode = next;
        self.visible = true;
        true
    }
    fn leave(&mut self) {
        self.visible = false;
    }
    fn next(&mut self) -> Option<ActionStamp> {
        if !self.visible {
            return None;
        }
        self.action = self.action.checked_add(1)?;
        Some(ActionStamp {
            mode: self.mode,
            action: self.action,
        })
    }
    fn current(&self, stamp: ActionStamp) -> bool {
        self.visible && stamp.mode == self.mode && stamp.action == self.action
    }
}

/// Fixed initial canvas presets only. The adapter and bridge both cap at
/// 1920×1080; no arbitrary dimensions or remote resize path are exposed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Resolution {
    Standard,
    #[default]
    Hd,
    FullHd,
}
impl Resolution {
    const ALL: [Self; 3] = [Self::Standard, Self::Hd, Self::FullHd];

    fn dimensions(self) -> (u16, u16) {
        match self {
            Self::Standard => (1024, 768),
            Self::Hd => (1280, 720),
            Self::FullHd => (1920, 1080),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Standard => "1024×768",
            Self::Hd => "1280×720",
            Self::FullHd => "1920×1080",
        }
    }
    fn button_id(self) -> &'static str {
        match self {
            Self::Standard => "rdp-resolution-1024",
            Self::Hd => "rdp-resolution-1280",
            Self::FullHd => "rdp-resolution-1920",
        }
    }
}

/// Changing a preset retires every render callback from the old setup stamp,
/// even if the selected preset later returns to the original value.
fn resolution_change_stamp(
    gate: &mut Gate,
    stamp: ActionStamp,
    old: Resolution,
    new: Resolution,
) -> Option<ActionStamp> {
    if gate.current(stamp) && old != new {
        gate.next()
    } else {
        None
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Summary {
    endpoint: SocketAddr,
    identity: String,
    fingerprints: Vec<[u8; 32]>,
    access: Access,
    leaf: [u8; 32],
    dimensions: (u16, u16),
}
impl Summary {
    fn from_review(review: &DirectEndpointReview) -> Self {
        let review = review.summary();
        Self {
            endpoint: review.endpoint(),
            identity: review.identity().to_owned(),
            fingerprints: review.root_fingerprints().to_vec(),
            access: review.access(),
            leaf: review.leaf_fingerprint(),
            dimensions: review.dimensions(),
        }
    }
    fn matches_setup(&self, access: Access, resolution: Resolution) -> bool {
        self.access == access && self.dimensions == resolution.dimensions()
    }
    fn matches_credential(&self, c: &CredentialReview) -> bool {
        let c = c.summary();
        c.endpoint() == self.endpoint
            && c.identity() == self.identity
            && c.root_fingerprints() == self.fingerprints.as_slice()
            && c.access() == self.access
            && c.leaf_fingerprint() == self.leaf
            && c.mode() == Mode::NlaOnly
            && c.route() == Route::ReviewedDirect
            && c.dimensions() == self.dimensions
            && c.lease() == Duration::from_secs(1800)
    }
    fn text(&self, locale: Locale) -> String {
        let fingerprints = self
            .fingerprints
            .iter()
            .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "{}\nTLS SAN: {}\nCA SHA-256 (DER): {}\n{} {}\nNLA-only / {}×{} / {}\n{}",
            self.endpoint,
            self.identity,
            fingerprints,
            UiMessage::NativeDesktopLeafLabel.text(locale),
            self.leaf
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            self.dimensions.0,
            self.dimensions.1,
            UiMessage::NativeDesktopMinutesDirect.text(locale),
            if self.access == Access::Interactive {
                UiMessage::NativeDesktopInteractiveSeparate.text(locale)
            } else {
                UiMessage::NativeDesktopViewOnly.text(locale)
            }
        )
    }
}

/// Exact captured catalog version, not connection or credential authority.
struct SavedBinding {
    label: String,
    prepared: PreparedProtocolTemplate,
    draft: StrictRdpDraft,
}
impl SavedBinding {
    fn select(store: &ProtocolStore, row: &ProtocolTemplate) -> Option<Self> {
        if !store.strict_rdp_v4() {
            return None;
        }
        let prepared = store.prepare(row).ok()?;
        let ProtocolDraft::StrictRdp(draft) = prepared.draft() else {
            return None;
        };
        let draft = draft.clone();
        Some(Self {
            label: row.label().to_owned(),
            prepared,
            draft,
        })
    }
    fn current(&self) -> bool {
        self.prepared.verify_current().is_ok()
    }
    fn access(&self) -> Access {
        match self.draft.access() {
            StrictRdpAccess::ViewOnly => Access::ViewOnly,
            StrictRdpAccess::Interactive => Access::Interactive,
        }
    }
    fn resolution(&self) -> Resolution {
        match self.draft.resolution() {
            StrictRdpResolution::Xga => Resolution::Standard,
            StrictRdpResolution::Hd => Resolution::Hd,
            StrictRdpResolution::FullHd => Resolution::FullHd,
        }
    }
    fn matches(&self, summary: &Summary) -> bool {
        let [ca] = summary.fingerprints.as_slice() else {
            return false;
        };
        summary.endpoint == self.draft.endpoint()
            && summary.identity == self.draft.san()
            && summary.access == self.access()
            && summary.dimensions == self.resolution().dimensions()
            && parse_leaf(self.draft.ca_sha256()).as_ref() == Some(ca)
            && parse_leaf(self.draft.leaf_sha256()) == Some(summary.leaf)
    }
    fn matches_certificate(&self, certificate: &CertificateDer<'static>) -> bool {
        parse_leaf(self.draft.leaf_sha256()).is_some_and(|leaf| {
            DirectEndpointReview::new(
                self.draft.endpoint(),
                self.draft.san().to_owned(),
                vec![certificate.clone()],
                leaf,
                self.resolution().dimensions(),
                self.access(),
                Mode::NlaOnly,
                Duration::from_secs(1800),
            )
            .is_ok_and(|r| self.matches(&Summary::from_review(&r)))
        })
    }
    fn text(&self, locale: Locale) -> String {
        format!(
            "{} · {}\nTLS SAN: {}\nCA SHA-256 (DER): {}\n{} {}\n{} / {}",
            self.label,
            self.draft.endpoint(),
            self.draft.san(),
            self.draft.ca_sha256(),
            UiMessage::NativeDesktopLeafLabel.text(locale),
            self.draft.leaf_sha256(),
            self.resolution().label(),
            if self.access() == Access::Interactive {
                UiMessage::NativeDesktopInteractiveSeparate.text(locale)
            } else {
                UiMessage::NativeDesktopViewOnly.text(locale)
            }
        )
    }
}
enum SavedCatalog {
    Loading(Receiver<std::io::Result<ProtocolStore>>),
    Directory(Box<ProtocolStore>),
    Failed,
}

struct Review {
    stamp: ActionStamp,
    raw_endpoint: String,
    raw_identity: String,
    raw_leaf: String,
    summary: Summary,
    approved: DirectEndpointReview,
}
struct Setup {
    stamp: ActionStamp,
    endpoint: Entity<InputState>,
    identity: Entity<InputState>,
    leaf: Entity<InputState>,
    ca: Option<CertificateDer<'static>>,
    picking: bool,
    catalog: Option<SavedCatalog>,
    saved: Option<SavedBinding>,
    access: Access,
    resolution: Resolution,
    review: Option<Review>,
    _subscriptions: Vec<Subscription>,
}
impl Setup {
    fn raw(&self, cx: &App) -> (String, String, String) {
        if let Some(saved) = &self.saved {
            return (
                saved.draft.endpoint().to_string(),
                saved.draft.san().to_owned(),
                saved.draft.leaf_sha256().to_owned(),
            );
        }
        (
            self.endpoint.read(cx).value().to_string(),
            self.identity.read(cx).value().to_string(),
            self.leaf.read(cx).value().to_string(),
        )
    }
    fn saved_matches(&self, summary: &Summary) -> bool {
        self.saved
            .as_ref()
            .is_none_or(|s| s.current() && s.matches(summary))
    }
    fn saved_current(&self) -> bool {
        self.saved.as_ref().is_none_or(SavedBinding::current)
    }
    fn composing(&self, cx: &App) -> bool {
        self.saved.is_none()
            && (self.endpoint.read(cx).is_composing()
                || self.identity.read(cx).is_composing()
                || self.leaf.read(cx).is_composing())
    }
}

struct PasswordRequest {
    review: CredentialReview,
    reply: oneshot::Sender<Result<RdpCredential, SessionError>>,
}
struct Prompt {
    username: Entity<InputState>,
    domain: Entity<InputState>,
    field: Entity<InputState>,
    reply: oneshot::Sender<Result<RdpCredential, SessionError>>,
}
impl Prompt {
    fn clear_fields(&self, window: &mut Window, cx: &mut App) {
        self.username
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.domain.update(cx, |i, cx| i.set_value("", window, cx));
        self.field.update(cx, |i, cx| i.set_value("", window, cx));
    }
}
struct PendingStart {
    stamp: ActionStamp,
    owner: SessionOwner,
    summary: Summary,
    saved: Option<SavedBinding>,
    usage: Option<StrictDesktopUsageTicket>,
    request: Receiver<PasswordRequest>,
    session: NativeSession,
    task: JoinHandle<()>,
    prompt: Option<Prompt>,
    received_prompt: bool,
    cancelled: bool,
}
impl PendingStart {
    fn saved_current(&self) -> bool {
        self.saved
            .as_ref()
            .is_none_or(|s| s.current() && s.matches(&self.summary))
    }
}
struct PendingCleanup {
    stamp: ActionStamp,
    result: Receiver<bool>,
    _task: gpui_kit::Task<()>,
}

#[derive(Default)]
pub(super) struct RdpWorkspace {
    gate: Gate,
    window: Option<WindowId>,
    previous_terminal: Option<TabId>,
    lane: RdpTabLane,
    titles: Vec<(RdpTabId, SocketAddr)>,
    last_statuses: Vec<(RdpTabId, Option<PaneStatus>)>,
    scope_revision: u64,
    setup: Option<Setup>,
    pending: Option<PendingStart>,
    cleanup: Option<PendingCleanup>,
    worker: Option<JoinHandle<()>>,
    close_all: bool,
    unknown: Option<ActionStamp>,
    notice: Option<UiMessage>,
}
impl Drop for RdpWorkspace {
    fn drop(&mut self) {
        // Unexpected window destruction is not a confirmed network cleanup.
        // Never block the GUI while dropping a runtime.
        if let Some(pending) = &mut self.pending {
            pending.owner.cancel_current();
            // Window destruction provides no live Window/App to mutate input
            // entities; dispose of all prompt fields and close the supplier.
            if let Some(prompt) = pending.prompt.take() {
                let _ = prompt.reply.send(Err(SessionError::Cancelled));
            }
        }
        // A destroyed window cannot claim join; normal close waits for both the
        // scoped receipt and dedicated OS thread. Pane drop stops the handle.
    }
}
impl RdpWorkspace {
    pub(super) fn visible(&self) -> bool {
        self.gate.visible
    }
    fn exact_window(&self, window: &Window) -> bool {
        self.window == Some(window.window_handle().window_id())
    }
    fn actionable(&self, window: &mut Window, cx: &mut App) -> bool {
        self.visible()
            && self.exact_window(window)
            && !self.close_all
            && self.scope_revision < u64::MAX
            && window.is_window_active()
            && window.visibility().is_visible()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    fn busy(&self) -> bool {
        self.pending.is_some()
            || self.cleanup.is_some()
            || self.unknown.is_some()
            || self.worker.is_some()
    }
    fn can_setup(&self, window: &mut Window, cx: &mut App) -> bool {
        self.actionable(window, cx)
            && !self.busy()
            && self.setup.is_none()
            && self.lane.can_insert()
            && self.lane.ids().next().is_none()
    }
    fn have_sessions(&self) -> bool {
        self.busy() || self.lane.ids().next().is_some()
    }
    fn bump_scope(&mut self) -> bool {
        let Some(next) = self.scope_revision.checked_add(1) else {
            return false;
        };
        self.scope_revision = next;
        true
    }
    fn cancel_pending(&mut self, window: &mut Window, cx: &mut App) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        if let Some(prompt) = pending.prompt.take() {
            prompt.clear_fields(window, cx);
            let _ = prompt.reply.send(Err(SessionError::Cancelled));
        }
        pending.cancelled = true;
        drop(pending.usage.take());
        pending.owner.cancel_current();
    }
    fn unknown(&mut self, stamp: ActionStamp) {
        self.unknown = Some(stamp);
        self.notice = Some(UiMessage::NativeDesktopWorkerRdpUnconfirmed);
    }
    fn cleanup_stale(
        &mut self,
        stamp: ActionStamp,
        mut owner: SessionOwner,
        mut session: NativeSession,
        cx: &mut App,
    ) {
        session.request_stop();
        let (tx, rx) = mpsc::sync_channel(1);
        let deadline = cx.background_executor().timer(Duration::from_secs(3));
        let task = cx.background_executor().spawn(async move {
            let confirmed =
                session.join_bounded(deadline).await.is_ok() && session.release_joined(&mut owner);
            let _ = tx.try_send(confirmed);
        });
        self.cleanup = Some(PendingCleanup {
            stamp,
            result: rx,
            _task: task,
        });
    }
}

// One selected ordinary UTF-8 PEM file, using the existing bounded no-follow
// local-file reader. Refuse extra blocks and private keys. Exact DER is
// retained after selection; no later reopening of the path for TLS.
fn read_selected_ca(path: &std::path::Path) -> Option<CertificateDer<'static>> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return None;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return None;
        }
    }
    crate::file_compare::read_local_text(path)
        .ok()
        .and_then(|text| parse_ca_pem(&text))
}
fn parse_ca_pem(text: &str) -> Option<CertificateDer<'static>> {
    if text.len() > MAX_CA_PEM_BYTES {
        return None;
    }
    let mut lines = text.trim().lines();
    if lines.next()? != "-----BEGIN CERTIFICATE-----" {
        return None;
    }
    let mut payload_lines = 0;
    let mut end = false;
    for line in lines {
        if end {
            return None;
        }
        if line == "-----END CERTIFICATE-----" {
            end = true;
        } else if !line.is_empty()
            && line
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
        {
            payload_lines += 1;
        } else {
            return None;
        }
    }
    if !end || payload_lines == 0 {
        return None;
    }
    CertificateDer::from_pem_slice(text.as_bytes()).ok()
}
fn parse_leaf(raw: &str) -> Option<[u8; 32]> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&raw[2 * i..2 * i + 2], 16).ok()?;
    }
    (out != [0; 32]).then_some(out)
}
fn review_matches(
    review: &Review,
    stamp: ActionStamp,
    raw: &(String, String, String),
    composing: bool,
    access: Access,
    resolution: Resolution,
) -> bool {
    !composing
        && review.summary.matches_setup(access, resolution)
        && review.stamp == stamp
        && review.raw_endpoint == raw.0
        && review.raw_identity == raw.1
        && review.raw_leaf == raw.2
}
// Take the ticket on every terminal activation outcome. Neither a duplicate
// callback nor a stale/failed admission can acquire a replacement authority.
fn record_admitted_usage(
    usage: &mut Option<StrictDesktopUsageTicket>,
    admitted: bool,
) -> Option<bool> {
    let ticket = usage.take()?;
    Some(
        admitted
            && ticket
                .commit_after_receipt(
                    StrictDesktopUsageEvidence::RdpAuthenticatedFirstFrameAdmitted,
                )
                .is_ok(),
    )
}

fn accept_started(
    gate: &Gate,
    stamp: ActionStamp,
    cancelled: bool,
    actionable: bool,
    exact_owner: bool,
) -> bool {
    gate.current(stamp) && !cancelled && actionable && exact_owner
}

impl Workspace {
    fn can_enter_native_rdp(&self, window: &mut Window, cx: &mut App) -> bool {
        cfg!(windows)
            && !self.native_rdp.visible()
            && self.allows_open_connection()
            && self.can_open_telnet(window, cx)
            && !self.pane_modal.active()
            && self.local_template_commit.is_none()
            && self.protocol_template_commit.is_none()
            && self.snapshot_final_close.is_none()
    }

    pub(super) fn native_rdp_button(&self, window: &mut Window, cx: &mut Context<Self>) -> Button {
        Button::new("native-rdp-preview-entry")
            .xsmall()
            .ghost()
            .label(tr(cx, UiMessage::NativeDesktopRdpPreview))
            .disabled(!self.can_enter_native_rdp(window, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                if this.can_enter_native_rdp(window, cx) {
                    this.enter_native_rdp(window, cx);
                }
            }))
    }

    fn enter_native_rdp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !cfg!(windows) || self.native_desktop_visible() {
            return;
        }
        self.invalidate_owner_transition(window);
        if !self.native_rdp.gate.enter() {
            return;
        }
        self.native_rdp.bump_scope();
        self.native_rdp.window = Some(window.window_handle().window_id());
        self.native_rdp.previous_terminal = self.active_tab.take();
        self.advance_files_context();
        for pane in self.panes() {
            pane.update(cx, |p, cx| {
                p.invalidate_special_review();
                p.invalidate_display_review();
                if p.invalidate_live_search() | p.invalidate_select_all() {
                    cx.notify();
                }
            });
        }
        self.cancel_pending_jump_reviews(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.cancel_pending_x11_reviews(cx);
        self.profiles.invalidate_organizer_drag();
        self.invalidate_command_review(cx);
        self.invalidate_ai_review(window, cx);
        self.suspend_macro(window, cx);
        // No existing terminal gets RDP keyboard events. Leave its entities
        // and documents alive, but remove the active terminal recipient.
        window.blur(cx);
        cx.notify();
    }

    fn leave_native_rdp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_rdp.visible()
            || !self.native_rdp.exact_window(window)
            || self.native_rdp.close_all
        {
            return;
        }
        self.invalidate_owner_transition(window);
        self.native_rdp.bump_scope();
        self.native_rdp.lane.suspend(window, cx);
        self.native_rdp.cancel_pending(window, cx);
        self.native_rdp.setup = None;
        self.native_rdp.gate.leave();
        self.active_tab = self
            .native_rdp
            .previous_terminal
            .take()
            .filter(|id| self.tabs.iter().any(|tab| tab.id == *id));
        self.advance_files_context();
        // Returning never opens a new terminal or reconnects anything.
        if let Some(pane) = self.active_pane() {
            pane.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    pub(super) fn deactivate_native_rdp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_rdp.visible() {
            self.native_rdp.bump_scope();
            self.native_rdp.lane.disarm_active(window, cx);
            self.native_rdp.cancel_pending(window, cx);
            // The OS file picker can deactivate this window. It may return
            // only an inert CA selection. Never retain a positive review.
            if let Some(setup) = &mut self.native_rdp.setup {
                setup.review = None;
            }
            cx.notify();
        }
    }

    fn begin_native_rdp_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_rdp.can_setup(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.native_rdp.lane.suspend(window, cx);
        let Some(stamp) = self.native_rdp.gate.next() else {
            return;
        };
        let endpoint = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(cx, UiMessage::NativeDesktopNumericPlaceholder))
        });
        let identity = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(cx, UiMessage::NativeDesktopSanPlaceholder))
        });
        let leaf = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(cx, UiMessage::NativeDesktopLeafPlaceholder))
        });
        let mut subscriptions = Vec::new();
        for field in [&endpoint, &identity, &leaf] {
            subscriptions.push(cx.subscribe(field, |this, field, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(setup) = &mut this.native_rdp.setup
                    && (setup.endpoint.entity_id() == field.entity_id()
                        || setup.identity.entity_id() == field.entity_id()
                        || setup.leaf.entity_id() == field.entity_id())
                {
                    setup.review = None;
                    cx.notify();
                }
            }));
        }
        self.native_rdp.bump_scope();
        self.native_rdp.setup = Some(Setup {
            stamp,
            endpoint,
            identity,
            leaf,
            ca: None,
            picking: false,
            catalog: None,
            saved: None,
            access: Access::ViewOnly,
            resolution: Resolution::default(),
            review: None,
            _subscriptions: subscriptions,
        });
        self.native_rdp.notice = None;
        cx.notify();
    }

    fn open_saved_rdp(&mut self, stamp: ActionStamp, window: &mut Window, cx: &mut Context<Self>) {
        if !cfg!(windows)
            || !self.native_rdp.actionable(window, cx)
            || !self.native_rdp.gate.current(stamp)
        {
            return;
        }
        let Some(setup) =
            self.native_rdp.setup.as_mut().filter(|s| {
                s.stamp == stamp && !s.picking && s.catalog.is_none() && s.saved.is_none()
            })
        else {
            return;
        };
        let Some(next) = self.native_rdp.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.review = None;
        setup.ca = None;
        let (tx, rx) = mpsc::sync_channel(1);
        let started = std::thread::Builder::new()
            .name("nexaterm-rdp-template-read".into())
            .spawn(move || {
                let _ = tx.send(ProtocolStore::open());
            })
            .is_ok();
        setup.catalog = Some(if started {
            SavedCatalog::Loading(rx)
        } else {
            SavedCatalog::Failed
        });
        cx.notify();
    }

    fn choose_saved_rdp(
        &mut self,
        stamp: ActionStamp,
        row: &ProtocolTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cfg!(windows)
            || !self.native_rdp.actionable(window, cx)
            || !self.native_rdp.gate.current(stamp)
        {
            return;
        }
        let Some(setup) = self
            .native_rdp
            .setup
            .as_mut()
            .filter(|s| s.stamp == stamp && !s.picking && s.saved.is_none())
        else {
            return;
        };
        let Some(SavedCatalog::Directory(store)) = &setup.catalog else {
            return;
        };
        let Some(saved) = SavedBinding::select(store, row) else {
            setup.catalog = Some(SavedCatalog::Failed);
            self.native_rdp.notice = Some(UiMessage::NativeDesktopRdpTemplateChanged);
            cx.notify();
            return;
        };
        let Some(next) = self.native_rdp.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.catalog = None;
        setup.access = saved.access();
        setup.resolution = saved.resolution();
        setup.saved = Some(saved);
        setup.ca = None;
        setup.review = None;
        self.native_rdp.notice = Some(UiMessage::NativeDesktopSavedSelected);
        cx.notify();
    }

    fn detach_saved_rdp(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cfg!(windows)
            || !self.native_rdp.actionable(window, cx)
            || !self.native_rdp.gate.current(stamp)
        {
            return;
        }
        let Some(setup) = self.native_rdp.setup.as_mut().filter(|s| {
            s.stamp == stamp && !s.picking && (s.catalog.is_some() || s.saved.is_some())
        }) else {
            return;
        };
        let Some(next) = self.native_rdp.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.catalog = None;
        setup.saved = None;
        setup.ca = None;
        setup.review = None;
        setup.access = Access::ViewOnly;
        setup.resolution = Resolution::default();
        setup
            .endpoint
            .update(cx, |i, cx| i.set_value("", window, cx));
        setup
            .identity
            .update(cx, |i, cx| i.set_value("", window, cx));
        setup.leaf.update(cx, |i, cx| i.set_value("", window, cx));
        self.native_rdp.notice = None;
        cx.notify();
    }

    fn pick_rdp_ca(&mut self, stamp: ActionStamp, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_rdp.actionable(window, cx) || !self.native_rdp.gate.current(stamp) {
            return;
        }
        let Some(setup) =
            self.native_rdp.setup.as_mut().filter(|s| {
                s.stamp == stamp && !s.picking && s.catalog.is_none() && s.saved_current()
            })
        else {
            return;
        };
        setup.picking = true;
        setup.ca = None;
        setup.review = None;
        let response = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr(cx, UiMessage::NativeDesktopPublicCaPicker).into()),
        });
        let executor = cx.background_executor().clone();
        let window_id = window.window_handle().window_id();
        cx.spawn_in(window, async move |this, cx| {
            let certificate = match response.await {
                Ok(Ok(Some(paths))) if paths.len() == 1 => {
                    let path = paths.into_iter().next().unwrap();
                    let still_owned = cx
                        .update(|window, app| {
                            this.upgrade().is_some_and(|entity| {
                                let this = entity.read(app);
                                this.native_rdp.gate.current(stamp)
                                    && this.native_rdp.window == Some(window_id)
                                    && window.window_handle().window_id() == window_id
                                    && this.native_rdp.setup.as_ref().is_some_and(|s| {
                                        s.stamp == stamp && s.picking && s.saved_current()
                                    })
                            })
                        })
                        .unwrap_or(false);
                    if !still_owned {
                        return;
                    }
                    executor.spawn(async move { read_selected_ca(&path) }).await
                }
                _ => None,
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    if this.native_rdp.visible()
                        && this.native_rdp.gate.current(stamp)
                        && this.native_rdp.window == Some(window_id)
                        && window.window_handle().window_id() == window_id
                        && let Some(setup) = this
                            .native_rdp
                            .setup
                            .as_mut()
                            .filter(|s| s.stamp == stamp && s.picking && s.saved_current())
                    {
                        setup.picking = false;
                        setup.ca = certificate.filter(|ca| {
                            setup
                                .saved
                                .as_ref()
                                .is_none_or(|s| s.matches_certificate(ca))
                        });
                        setup.review = None;
                        this.native_rdp.notice = if setup.ca.is_none() {
                            Some(UiMessage::NativeDesktopInvalidCa)
                        } else {
                            None
                        };
                        cx.notify();
                    }
                });
            });
        })
        .detach();
        cx.notify();
    }

    fn select_native_rdp_resolution(
        &mut self,
        stamp: ActionStamp,
        resolution: Resolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_rdp.actionable(window, cx) {
            return;
        }
        let Some(setup) =
            self.native_rdp.setup.as_mut().filter(|s| {
                s.stamp == stamp && !s.picking && s.catalog.is_none() && s.saved.is_none()
            })
        else {
            return;
        };
        let Some(next) = resolution_change_stamp(
            &mut self.native_rdp.gate,
            stamp,
            setup.resolution,
            resolution,
        ) else {
            return;
        };
        setup.stamp = next;
        setup.resolution = resolution;
        setup.review = None;
        self.native_rdp.notice = None;
        cx.notify();
    }

    fn review_native_rdp(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_rdp.actionable(window, cx) || !self.native_rdp.gate.current(stamp) {
            return;
        }
        let Some(setup) =
            self.native_rdp.setup.as_mut().filter(|s| {
                s.stamp == stamp && !s.picking && s.catalog.is_none() && s.saved_current()
            })
        else {
            return;
        };
        if setup.composing(cx) {
            return;
        }
        setup.review = None;
        let raw = setup.raw(cx);
        let reviewed = raw.0.parse::<SocketAddr>().ok().and_then(|endpoint| {
            DirectEndpointReview::new(
                endpoint,
                raw.1.clone(),
                vec![setup.ca.clone()?],
                parse_leaf(&raw.2)?,
                setup.resolution.dimensions(),
                setup.access,
                Mode::NlaOnly,
                Duration::from_secs(1800),
            )
            .ok()
        });
        let Some(approved) = reviewed.filter(|r| setup.saved_matches(&Summary::from_review(r)))
        else {
            self.native_rdp.notice = Some(UiMessage::NativeDesktopReviewRdpFields);
            cx.notify();
            return;
        };
        // Rotate stamp on every review, including same field values.
        let Some(next) = self.native_rdp.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.review = Some(Review {
            stamp: next,
            raw_endpoint: raw.0,
            raw_identity: raw.1,
            raw_leaf: raw.2,
            summary: Summary::from_review(&approved),
            approved,
        });
        self.native_rdp.notice = None;
        cx.notify();
    }

    fn start_native_rdp(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cfg!(windows)
            || !self.native_rdp.actionable(window, cx)
            || !self.native_rdp.gate.current(stamp)
            || self.native_rdp.busy()
            || !self.native_rdp.lane.can_insert()
        {
            return;
        }
        let valid = self.native_rdp.setup.as_ref().is_some_and(|s| {
            s.stamp == stamp
                && !s.picking
                && s.catalog.is_none()
                && s.saved_current()
                && s.review.as_ref().is_some_and(|r| {
                    s.saved_matches(&r.summary)
                        && review_matches(
                            r,
                            stamp,
                            &s.raw(cx),
                            s.composing(cx),
                            s.access,
                            s.resolution,
                        )
                })
        });
        if !valid {
            return;
        }
        self.invalidate_owner_transition(window);
        let setup = self.native_rdp.setup.take().unwrap();
        let review = setup.review.unwrap();
        let saved = setup.saved;
        // Prepare an inert ticket only after the explicit final launch review.
        let usage = match saved
            .as_ref()
            .map(|s| s.prepared.prepare_strict_desktop_usage())
            .transpose()
        {
            Ok(ticket) => ticket,
            Err(_) => {
                self.native_rdp.notice = Some(UiMessage::NativeDesktopSavedRdpStale);
                cx.notify();
                return;
            }
        };
        let mut owner = SessionOwner::default();
        let Ok(attempt) = owner.reserve_direct(review.approved.confirm()) else {
            return;
        };
        let (session, runner) = attempt.into_gui_runner();
        let (request_tx, request) = mpsc::sync_channel(1);
        // IronRDP CredSSP's future is intentionally !Send. Own a dedicated
        // current-thread runtime + LocalSet, no task or socket escapes it.
        let task = std::thread::Builder::new()
            .name("nexa-rdp-owner".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let local = tokio::task::LocalSet::new();
                local.block_on(
                    &runtime,
                    runner.run(move |review| async move {
                        let (reply, receiver) = oneshot::channel();
                        request_tx
                            .try_send(PasswordRequest { review, reply })
                            .map_err(|_| SessionError::Cancelled)?;
                        receiver.await.unwrap_or(Err(SessionError::Cancelled))
                    }),
                );
            });
        let Ok(task) = task else {
            owner.cancel_current();
            self.native_rdp.notice = Some(UiMessage::NativeDesktopRdpWorkerFailed);
            cx.notify();
            return;
        };
        self.native_rdp.pending = Some(PendingStart {
            stamp,
            owner,
            summary: review.summary,
            saved,
            usage,
            request,
            session,
            task,
            prompt: None,
            received_prompt: false,
            cancelled: false,
        });
        self.native_rdp.notice = Some(UiMessage::NativeDesktopRdpHandshake);
        cx.notify();
    }

    fn send_rdp_password(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_rdp.actionable(window, cx) || !self.native_rdp.gate.current(stamp) {
            return;
        }
        if self
            .native_rdp
            .pending
            .as_ref()
            .is_some_and(|p| p.stamp == stamp && (!p.saved_current() || p.task.is_finished()))
        {
            self.native_rdp.cancel_pending(window, cx);
            cx.notify();
            return;
        }
        let Some(pending) = self
            .native_rdp
            .pending
            .as_mut()
            .filter(|p| p.stamp == stamp && !p.cancelled)
        else {
            return;
        };
        if pending.prompt.is_some() {
            window.invalidate_interaction_scope();
        }
        let Some(prompt) = pending.prompt.take() else {
            return;
        };
        if prompt.field.read(cx).is_composing()
            || prompt.username.read(cx).is_composing()
            || prompt.domain.read(cx).is_composing()
        {
            pending.prompt = Some(prompt);
            return;
        }
        // Do not copy into a persistent string. GPUI text allocation itself
        // is not guaranteed to zeroize; clear and dispose of the field.
        let password = RdpCredential::new_with_domain(
            Zeroizing::new(prompt.username.read(cx).text().to_string()),
            Zeroizing::new(prompt.field.read(cx).text().to_string()),
            Some(Zeroizing::new(prompt.domain.read(cx).text().to_string())),
        );
        prompt.clear_fields(window, cx);
        let valid = password.is_ok();
        let delivered = prompt.reply.send(password).is_ok() && valid;
        self.native_rdp.notice = Some(if delivered {
            UiMessage::NativeDesktopRdpCredentialDelivered
        } else {
            pending.cancelled = true;
            drop(pending.usage.take());
            pending.owner.cancel_current();
            UiMessage::NativeDesktopRdpCredentialInvalid
        });
        cx.notify();
    }

    pub(super) fn poll_native_rdp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_rdp.visible()
            && (!self.native_rdp.exact_window(window)
                || !window.is_window_active()
                || !window.visibility().is_visible()
                || window.has_active_dialog(cx)
                || cx.has_active_drag())
        {
            self.native_rdp.bump_scope();
            self.native_rdp.lane.disarm_active(window, cx);
            self.native_rdp.cancel_pending(window, cx);
            if let Some(setup) = &mut self.native_rdp.setup {
                setup.review = None;
            }
        }
        let actionable = self.native_rdp.actionable(window, cx);
        if let Some(setup) = &mut self.native_rdp.setup
            && let Some(SavedCatalog::Loading(rx)) = &setup.catalog
        {
            match rx.try_recv() {
                Ok(Ok(store)) if actionable && self.native_rdp.gate.current(setup.stamp) => {
                    setup.catalog = Some(SavedCatalog::Directory(Box::new(store)));
                    cx.notify();
                }
                Ok(_) | Err(TryRecvError::Disconnected) => {
                    setup.catalog = Some(SavedCatalog::Failed);
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(setup) = &mut self.native_rdp.setup
            && !setup.saved_current()
            && (setup.ca.is_some() || setup.review.is_some() || setup.picking)
        {
            setup.ca = None;
            setup.review = None;
            setup.picking = false;
            self.native_rdp.notice = Some(UiMessage::NativeDesktopSavedRdpExit);
            cx.notify();
        }
        if self
            .native_rdp
            .pending
            .as_ref()
            .is_some_and(|p| !p.cancelled && !p.saved_current())
        {
            self.native_rdp.cancel_pending(window, cx);
            self.native_rdp.notice = Some(UiMessage::NativeDesktopSavedRdpCancel);
            cx.notify();
        }
        if let Some(pending) = &mut self.native_rdp.pending {
            match pending.request.try_recv() {
                Ok(message) => {
                    if actionable
                        && self.native_rdp.gate.current(pending.stamp)
                        && !pending.cancelled
                        && !pending.received_prompt
                        && pending.summary.matches_credential(&message.review)
                        && pending.saved_current()
                        && !pending.task.is_finished()
                    {
                        pending.received_prompt = true;
                        window.invalidate_interaction_scope();
                        pending.prompt = Some(Prompt {
                            username: cx.new(|cx| {
                                InputState::new(window, cx)
                                    .masked(true)
                                    .context_menu(false)
                                    .validate(|text, _| text.len() <= 256)
                                    .placeholder(tr(cx, UiMessage::NativeDesktopPromptUser))
                            }),
                            domain: cx.new(|cx| {
                                InputState::new(window, cx)
                                    .masked(true)
                                    .context_menu(false)
                                    .validate(|text, _| text.len() <= 256)
                                    .placeholder(tr(cx, UiMessage::NativeDesktopPromptDomain))
                            }),
                            field: cx.new(|cx| {
                                InputState::new(window, cx)
                                    .masked(true)
                                    .context_menu(false)
                                    .validate(|text, _| text.len() <= 512 && !text.contains('\0'))
                                    .placeholder(tr(cx, UiMessage::NativeDesktopPromptRdpPassword))
                            }),
                            reply: message.reply,
                        });
                        self.native_rdp.notice = Some(UiMessage::NativeDesktopTlsPrompt);
                    } else {
                        let _ = message.reply.send(Err(SessionError::Cancelled));
                        if let Some(prompt) = pending.prompt.take() {
                            prompt.clear_fields(window, cx);
                            let _ = prompt.reply.send(Err(SessionError::Cancelled));
                        }
                        pending.cancelled = true;
                        drop(pending.usage.take());
                        pending.owner.cancel_current();
                    }
                    cx.notify();
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
            }
        }
        let ready = self
            .native_rdp
            .pending
            .as_ref()
            .is_some_and(|p| p.session.has_first_frame(&p.owner));
        let finished = self
            .native_rdp
            .pending
            .as_ref()
            .is_some_and(|p| p.task.is_finished());
        if ready || finished {
            let mut pending = self.native_rdp.pending.take().unwrap();
            if let Some(prompt) = pending.prompt.take() {
                prompt.clear_fields(window, cx);
                let _ = prompt.reply.send(Err(SessionError::Cancelled));
            }
            if ready
                && !finished
                && pending.saved_current()
                && accept_started(
                    &self.native_rdp.gate,
                    pending.stamp,
                    pending.cancelled,
                    actionable,
                    pending.session.is_live_owner(&pending.owner),
                )
            {
                self.native_rdp.worker = Some(pending.task);
                window.invalidate_interaction_scope();
                match self
                    .native_rdp
                    .lane
                    .insert(pending.owner, pending.session, window, cx)
                {
                    Ok(id) => {
                        self.native_rdp.titles.push((id, pending.summary.endpoint));
                        self.native_rdp.bump_scope();
                        let activated = self.native_rdp.lane.activate(id, false, window, cx);
                        // First frame and exact live owner were verified before
                        // insert; insert consumes and rechecks that same owner.
                        // Do not persist on failed admission, retirement or stale
                        // catalog; the ticket's CAS checks once more at write.
                        let admitted = activated
                            && self.native_rdp.lane.active() == Some(id)
                            && self.native_rdp.lane.status(id, cx) == Some(PaneStatus::Live)
                            && self.native_rdp.gate.current(pending.stamp)
                            && self.native_rdp.actionable(window, cx)
                            && self
                                .native_rdp
                                .worker
                                .as_ref()
                                .is_some_and(|t| !t.is_finished())
                            && pending
                                .saved
                                .as_ref()
                                .is_none_or(|s| s.current() && s.matches(&pending.summary));
                        let usage = record_admitted_usage(&mut pending.usage, admitted);
                        self.native_rdp.notice = Some(match usage {
                            Some(true) => UiMessage::NativeDesktopRdpFrameSaved,
                            Some(false) => UiMessage::NativeDesktopRdpFrameUnconfirmed,
                            None => UiMessage::NativeDesktopRdpFrame,
                        });
                    }
                    Err(_) => self.native_rdp.unknown(pending.stamp),
                }
            } else {
                pending.owner.cancel_current();
                self.native_rdp.worker = Some(pending.task);
                self.native_rdp
                    .cleanup_stale(pending.stamp, pending.owner, pending.session, cx);
            }
            cx.notify();
        }
        if self
            .native_rdp
            .worker
            .as_ref()
            .is_some_and(|t| t.is_finished())
        {
            if self.native_rdp.worker.take().unwrap().join().is_err() {
                let stamp = ActionStamp {
                    mode: self.native_rdp.gate.mode,
                    action: self.native_rdp.gate.action,
                };
                self.native_rdp.unknown(stamp);
            }
            cx.notify();
        }
        if let Some(cleanup) = &self.native_rdp.cleanup {
            match cleanup.result.try_recv() {
                Ok(confirmed) => {
                    let stamp = cleanup.stamp;
                    self.native_rdp.cleanup = None;
                    if confirmed {
                        self.native_rdp.notice = Some(UiMessage::NativeDesktopRdpEnded);
                    } else {
                        self.native_rdp.unknown(stamp);
                    }
                    cx.notify();
                }
                Err(TryRecvError::Disconnected) => {
                    let stamp = cleanup.stamp;
                    self.native_rdp.cleanup = None;
                    self.native_rdp.unknown(stamp);
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let statuses = self
            .native_rdp
            .lane
            .ids()
            .map(|id| (id, self.native_rdp.lane.status(id, cx)))
            .collect::<Vec<_>>();
        if statuses != self.native_rdp.last_statuses {
            self.native_rdp.last_statuses = statuses;
            cx.notify();
        }
        if self.native_rdp.close_all && self.native_rdp.worker.is_none() {
            // Auto-remove only exact confirmed cleanup as part of the
            // already requested window-close collector.
            for id in self.native_rdp.lane.ids().collect::<Vec<_>>() {
                if self
                    .native_rdp
                    .lane
                    .remove_closed(id, RemovePolicy::ConfirmedCleanupOnly, cx)
                {
                    self.native_rdp.titles.retain(|(current, _)| *current != id);
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn guard_native_rdp_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.native_rdp.have_sessions() {
            if !self.native_rdp.visible() {
                self.enter_native_rdp(window, cx);
                if !self.native_rdp.visible() {
                    return false;
                }
            }
            self.invalidate_owner_transition(window);
            self.native_rdp.close_all = true;
            self.native_rdp.setup = None;
            self.native_rdp.cancel_pending(window, cx);
            self.native_rdp.lane.suspend(window, cx);
            self.native_rdp.lane.request_close_all(window, cx);
            self.native_rdp.notice = Some(UiMessage::NativeDesktopRdpCloseWait);
            cx.notify();
            return false;
        }
        if self.native_rdp.visible() {
            self.native_rdp.close_all = false;
            self.leave_native_rdp(window, cx);
        }
        true
    }

    pub(super) fn render_native_rdp(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let actionable = self.native_rdp.actionable(window, cx);
        let closing = self.native_rdp.close_all;
        let mode = self.native_rdp.gate.mode;
        let scope_revision = self.native_rdp.scope_revision;
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .p_2()
                    .child(
                        Button::new("native-rdp-back")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopReturnTerminal))
                            .disabled(closing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_rdp.gate.mode == mode
                                    && this.native_rdp.exact_window(window)
                                {
                                    this.leave_native_rdp(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("native-rdp-new")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopNewRdp))
                            .disabled(!self.native_rdp.can_setup(window, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_rdp.gate.mode == mode {
                                    this.begin_native_rdp_setup(window, cx);
                                }
                            })),
                    )
                    .child(tr(cx, UiMessage::NativeDesktopRdpSecurity)),
            );
        if let Some(notice) = self.native_rdp.notice {
            root = root.child(div().p_2().child(tr(cx, notice)));
        }
        if let Some(stamp) = self.native_rdp.unknown {
            root = root.child(
                Button::new("rdp-ack-unconfirmed-start")
                    .label(tr(cx, UiMessage::NativeDesktopAcknowledgeCleanup))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard()
                            && this.native_rdp.visible()
                            && this.native_rdp.exact_window(window)
                            && window.is_window_active()
                            && !window.has_active_dialog(cx)
                            && this.native_rdp.unknown == Some(stamp)
                        {
                            this.native_rdp.unknown = None;
                            cx.notify();
                        }
                    })),
            );
        }
        let tabs = self
            .native_rdp
            .titles
            .iter()
            .map(|(id, endpoint)| {
                let id = *id;
                let active = self.native_rdp.lane.active() == Some(id);
                let status = self.native_rdp.lane.status(id, cx);
                let closed = matches!(status, Some(PaneStatus::Closed(_)));
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("rdp-tab-{id:?}")))
                            .small()
                            .ghost()
                            .selected(active)
                            .label(endpoint.to_string())
                            .disabled(
                                !actionable
                                    || self.native_rdp.setup.is_some()
                                    || self.native_rdp.pending.is_some()
                                    || closed,
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_rdp.gate.mode == mode
                                    && this.native_rdp.actionable(window, cx)
                                    && this.native_rdp.setup.is_none()
                                    && this.native_rdp.pending.is_none()
                                    && matches!(
                                        this.native_rdp.lane.status(id, cx),
                                        Some(PaneStatus::Live)
                                    )
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_rdp.bump_scope();
                                    this.native_rdp.lane.activate(id, false, window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(format!(
                        "{} · {status:?}",
                        tr(
                            cx,
                            match status {
                                Some(PaneStatus::Live) => UiMessage::NativeDesktopStatusLive,
                                Some(PaneStatus::Closing) => UiMessage::NativeDesktopStatusClosing,
                                Some(PaneStatus::Closed(Ok(_))) =>
                                    UiMessage::NativeDesktopStatusClosed,
                                Some(PaneStatus::Closed(Err(_))) =>
                                    UiMessage::NativeDesktopStatusUnconfirmed,
                                None => UiMessage::NativeDesktopStatusUnavailable,
                            }
                        )
                    ))
                    .child(
                        Button::new(SharedString::from(format!("rdp-close-{id:?}")))
                            .small()
                            .ghost()
                            .label(if closed {
                                tr(cx, UiMessage::NativeDesktopRemoveReceipt)
                            } else {
                                tr(cx, UiMessage::NativeDesktopStop)
                            })
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if event.is_keyboard()
                                    || !this.native_rdp.visible()
                                    || !this.native_rdp.exact_window(window)
                                    || !window.is_window_active()
                                    || window.has_active_dialog(cx)
                                    || this.native_rdp.lane.status(id, cx) != status
                                {
                                    return;
                                }
                                window.invalidate_interaction_scope();
                                if closed {
                                    if this.native_rdp.worker.is_none()
                                        && this.native_rdp.lane.remove_closed(
                                            id,
                                            RemovePolicy::ConfirmedCleanupOnly,
                                            cx,
                                        )
                                    {
                                        this.native_rdp
                                            .titles
                                            .retain(|(current, _)| *current != id);
                                    }
                                } else {
                                    this.native_rdp.lane.request_close(id, window, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .when(closed, |row| {
                        let unconfirmed = matches!(status, Some(PaneStatus::Closed(Err(_))));
                        row.when(unconfirmed, |row| {
                            row.child(
                                Button::new(SharedString::from(format!("rdp-ack-{id:?}")))
                                    .small()
                                    .label(tr(cx, UiMessage::NativeDesktopAcknowledgeRemove))
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard()
                                                && this.native_rdp.visible()
                                                && this.native_rdp.exact_window(window)
                                                && window.is_window_active()
                                                && !window.has_active_dialog(cx)
                                                && this.native_rdp.lane.status(id, cx) == status
                                                && this.native_rdp.worker.is_none()
                                                && {
                                                    window.invalidate_interaction_scope();
                                                    this.native_rdp.lane.remove_closed(
                                                        id,
                                                        RemovePolicy::ReviewedUnconfirmed,
                                                        cx,
                                                    )
                                                }
                                            {
                                                this.native_rdp
                                                    .titles
                                                    .retain(|(current, _)| *current != id);
                                                cx.notify();
                                            }
                                        },
                                    )),
                            )
                        })
                    })
            })
            .collect::<Vec<_>>();
        root = root.child(div().flex().flex_wrap().gap_2().p_2().children(tabs));
        if let Some(setup) = &self.native_rdp.setup {
            let stamp = setup.stamp;
            let reviewed = setup.review.as_ref().filter(|r| {
                setup.saved_matches(&r.summary)
                    && review_matches(
                        r,
                        stamp,
                        &setup.raw(cx),
                        setup.composing(cx),
                        setup.access,
                        setup.resolution,
                    )
            });
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .when(setup.saved.is_none() && setup.catalog.is_none(), |row| {
                        row.child(tr(cx, UiMessage::NativeDesktopNumericEndpoint))
                            .child(Input::new(&setup.endpoint))
                            .child(tr(cx, UiMessage::NativeDesktopIndependentSan))
                            .child(Input::new(&setup.identity))
                            .child(tr(cx, UiMessage::NativeDesktopTrustedLeaf))
                            .child(Input::new(&setup.leaf))
                            .child(
                                Button::new("rdp-open-saved")
                                    .small()
                                    .label(tr(cx, UiMessage::NativeDesktopSelectSavedRdp))
                                    .disabled(!cfg!(windows) || !actionable || setup.picking)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.open_saved_rdp(stamp, window, cx);
                                            }
                                        },
                                    )),
                            )
                    })
                    .when_some(setup.catalog.as_ref(), |row, catalog| match catalog {
                        SavedCatalog::Loading(_) => {
                            row.child(tr(cx, UiMessage::NativeDesktopCatalogLoading))
                        }
                        SavedCatalog::Failed => {
                            row.child(tr(cx, UiMessage::NativeDesktopCatalogStale))
                        }
                        SavedCatalog::Directory(store) => {
                            let rows = store
                                .templates()
                                .iter()
                                .filter(|r| r.kind() == ProtocolKind::StrictRdp)
                                .map(|template| {
                                    let template = template.clone();
                                    let label = template.label().to_owned();
                                    Button::new(SharedString::from(format!(
                                        "rdp-saved-row-{}",
                                        template.id()
                                    )))
                                    .small()
                                    .label(label)
                                    .disabled(!actionable)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.choose_saved_rdp(stamp, &template, window, cx);
                                            }
                                        },
                                    ))
                                })
                                .collect::<Vec<_>>();
                            row.child(if rows.is_empty() {
                                tr(cx, UiMessage::NativeDesktopNoSavedRdp)
                            } else {
                                tr(cx, UiMessage::NativeDesktopOnlySelectRdp)
                            })
                            .child(div().flex().flex_wrap().gap_1().children(rows))
                        }
                    })
                    .when_some(setup.saved.as_ref(), |row, saved| {
                        row.child(tr(cx, UiMessage::NativeDesktopSavedReadOnly))
                            .child(saved.text(active(cx).effective))
                    })
                    .when(setup.catalog.is_some() || setup.saved.is_some(), |row| {
                        row.child(
                            Button::new("rdp-detach-saved")
                                .small()
                                .ghost()
                                .label(tr(cx, UiMessage::NativeDesktopExitSaved))
                                .disabled(!actionable || setup.picking)
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if !event.is_keyboard() {
                                            this.detach_saved_rdp(stamp, window, cx);
                                        }
                                    },
                                )),
                        )
                    })
                    .child(
                        Button::new("rdp-select-ca")
                            .small()
                            .label(if setup.ca.is_some() {
                                tr(cx, UiMessage::NativeDesktopReselectCa)
                            } else {
                                tr(cx, UiMessage::NativeDesktopSelectCa)
                            })
                            .disabled(
                                !actionable
                                    || setup.picking
                                    || setup.catalog.is_some()
                                    || !setup.saved_current(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_rdp_ca(stamp, window, cx)
                            })),
                    )
                    .child(div().flex().gap_1().children(
                        [Access::ViewOnly, Access::Interactive].map(|access| {
                            Button::new(if access == Access::ViewOnly {
                                "rdp-view"
                            } else {
                                "rdp-interact"
                            })
                            .small()
                            .selected(setup.access == access)
                            .disabled(setup.saved.is_some() || setup.catalog.is_some())
                            .label(if access == Access::ViewOnly {
                                tr(cx, UiMessage::NativeDesktopViewOnly)
                            } else {
                                tr(cx, UiMessage::NativeDesktopInteractive)
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if this.native_rdp.actionable(window, cx)
                                        && this.native_rdp.gate.current(stamp)
                                        && let Some(s) =
                                            this.native_rdp.setup.as_mut().filter(|s| {
                                                s.stamp == stamp
                                                    && !s.picking
                                                    && s.catalog.is_none()
                                                    && s.saved.is_none()
                                            })
                                    {
                                        s.access = access;
                                        s.review = None;
                                        cx.notify();
                                    }
                                },
                            ))
                        }),
                    ))
                    .child(tr(cx, UiMessage::NativeDesktopFixedResolution))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(Resolution::ALL.map(|resolution| {
                                Button::new(resolution.button_id())
                                    .small()
                                    .selected(setup.resolution == resolution)
                                    .label(resolution.label())
                                    .disabled(
                                        !actionable
                                            || setup.picking
                                            || setup.catalog.is_some()
                                            || setup.saved.is_some(),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_native_rdp_resolution(
                                            stamp, resolution, window, cx,
                                        );
                                    }))
                            })),
                    )
                    .child(
                        Button::new("rdp-prepare-review")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopReviewRdp))
                            .disabled(
                                !actionable
                                    || setup.picking
                                    || setup.catalog.is_some()
                                    || !setup.saved_current(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review_native_rdp(stamp, window, cx)
                            })),
                    )
                    .when_some(reviewed, |row, review| {
                        row.child(review.summary.text(active(cx).effective)).child(
                            Button::new("rdp-start-reviewed")
                                .small()
                                .label(tr(cx, UiMessage::NativeDesktopConfirmRdp))
                                .disabled(!actionable || !setup.saved_current())
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if !event.is_keyboard() {
                                            this.start_native_rdp(stamp, window, cx);
                                        }
                                    },
                                )),
                        )
                    })
                    .child(
                        Button::new("rdp-cancel-setup")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopCancel))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_rdp.gate.current(stamp)
                                    && this
                                        .native_rdp
                                        .setup
                                        .as_ref()
                                        .is_some_and(|s| s.stamp == stamp)
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_rdp.setup = None;
                                    cx.notify();
                                }
                            })),
                    ),
            );
        } else if let Some(pending) = &self.native_rdp.pending {
            let stamp = pending.stamp;
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .child(pending.summary.text(active(cx).effective))
                    .when_some(pending.prompt.as_ref(), |row, prompt| {
                        row.child(tr(cx, UiMessage::NativeDesktopTlsVerified))
                            .child(Input::new(&prompt.username))
                            .child(Input::new(&prompt.domain))
                            .child(tr(cx, UiMessage::NativeDesktopDomainPrefix))
                            .child(Input::new(&prompt.field))
                            .child(
                                Button::new("rdp-submit-password")
                                    .small()
                                    .label(tr(cx, UiMessage::NativeDesktopSubmitPassword))
                                    .disabled(!actionable)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.send_rdp_password(stamp, window, cx);
                                            }
                                        },
                                    )),
                            )
                    })
                    .child(
                        Button::new("rdp-cancel-pending")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopCancelConnection))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .native_rdp
                                    .pending
                                    .as_ref()
                                    .is_some_and(|p| p.stamp == stamp)
                                {
                                    this.native_rdp.cancel_pending(window, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            );
        } else if let Some(id) = self.native_rdp.lane.active() {
            root = root.child(
                div()
                    .p_2()
                    .child(tr(cx, UiMessage::NativeDesktopRdpKeyboardReview)),
            );
            root = root.child(
                div()
                    .flex()
                    .gap_2()
                    .p_2()
                    .child(
                        Button::new("native-rdp-arm")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopEnableRdpInput))
                            .disabled(!actionable)
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard()
                                    && this.native_rdp.gate.mode == mode
                                    && this.native_rdp.scope_revision == scope_revision
                                    && this.native_rdp.actionable(window, cx)
                                    && this.native_rdp.pending.is_none()
                                    && this.native_rdp.cleanup.is_none()
                                    && this.native_rdp.unknown.is_none()
                                    && this.native_rdp.lane.active() == Some(id)
                                    && matches!(
                                        this.native_rdp.lane.status(id, cx),
                                        Some(PaneStatus::Live)
                                    )
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_rdp.bump_scope();
                                    this.native_rdp.lane.activate(id, true, window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("native-rdp-disarm")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopStopInput))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_rdp.gate.mode == mode
                                    && this.native_rdp.scope_revision == scope_revision
                                    && this.native_rdp.exact_window(window)
                                    && this.native_rdp.lane.active() == Some(id)
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_rdp.bump_scope();
                                    this.native_rdp.lane.disarm_active(window, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            );
            root = root.child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .children(self.native_rdp.lane.active_element()),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn saved_rdp_binding_is_exact_and_never_rebinds_stale_revision() {
        use session_core::external_desktop::Protocol;
        use session_core::profiles::protocol_templates::ProtocolInput;
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Rdp, "192.0.2.7", 3389, None)
                    .unwrap(),
            )
            .unwrap();
        assert!(SavedBinding::select(&store, &external).is_none());
        store.migrate_strict_rdp_v4().unwrap();
        assert!(SavedBinding::select(&store, &external).is_none());
        let strict = |label| {
            ProtocolInput::strict_rdp(
                label,
                "192.0.2.7:3389",
                "rdp.example.invalid",
                &"ab".repeat(32),
                &"cd".repeat(32),
                StrictRdpAccess::ViewOnly,
                StrictRdpResolution::Hd,
            )
            .unwrap()
        };
        let row = store.create(strict("strict")).unwrap();
        let saved = SavedBinding::select(&store, &row).unwrap();
        let exact = Summary {
            endpoint: "192.0.2.7:3389".parse().unwrap(),
            identity: "rdp.example.invalid".into(),
            fingerprints: vec![[0xab; 32]],
            access: Access::ViewOnly,
            leaf: [0xcd; 32],
            dimensions: (1280, 720),
        };
        assert!(saved.current() && saved.matches(&exact));
        assert!(!saved.matches_certificate(&CertificateDer::from(vec![0u8; 3])));
        for wrong in [
            Summary {
                endpoint: "192.0.2.8:3389".parse().unwrap(),
                ..exact.clone()
            },
            Summary {
                identity: "bad.example.invalid".into(),
                ..exact.clone()
            },
            Summary {
                fingerprints: vec![],
                ..exact.clone()
            },
            Summary {
                fingerprints: vec![[0xab; 32], [0xab; 32]],
                ..exact.clone()
            },
            Summary {
                fingerprints: vec![[0xac; 32]],
                ..exact.clone()
            },
            Summary {
                leaf: [0xce; 32],
                ..exact.clone()
            },
            Summary {
                access: Access::Interactive,
                ..exact.clone()
            },
            Summary {
                dimensions: (1920, 1080),
                ..exact.clone()
            },
        ] {
            assert!(!saved.matches(&wrong));
        }
        let changed = store.replace(&row, strict("changed")).unwrap();
        assert!(!saved.current());
        assert!(store.replace(&changed, strict("strict")).unwrap() == row);
        assert!(!saved.current());
        assert!(saved.matches(&exact));
    }

    #[::core::prelude::v1::test]
    fn recent_usage_consumes_only_exact_admitted_activation() {
        use session_core::profiles::protocol_templates::ProtocolInput;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path.clone()).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        store.migrate_strict_rdp_v4().unwrap();
        let strict = |label| {
            ProtocolInput::strict_rdp(
                label,
                "192.0.2.7:3389",
                "rdp.example.invalid",
                &"ab".repeat(32),
                &"cd".repeat(32),
                StrictRdpAccess::ViewOnly,
                StrictRdpResolution::Hd,
            )
            .unwrap()
        };
        let row = store.create(strict("strict")).unwrap();
        let saved = SavedBinding::select(&store, &row).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut manual = None;
        assert_eq!(record_admitted_usage(&mut manual, true), None);
        let mut rejected = Some(saved.prepared.prepare_strict_desktop_usage().unwrap());
        assert_eq!(record_admitted_usage(&mut rejected, false), Some(false));
        assert_eq!(record_admitted_usage(&mut rejected, true), None);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let mut stale = Some(saved.prepared.prepare_strict_desktop_usage().unwrap());
        let changed = store.replace(&row, strict("changed")).unwrap();
        assert!(store.replace(&changed, strict("strict")).unwrap() == row);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(record_admitted_usage(&mut stale, true), Some(false));
        assert_eq!(record_admitted_usage(&mut stale, true), None);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let saved = SavedBinding::select(&store, &row).unwrap();
        let mut accepted = Some(saved.prepared.prepare_strict_desktop_usage().unwrap());
        let mut duplicate = Some(saved.prepared.prepare_strict_desktop_usage().unwrap());
        assert_eq!(record_admitted_usage(&mut accepted, true), Some(true));
        let after = std::fs::read(&path).unwrap();
        assert_ne!(after, before);
        assert_eq!(record_admitted_usage(&mut accepted, true), None);
        assert_eq!(record_admitted_usage(&mut duplicate, true), Some(false));
        assert_eq!(std::fs::read(&path).unwrap(), after);
        store.reload().unwrap();
        assert!(store.organization(&row).unwrap().recent.is_some());
    }

    #[::core::prelude::v1::test]
    fn stale_owner_after_leave_reentry_cannot_accept_connection() {
        let mut gate = Gate::default();
        assert!(gate.enter());
        let old = gate.next().unwrap();
        assert!(accept_started(&gate, old, false, true, true));
        gate.leave();
        assert!(!accept_started(&gate, old, false, true, true));
        assert!(gate.enter());
        let current = gate.next().unwrap();
        assert_ne!(old, current);
        assert!(!accept_started(&gate, old, false, true, true));
        assert!(!accept_started(&gate, current, true, true, true));
        assert!(!accept_started(&gate, current, false, false, true));
        assert!(!accept_started(&gate, current, false, true, false));
    }
    #[::core::prelude::v1::test]
    fn review_action_stamp_rotates_even_identical_values() {
        let mut gate = Gate::default();
        assert!(gate.enter());
        let previous = gate.next().unwrap();
        let current = gate.next().unwrap();
        assert!(!gate.current(previous));
        assert!(gate.current(current));
    }
    #[::core::prelude::v1::test]
    fn fixed_resolution_is_bounded_visible_and_stale_selection_cannot_rearm() {
        assert_eq!(Resolution::default(), Resolution::Hd);
        assert_eq!(
            Resolution::ALL.map(Resolution::dimensions),
            [(1024, 768), (1280, 720), (1920, 1080)]
        );
        let mut gate = Gate::default();
        assert!(gate.enter());
        let initial = gate.next().unwrap();
        assert!(
            resolution_change_stamp(&mut gate, initial, Resolution::Hd, Resolution::Hd).is_none()
        );
        assert!(gate.current(initial));
        let changed =
            resolution_change_stamp(&mut gate, initial, Resolution::Hd, Resolution::FullHd)
                .unwrap();
        assert!(!gate.current(initial));
        assert!(
            resolution_change_stamp(&mut gate, initial, Resolution::FullHd, Resolution::Hd)
                .is_none()
        );
        let returned =
            resolution_change_stamp(&mut gate, changed, Resolution::FullHd, Resolution::Hd)
                .unwrap();
        assert_ne!(initial, returned);
        assert!(!gate.current(initial));
        assert!(!gate.current(changed));
        assert!(gate.current(returned));
        gate.leave();
        assert!(
            resolution_change_stamp(&mut gate, returned, Resolution::Hd, Resolution::Standard)
                .is_none()
        );
    }
    #[::core::prelude::v1::test]
    fn summary_binds_exact_setup_dimensions_and_access() {
        let mut summary = Summary {
            endpoint: "127.0.0.1:3389".parse().unwrap(),
            identity: "fixture.invalid".into(),
            fingerprints: vec![[1; 32]],
            access: Access::ViewOnly,
            leaf: [2; 32],
            dimensions: Resolution::Hd.dimensions(),
        };
        for resolution in Resolution::ALL {
            summary.dimensions = resolution.dimensions();
            assert!(summary.matches_setup(Access::ViewOnly, resolution));
            for locale in [Locale::English, Locale::SimplifiedChinese] {
                let text = summary.text(locale);
                assert!(text.contains(resolution.label()));
                assert!(text.contains(&summary.endpoint.to_string()));
                assert!(text.contains(&summary.identity));
                assert!(text.contains("NLA-only"));
                assert!(
                    text.contains(
                        &summary
                            .leaf
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>()
                    )
                );
                assert!(text.contains(UiMessage::NativeDesktopMinutesDirect.text(locale)));
                assert!(text.contains(UiMessage::NativeDesktopViewOnly.text(locale)));
            }
            assert!(!summary.matches_setup(Access::Interactive, resolution));
            for other in Resolution::ALL {
                assert_eq!(
                    summary.matches_setup(Access::ViewOnly, other),
                    resolution == other
                );
            }
        }
        for invalid in [(0, 720), (1280, 0), (1921, 1080), (1920, 1081), (1600, 900)] {
            summary.dimensions = invalid;
            assert!(
                Resolution::ALL
                    .into_iter()
                    .all(|p| !summary.matches_setup(Access::ViewOnly, p))
            );
        }
    }
    #[::core::prelude::v1::test]
    fn exact_leaf_fingerprint_rejects_ambiguity() {
        assert_eq!(parse_leaf(&"12".repeat(32)), Some([0x12; 32]));
        assert_eq!(parse_leaf(&"AF".repeat(32)), Some([0xaf; 32]));
        assert!(parse_leaf(&"00".repeat(32)).is_none());
        assert!(parse_leaf(&"zz".repeat(32)).is_none());
        assert!(parse_leaf(&format!(" {}", "12".repeat(32))).is_none());
        assert!(parse_leaf(&"12:".repeat(32)).is_none());
    }
    #[::core::prelude::v1::test]
    fn ca_picker_rejects_private_multiple_and_overlarge_material() {
        assert!(
            parse_ca_pem("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----").is_none()
        );
        assert!(parse_ca_pem("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----").is_none());
        assert!(parse_ca_pem(&"A".repeat(MAX_CA_PEM_BYTES + 1)).is_none());
    }
}
