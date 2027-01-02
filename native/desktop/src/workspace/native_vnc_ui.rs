//! Opt-in native VNC workspace lane. Separate from terminal/profile/SSH
//! panes. No saved credentials or automatic connections / restoration.
use super::*;
use crate::localization::{UiMessage, active, tr};
use gpui_kit::component::input::{Input, InputEvent};
use nexaterm_vnc_gpui_bridge::{
    Access, CredentialDecision, CredentialReview, EndpointReview, NativeSession, PaneStatus,
    RemovePolicy, SessionOwner, StartFailure, VncPassword, VncTabId, VncTabLane,
};
use nexaterm_vnc_session_adapter::session_adapter::SessionCleanup;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use session_core::profiles::protocol_templates::{
    PreparedProtocolTemplate, ProtocolDraft, ProtocolKind, ProtocolStore, ProtocolTemplate,
    StrictDesktopUsageEvidence, StrictDesktopUsageTicket, StrictVncAccess, StrictVncDraft,
};
use session_core::profiles::ui_preferences::Locale;
use std::{
    net::SocketAddr,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::oneshot, task::JoinHandle};
use zeroize::Zeroizing;

#[cfg(feature = "native-vnc-reviewed-text-preview")]
mod reviewed_text;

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

#[derive(Clone, Debug, Eq, PartialEq)]
struct Summary {
    endpoint: SocketAddr,
    identity: String,
    fingerprints: Vec<[u8; 32]>,
    access: Access,
}
impl Summary {
    fn from_review(review: &EndpointReview) -> Self {
        Self {
            endpoint: review.endpoint(),
            identity: review.identity().to_owned(),
            fingerprints: review.root_fingerprints().to_vec(),
            access: review.access(),
        }
    }
    fn matches_credential(&self, c: &CredentialReview) -> bool {
        c.endpoint() == self.endpoint
            && c.identity() == self.identity
            && c.root_fingerprints() == self.fingerprints.as_slice()
            && c.access() == self.access
    }
    fn text(&self, locale: Locale) -> String {
        let fingerprints = self
            .fingerprints
            .iter()
            .map(|bytes| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "{}\nTLS SAN: {}\nCA SHA-256 (DER): {}\n{}",
            self.endpoint,
            self.identity,
            fingerprints,
            if self.access == Access::Interactive {
                UiMessage::NativeDesktopInteractiveSeparate.text(locale)
            } else {
                UiMessage::NativeDesktopViewOnly.text(locale)
            }
        )
    }
}

/// Retains exactly the chosen catalog snapshot. No new authority is created
/// by selection; TLS review and credential prompt still happen separately.
struct SavedBinding {
    label: String,
    prepared: PreparedProtocolTemplate,
    draft: StrictVncDraft,
}
impl SavedBinding {
    fn select(store: &ProtocolStore, row: &ProtocolTemplate) -> Option<Self> {
        let prepared = store.prepare(row).ok()?;
        let ProtocolDraft::StrictVnc(draft) = prepared.draft() else {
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
            StrictVncAccess::ViewOnly => Access::ViewOnly,
            StrictVncAccess::Interactive => Access::Interactive,
        }
    }
    fn matches(&self, summary: &Summary) -> bool {
        let [fingerprint] = summary.fingerprints.as_slice() else {
            return false;
        };
        let fingerprint = fingerprint
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        summary.endpoint == self.draft.endpoint()
            && summary.identity == self.draft.san()
            && summary.access == self.access()
            && fingerprint == self.draft.ca_sha256()
    }
    fn matches_certificate(&self, certificate: &CertificateDer<'static>) -> bool {
        EndpointReview::new(
            self.draft.endpoint(),
            self.draft.san().to_owned(),
            vec![certificate.clone()],
            self.access(),
        )
        .is_ok_and(|r| self.matches(&Summary::from_review(&r)))
    }
    fn text(&self, locale: Locale) -> String {
        format!(
            "{} · {}\nTLS SAN: {}\nCA SHA-256 (DER): {}\n{}",
            self.label,
            self.draft.endpoint(),
            self.draft.san(),
            self.draft.ca_sha256(),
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
    summary: Summary,
    approved: EndpointReview,
}
struct Setup {
    stamp: ActionStamp,
    endpoint: Entity<InputState>,
    identity: Entity<InputState>,
    ca: Option<CertificateDer<'static>>,
    picking: bool,
    catalog: Option<SavedCatalog>,
    saved: Option<SavedBinding>,
    access: Access,
    review: Option<Review>,
    _subscriptions: Vec<Subscription>,
}
impl Setup {
    fn raw(&self, cx: &App) -> (String, String) {
        if let Some(saved) = &self.saved {
            return (
                saved.draft.endpoint().to_string(),
                saved.draft.san().to_owned(),
            );
        }
        (
            self.endpoint.read(cx).value().to_string(),
            self.identity.read(cx).value().to_string(),
        )
    }
    fn composing(&self, cx: &App) -> bool {
        self.saved.is_none()
            && (self.endpoint.read(cx).is_composing() || self.identity.read(cx).is_composing())
    }
}

struct PasswordRequest {
    review: CredentialReview,
    reply: oneshot::Sender<Result<VncPassword, CredentialDecision>>,
}
struct Prompt {
    field: Entity<InputState>,
    reply: oneshot::Sender<Result<VncPassword, CredentialDecision>>,
}
type StartResult = Result<NativeSession, StartFailure>;
struct PendingStart {
    stamp: ActionStamp,
    owner: SessionOwner,
    summary: Summary,
    saved: Option<SavedBinding>,
    usage: Option<StrictDesktopUsageTicket>,
    request: Receiver<PasswordRequest>,
    result: Receiver<StartResult>,
    task: JoinHandle<()>,
    prompt: Option<Prompt>,
    received_prompt: bool,
    cancelled: bool,
}
impl PendingStart {
    fn saved_current(&self) -> bool {
        self.saved
            .as_ref()
            .is_none_or(|saved| saved.current() && saved.matches(&self.summary))
    }
}
/// A single saved launch may wait for an actual visible authenticated
/// frame. Scope changes retire it (even A→B→A). Never retry the CAS.
struct AwaitingUsage {
    id: VncTabId,
    stamp: ActionStamp,
    scope: u64,
    deadline: Instant,
    saved: SavedBinding,
    ticket: StrictDesktopUsageTicket,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UsagePoll {
    Drop,
    Wait,
    Commit,
}

fn usage_poll(valid: bool, painted: bool) -> UsagePoll {
    if !valid {
        UsagePoll::Drop
    } else if painted {
        UsagePoll::Commit
    } else {
        UsagePoll::Wait
    }
}

struct PendingCleanup {
    stamp: ActionStamp,
    result: Receiver<bool>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct VncWorkspace {
    gate: Gate,
    window: Option<WindowId>,
    previous_terminal: Option<TabId>,
    lane: VncTabLane,
    titles: Vec<(VncTabId, SocketAddr)>,
    last_statuses: Vec<(VncTabId, Option<PaneStatus>)>,
    scope_revision: u64,
    setup: Option<Setup>,
    pending: Option<PendingStart>,
    awaiting_usage: Option<AwaitingUsage>,
    cleanup: Option<PendingCleanup>,
    runtime: Option<Runtime>,
    close_all: bool,
    unknown: Option<ActionStamp>,
    notice: Option<UiMessage>,
    #[cfg(feature = "native-vnc-reviewed-text-preview")]
    text: reviewed_text::HostTextFlow,
}
impl Drop for VncWorkspace {
    fn drop(&mut self) {
        // Unexpected window destruction is not a confirmed network cleanup.
        // Never block the GUI while dropping a runtime.
        if let Some(pending) = &mut self.pending {
            pending.owner.cancel_current();
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
impl VncWorkspace {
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
    fn text_blocks_navigation(&self) -> bool {
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        {
            self.text.blocks_navigation()
        }
        #[cfg(not(feature = "native-vnc-reviewed-text-preview"))]
        {
            false
        }
    }
    fn text_blocks_removal(&self, id: VncTabId) -> bool {
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        {
            self.text.blocks_removal(id)
        }
        #[cfg(not(feature = "native-vnc-reviewed-text-preview"))]
        {
            let _ = id;
            false
        }
    }
    fn forget_text_destination(&mut self, id: VncTabId) {
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        self.text.forget_destination(id);
        #[cfg(not(feature = "native-vnc-reviewed-text-preview"))]
        let _ = id;
    }
    fn busy(&self) -> bool {
        self.pending.is_some()
            || self.cleanup.is_some()
            || self.unknown.is_some()
            || self.text_blocks_navigation()
    }
    fn can_setup(&self, window: &mut Window, cx: &mut App) -> bool {
        self.actionable(window, cx)
            && !self.busy()
            && self.setup.is_none()
            && self.lane.can_insert()
    }
    fn have_sessions(&self) -> bool {
        self.busy() || self.lane.ids().next().is_some()
    }
    fn bump_scope(&mut self) -> bool {
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        self.text.cancel_draft();
        self.awaiting_usage = None;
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
            prompt.field.update(cx, |i, cx| i.set_value("", window, cx));
            let _ = prompt.reply.send(Err(CredentialDecision::Cancelled));
        }
        pending.cancelled = true;
        pending.usage = None;
        pending.owner.cancel_current();
    }
    fn unknown(&mut self, stamp: ActionStamp) {
        self.unknown = Some(stamp);
        self.notice = Some(UiMessage::NativeDesktopWorkerVncUnconfirmed);
    }
    fn cleanup_stale(&mut self, stamp: ActionStamp, mut session: NativeSession) {
        session.request_stop();
        let Some(runtime) = self.runtime.as_ref() else {
            self.unknown(stamp);
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let task = runtime.spawn(async move {
            let confirmed = session
                .join()
                .await
                .is_ok_and(|receipt| receipt.cleanup != SessionCleanup::Unconfirmed);
            let _ = tx.try_send(confirmed);
        });
        self.cleanup = Some(PendingCleanup {
            stamp,
            result: rx,
            task,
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
fn review_matches(
    review: &Review,
    stamp: ActionStamp,
    raw: &(String, String),
    composing: bool,
) -> bool {
    !composing
        && review.stamp == stamp
        && review.raw_endpoint == raw.0
        && review.raw_identity == raw.1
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
    fn can_enter_native_vnc(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.native_vnc.visible()
            && self.allows_open_connection()
            && self.can_open_telnet(window, cx)
            && !self.pane_modal.active()
            && self.local_template_commit.is_none()
            && self.protocol_template_commit.is_none()
            && self.snapshot_final_close.is_none()
    }

    pub(super) fn native_vnc_button(&self, window: &mut Window, cx: &mut Context<Self>) -> Button {
        Button::new("native-vnc-preview-entry")
            .xsmall()
            .ghost()
            .label(tr(cx, UiMessage::NativeDesktopVncPreview))
            .disabled(!self.can_enter_native_vnc(window, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                if this.can_enter_native_vnc(window, cx) {
                    this.enter_native_vnc(window, cx);
                }
            }))
    }

    fn enter_native_vnc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_desktop_visible() {
            return;
        }
        self.invalidate_owner_transition(window);
        if !self.native_vnc.gate.enter() {
            return;
        }
        self.native_vnc.bump_scope();
        self.native_vnc.window = Some(window.window_handle().window_id());
        self.native_vnc.previous_terminal = self.active_tab.take();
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
        // No existing terminal gets VNC keyboard events. Leave its entities
        // and documents alive, but remove the active terminal recipient.
        window.blur(cx);
        cx.notify();
    }

    fn leave_native_vnc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_vnc.visible()
            || !self.native_vnc.exact_window(window)
            || self.native_vnc.close_all
            || self.native_vnc.text_blocks_navigation()
        {
            return;
        }
        self.invalidate_owner_transition(window);
        self.native_vnc.bump_scope();
        self.native_vnc.lane.suspend(window, cx);
        self.native_vnc.cancel_pending(window, cx);
        self.native_vnc.setup = None;
        self.native_vnc.gate.leave();
        self.active_tab = self
            .native_vnc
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

    pub(super) fn deactivate_native_vnc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_vnc.visible() {
            self.native_vnc.bump_scope();
            self.native_vnc.lane.disarm_active(window, cx);
            self.native_vnc.cancel_pending(window, cx);
            // The OS file picker can deactivate this window. It may return
            // only an inert CA selection. Never retain a positive review.
            if let Some(setup) = &mut self.native_vnc.setup {
                setup.review = None;
            }
            cx.notify();
        }
    }

    fn begin_native_vnc_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_vnc.can_setup(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.native_vnc.lane.suspend(window, cx);
        let Some(stamp) = self.native_vnc.gate.next() else {
            return;
        };
        let endpoint = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(cx, UiMessage::NativeDesktopNumericPlaceholder))
        });
        let identity = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(cx, UiMessage::NativeDesktopSanPlaceholder))
        });
        let mut subscriptions = Vec::new();
        for field in [&endpoint, &identity] {
            subscriptions.push(cx.subscribe(field, |this, field, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(setup) = &mut this.native_vnc.setup
                    && (setup.endpoint.entity_id() == field.entity_id()
                        || setup.identity.entity_id() == field.entity_id())
                {
                    setup.review = None;
                    cx.notify();
                }
            }));
        }
        self.native_vnc.bump_scope();
        self.native_vnc.setup = Some(Setup {
            stamp,
            endpoint,
            identity,
            ca: None,
            picking: false,
            catalog: None,
            saved: None,
            access: Access::ViewOnly,
            review: None,
            _subscriptions: subscriptions,
        });
        self.native_vnc.notice = None;
        cx.notify();
    }

    fn open_saved_vnc(&mut self, stamp: ActionStamp, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        let Some(setup) =
            self.native_vnc.setup.as_mut().filter(|s| {
                s.stamp == stamp && !s.picking && s.catalog.is_none() && s.saved.is_none()
            })
        else {
            return;
        };
        let Some(next) = self.native_vnc.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.review = None;
        setup.ca = None;
        let (tx, rx) = mpsc::sync_channel(1);
        let started = std::thread::Builder::new()
            .name("nexaterm-vnc-template-read".into())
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

    fn choose_saved_vnc(
        &mut self,
        stamp: ActionStamp,
        row: &ProtocolTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        let Some(setup) = self
            .native_vnc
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
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncTemplateChanged);
            cx.notify();
            return;
        };
        let Some(next) = self.native_vnc.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.catalog = None;
        setup.access = saved.access();
        setup.saved = Some(saved);
        setup.ca = None;
        setup.review = None;
        self.native_vnc.notice = Some(UiMessage::NativeDesktopSavedSelected);
        cx.notify();
    }

    fn detach_saved_vnc(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        let Some(setup) = self.native_vnc.setup.as_mut().filter(|s| {
            s.stamp == stamp && !s.picking && (s.catalog.is_some() || s.saved.is_some())
        }) else {
            return;
        };
        let Some(next) = self.native_vnc.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.catalog = None;
        setup.saved = None;
        setup.ca = None;
        setup.review = None;
        setup.access = Access::ViewOnly;
        setup
            .endpoint
            .update(cx, |i, cx| i.set_value("", window, cx));
        setup
            .identity
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.native_vnc.notice = None;
        cx.notify();
    }

    fn pick_vnc_ca(&mut self, stamp: ActionStamp, window: &mut Window, cx: &mut Context<Self>) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        let Some(setup) = self
            .native_vnc
            .setup
            .as_mut()
            .filter(|s| s.stamp == stamp && !s.picking && s.catalog.is_none())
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
                                this.native_vnc.gate.current(stamp)
                                    && this.native_vnc.window == Some(window_id)
                                    && window.window_handle().window_id() == window_id
                                    && this
                                        .native_vnc
                                        .setup
                                        .as_ref()
                                        .is_some_and(|s| s.stamp == stamp && s.picking)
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
                    if this.native_vnc.visible()
                        && this.native_vnc.gate.current(stamp)
                        && this.native_vnc.window == Some(window_id)
                        && window.window_handle().window_id() == window_id
                        && let Some(setup) = this
                            .native_vnc
                            .setup
                            .as_mut()
                            .filter(|s| s.stamp == stamp && s.picking)
                    {
                        setup.picking = false;
                        setup.ca = certificate.filter(|certificate| {
                            setup.saved.as_ref().is_none_or(|saved| {
                                saved.current() && saved.matches_certificate(certificate)
                            })
                        });
                        setup.review = None;
                        this.native_vnc.notice = if setup.ca.is_none() {
                            Some(UiMessage::NativeDesktopInvalidVncCa)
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

    fn review_native_vnc(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        let Some(setup) = self
            .native_vnc
            .setup
            .as_mut()
            .filter(|s| s.stamp == stamp && !s.picking && s.catalog.is_none())
        else {
            return;
        };
        if setup.composing(cx) {
            return;
        }
        setup.review = None;
        let raw = setup.raw(cx);
        let reviewed = raw.0.parse::<SocketAddr>().ok().and_then(|endpoint| {
            EndpointReview::new(
                endpoint,
                raw.1.clone(),
                vec![setup.ca.clone()?],
                setup.access,
            )
            .ok()
        });
        let Some(approved) = reviewed else {
            self.native_vnc.notice = Some(UiMessage::NativeDesktopReviewVncFields);
            cx.notify();
            return;
        };
        let summary = Summary::from_review(&approved);
        if setup
            .saved
            .as_ref()
            .is_some_and(|saved| !saved.current() || !saved.matches(&summary))
        {
            setup.ca = None;
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncCaMismatch);
            cx.notify();
            return;
        }
        // Rotate stamp on every review, including same field values.
        let Some(next) = self.native_vnc.gate.next() else {
            return;
        };
        setup.stamp = next;
        setup.review = Some(Review {
            stamp: next,
            raw_endpoint: raw.0,
            raw_identity: raw.1,
            summary,
            approved,
        });
        self.native_vnc.notice = None;
        cx.notify();
    }

    fn start_native_vnc(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_vnc.actionable(window, cx)
            || !self.native_vnc.gate.current(stamp)
            || self.native_vnc.busy()
            || !self.native_vnc.lane.can_insert()
        {
            return;
        }
        let valid = self.native_vnc.setup.as_ref().is_some_and(|s| {
            s.stamp == stamp
                && !s.picking
                && s.catalog.is_none()
                && s.review.as_ref().is_some_and(|r| {
                    review_matches(r, stamp, &s.raw(cx), s.composing(cx))
                        && r.summary.access == s.access
                        && s.saved
                            .as_ref()
                            .is_none_or(|saved| saved.current() && saved.matches(&r.summary))
                })
        });
        if !valid {
            if let Some(setup) = &mut self.native_vnc.setup {
                setup.review = None;
            }
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncReviewChanged);
            cx.notify();
            return;
        }
        if self.native_vnc.runtime.is_none() {
            self.native_vnc.runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .ok();
        }
        let Some(runtime) = self
            .native_vnc
            .runtime
            .as_ref()
            .map(|runtime| runtime.handle().clone())
        else {
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncWorkerFailed);
            cx.notify();
            return;
        };
        self.invalidate_owner_transition(window);
        let mut setup = self.native_vnc.setup.take().unwrap();
        let saved = setup.saved.take();
        let review = setup.review.take().unwrap();
        let usage = match &saved {
            Some(saved) => match saved.prepared.prepare_strict_desktop_usage() {
                Ok(ticket) => Some(ticket),
                Err(_) => {
                    self.native_vnc.notice = Some(UiMessage::NativeDesktopVncTemplateStale);
                    cx.notify();
                    return;
                }
            },
            None => None,
        };
        let mut owner = SessionOwner::new(stamp.action);
        let Ok(attempt) = owner.begin_attempt(stamp.action, review.approved.confirm()) else {
            return;
        };
        let (request_tx, request) = mpsc::sync_channel(1);
        let (result_tx, result) = mpsc::sync_channel(1);
        let task = runtime.spawn(async move {
            let result = attempt
                .start_reviewed_direct(move |review| async move {
                    let (reply, receiver) = oneshot::channel();
                    request_tx
                        .try_send(PasswordRequest { review, reply })
                        .map_err(|_| CredentialDecision::Cancelled)?;
                    receiver.await.unwrap_or(Err(CredentialDecision::Cancelled))
                })
                .await;
            let _ = result_tx.try_send(result);
        });
        self.native_vnc.pending = Some(PendingStart {
            stamp,
            owner,
            summary: review.summary,
            saved,
            usage,
            request,
            result,
            task,
            prompt: None,
            received_prompt: false,
            cancelled: false,
        });
        self.native_vnc.notice = Some(UiMessage::NativeDesktopVncHandshake);
        cx.notify();
    }

    fn send_vnc_password(
        &mut self,
        stamp: ActionStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.native_vnc.actionable(window, cx) || !self.native_vnc.gate.current(stamp) {
            return;
        }
        if self
            .native_vnc
            .pending
            .as_ref()
            .is_some_and(|p| p.stamp == stamp && (!p.saved_current() || p.task.is_finished()))
        {
            self.native_vnc.cancel_pending(window, cx);
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncTemplateCancelled);
            cx.notify();
            return;
        }
        let Some(pending) = self
            .native_vnc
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
        if prompt.field.read(cx).is_composing() {
            pending.prompt = Some(prompt);
            return;
        }
        // Do not copy into a persistent string. GPUI text allocation itself
        // is not guaranteed to zeroize; clear and dispose of the field.
        let password = {
            let field = prompt.field.read(cx);
            let text = field.text();
            if !(1..=8).contains(&text.len()) {
                Err(CredentialDecision::InvalidBytes)
            } else {
                VncPassword::from_ascii_bytes(Zeroizing::new(text.bytes().collect()))
            }
        };
        prompt.field.update(cx, |i, cx| i.set_value("", window, cx));
        let _ = prompt.reply.send(password);
        self.native_vnc.notice = Some(UiMessage::NativeDesktopVncPasswordDelivered);
        cx.notify();
    }

    pub(super) fn poll_native_vnc(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_vnc.visible()
            && (!self.native_vnc.exact_window(window)
                || !window.is_window_active()
                || !window.visibility().is_visible()
                || window.has_active_dialog(cx)
                || cx.has_active_drag())
        {
            self.native_vnc.bump_scope();
            self.native_vnc.lane.disarm_active(window, cx);
            self.native_vnc.cancel_pending(window, cx);
            if let Some(setup) = &mut self.native_vnc.setup {
                setup.review = None;
            }
        }
        let actionable = self.native_vnc.actionable(window, cx);
        if let Some(setup) = &mut self.native_vnc.setup
            && let Some(SavedCatalog::Loading(rx)) = &setup.catalog
        {
            match rx.try_recv() {
                Ok(Ok(store)) if actionable && self.native_vnc.gate.current(setup.stamp) => {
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
        if let Some(pending) = &mut self.native_vnc.pending {
            match pending.request.try_recv() {
                Ok(message) => {
                    if actionable
                        && self.native_vnc.gate.current(pending.stamp)
                        && !pending.cancelled
                        && !pending.received_prompt
                        && pending.summary.matches_credential(&message.review)
                        && pending.saved_current()
                        && !pending.task.is_finished()
                    {
                        pending.received_prompt = true;
                        window.invalidate_interaction_scope();
                        pending.prompt = Some(Prompt {
                            field: cx.new(|cx| {
                                InputState::new(window, cx)
                                    .masked(true)
                                    .context_menu(false)
                                    .validate(|text, _| {
                                        text.len() <= 8
                                            && text.bytes().all(|b| (0x20..=0x7e).contains(&b))
                                    })
                                    .placeholder(tr(cx, UiMessage::NativeDesktopPromptVncPassword))
                            }),
                            reply: message.reply,
                        });
                        self.native_vnc.notice = Some(UiMessage::NativeDesktopTlsPrompt);
                    } else {
                        let _ = message.reply.send(Err(CredentialDecision::Cancelled));
                        if let Some(prompt) = pending.prompt.take() {
                            prompt.field.update(cx, |i, cx| i.set_value("", window, cx));
                            let _ = prompt.reply.send(Err(CredentialDecision::Cancelled));
                        }
                        pending.cancelled = true;
                        pending.usage = None;
                        pending.owner.cancel_current();
                        self.native_vnc.notice = Some(UiMessage::NativeDesktopVncPromptCancelled);
                    }
                    cx.notify();
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
            }
        }
        if self
            .native_vnc
            .pending
            .as_ref()
            .is_some_and(|p| p.task.is_finished())
        {
            let mut pending = self.native_vnc.pending.take().unwrap();
            if let Some(prompt) = pending.prompt.take() {
                prompt.field.update(cx, |i, cx| i.set_value("", window, cx));
                let _ = prompt.reply.send(Err(CredentialDecision::Cancelled));
            }
            match pending.result.try_recv() {
                Ok(Ok(session)) => {
                    if accept_started(
                        &self.native_vnc.gate,
                        pending.stamp,
                        pending.cancelled,
                        actionable,
                        session.is_live_owner(&pending.owner),
                    ) && pending.saved_current()
                    {
                        window.invalidate_interaction_scope();
                        match self
                            .native_vnc
                            .lane
                            .insert(pending.owner, session, window, cx)
                        {
                            Ok(id) => {
                                self.native_vnc.titles.push((id, pending.summary.endpoint));
                                #[cfg(feature = "native-vnc-reviewed-text-preview")]
                                self.native_vnc
                                    .text
                                    .remember_destination(id, pending.summary.clone());
                                let scoped = self.native_vnc.bump_scope();
                                let activated =
                                    self.native_vnc.lane.activate(id, false, window, cx);
                                if scoped
                                    && activated
                                    && let (Some(saved), Some(ticket)) =
                                        (pending.saved.take(), pending.usage.take())
                                {
                                    self.native_vnc.awaiting_usage = Some(AwaitingUsage {
                                        id,
                                        stamp: pending.stamp,
                                        scope: self.native_vnc.scope_revision,
                                        deadline: Instant::now() + Duration::from_secs(15),
                                        saved,
                                        ticket,
                                    });
                                }
                                self.native_vnc.notice =
                                    Some(UiMessage::NativeDesktopVncAuthenticated);
                            }
                            Err(_) => self.native_vnc.unknown(pending.stamp),
                        }
                    } else {
                        pending.owner.cancel_current();
                        self.native_vnc.cleanup_stale(pending.stamp, session);
                    }
                }
                Ok(Err(failed)) => {
                    let _ = pending.owner.release_failed(failed);
                    self.native_vnc.notice = Some(UiMessage::NativeDesktopVncConnectionEnded);
                }
                Err(_) => self.native_vnc.unknown(pending.stamp),
            }
            cx.notify();
        }
        if self
            .native_vnc
            .cleanup
            .as_ref()
            .is_some_and(|p| p.task.is_finished())
        {
            let cleanup = self.native_vnc.cleanup.take().unwrap();
            if cleanup.result.try_recv() == Ok(true) {
                self.native_vnc.notice = Some(UiMessage::NativeDesktopVncExpiredWorker);
            } else {
                self.native_vnc.unknown(cleanup.stamp);
            }
            cx.notify();
        }
        if let Some(awaiting) = self.native_vnc.awaiting_usage.take() {
            let valid = actionable
                && self.native_vnc.gate.current(awaiting.stamp)
                && self.native_vnc.scope_revision == awaiting.scope
                && self.native_vnc.setup.is_none()
                && self.native_vnc.pending.is_none()
                && self.native_vnc.lane.active() == Some(awaiting.id)
                && matches!(
                    self.native_vnc.lane.status(awaiting.id, cx),
                    Some(PaneStatus::Live)
                )
                && Instant::now() < awaiting.deadline
                && awaiting.saved.current();
            let painted = valid
                && self
                    .native_vnc
                    .lane
                    .has_authenticated_painted_frame(awaiting.id, window, cx);
            match usage_poll(valid, painted) {
                UsagePoll::Drop => {}
                UsagePoll::Wait => self.native_vnc.awaiting_usage = Some(awaiting),
                UsagePoll::Commit => {
                    // The UI thread observed the exact frame before consuming
                    // this one ticket; the core additionally performs exact
                    // whole-document CAS, so external edits cannot be replaced.
                    self.native_vnc.notice = Some(
                        if awaiting
                            .ticket
                            .commit_after_receipt(
                                StrictDesktopUsageEvidence::VncAuthenticatedFirstFrameAdmitted,
                            )
                            .is_ok()
                        {
                            UiMessage::NativeDesktopVncFrameSaved
                        } else {
                            UiMessage::NativeDesktopVncFrameUnconfirmed
                        },
                    );
                    cx.notify();
                }
            }
        }
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        self.poll_native_vnc_text(window, cx);
        let statuses = self
            .native_vnc
            .lane
            .ids()
            .map(|id| (id, self.native_vnc.lane.status(id, cx)))
            .collect::<Vec<_>>();
        if statuses != self.native_vnc.last_statuses {
            self.native_vnc.last_statuses = statuses;
            cx.notify();
        }
        if self.native_vnc.close_all {
            // Auto-remove only exact confirmed cleanup as part of the
            // already requested window-close collector.
            for id in self.native_vnc.lane.ids().collect::<Vec<_>>() {
                if !self.native_vnc.text_blocks_removal(id)
                    && self.native_vnc.lane.remove_closed(
                        id,
                        RemovePolicy::ConfirmedCleanupOnly,
                        cx,
                    )
                {
                    self.native_vnc.titles.retain(|(current, _)| *current != id);
                    self.native_vnc.forget_text_destination(id);
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn guard_native_vnc_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.native_vnc.have_sessions() {
            if !self.native_vnc.visible() {
                self.enter_native_vnc(window, cx);
                if !self.native_vnc.visible() {
                    return false;
                }
            }
            self.invalidate_owner_transition(window);
            self.native_vnc.close_all = true;
            #[cfg(feature = "native-vnc-reviewed-text-preview")]
            self.native_vnc.text.cancel_draft();
            self.native_vnc.awaiting_usage = None;
            self.native_vnc.setup = None;
            self.native_vnc.cancel_pending(window, cx);
            self.native_vnc.lane.suspend(window, cx);
            self.native_vnc.lane.request_close_all(window, cx);
            self.native_vnc.notice = Some(UiMessage::NativeDesktopVncCloseWait);
            cx.notify();
            return false;
        }
        if self.native_vnc.visible() {
            self.native_vnc.close_all = false;
            self.leave_native_vnc(window, cx);
        }
        true
    }

    pub(super) fn render_native_vnc(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let actionable = self.native_vnc.actionable(window, cx);
        let closing = self.native_vnc.close_all;
        let mode = self.native_vnc.gate.mode;
        let scope_revision = self.native_vnc.scope_revision;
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
                        Button::new("native-vnc-back")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopReturnTerminal))
                            .disabled(closing || self.native_vnc.text_blocks_navigation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_vnc.gate.mode == mode
                                    && this.native_vnc.exact_window(window)
                                {
                                    this.leave_native_vnc(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("native-vnc-new")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopNewVnc))
                            .disabled(!self.native_vnc.can_setup(window, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_vnc.gate.mode == mode {
                                    this.begin_native_vnc_setup(window, cx);
                                }
                            })),
                    )
                    .child(tr(cx, UiMessage::NativeDesktopVncSecurity)),
            );
        if let Some(notice) = self.native_vnc.notice {
            root = root.child(div().p_2().child(tr(cx, notice)));
        }
        if let Some(stamp) = self.native_vnc.unknown {
            root = root.child(
                Button::new("vnc-ack-unconfirmed-start")
                    .label(tr(cx, UiMessage::NativeDesktopAcknowledgeCleanup))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard()
                            && this.native_vnc.visible()
                            && this.native_vnc.exact_window(window)
                            && window.is_window_active()
                            && !window.has_active_dialog(cx)
                            && this.native_vnc.unknown == Some(stamp)
                        {
                            this.native_vnc.unknown = None;
                            cx.notify();
                        }
                    })),
            );
        }
        let tabs = self.native_vnc.titles.iter().map(|(id, endpoint)| {
            let id = *id;
            let active = self.native_vnc.lane.active() == Some(id);
            let status = self.native_vnc.lane.status(id, cx);
            let closed = matches!(status, Some(PaneStatus::Closed(_)));
            div().flex().items_center().gap_1()
                .child(Button::new(SharedString::from(format!("vnc-tab-{id:?}"))).small().ghost()
                    .selected(active).label(endpoint.to_string()).disabled(!actionable || self.native_vnc.setup.is_some() || self.native_vnc.pending.is_some() || self.native_vnc.text_blocks_navigation() || closed)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.native_vnc.gate.mode == mode && this.native_vnc.actionable(window, cx)
                            && this.native_vnc.setup.is_none()
                            && this.native_vnc.pending.is_none() && !this.native_vnc.text_blocks_navigation() && matches!(this.native_vnc.lane.status(id, cx), Some(PaneStatus::Live)) {
                            window.invalidate_interaction_scope();
                            this.native_vnc.bump_scope();
                            this.native_vnc.lane.activate(id, false, window, cx); cx.notify();
                        }
                    })))
                .child(format!(
                    "{} · {status:?}",
                    tr(cx, match status {
                        Some(PaneStatus::Live) => UiMessage::NativeDesktopStatusLive,
                        Some(PaneStatus::Closing) => UiMessage::NativeDesktopStatusClosing,
                        Some(PaneStatus::Closed(Ok(_))) => UiMessage::NativeDesktopStatusClosed,
                        Some(PaneStatus::Closed(Err(_))) => UiMessage::NativeDesktopStatusUnconfirmed,
                        None => UiMessage::NativeDesktopStatusUnavailable,
                    })
                ))
                .child(Button::new(SharedString::from(format!("vnc-close-{id:?}"))).small().ghost()
                    .label(if closed { tr(cx, UiMessage::NativeDesktopRemoveReceipt) } else { tr(cx, UiMessage::NativeDesktopStop) })
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if event.is_keyboard() || !this.native_vnc.visible() || !this.native_vnc.exact_window(window)
                            || !window.is_window_active() || window.has_active_dialog(cx) || this.native_vnc.lane.status(id, cx) != status { return; }
                        window.invalidate_interaction_scope();
                        if closed {
                            if !this.native_vnc.text_blocks_removal(id)
                                && this.native_vnc.lane.remove_closed(id, RemovePolicy::ConfirmedCleanupOnly, cx) {
                                this.native_vnc.titles.retain(|(current, _)| *current != id);
                                this.native_vnc.forget_text_destination(id);
                            }
                        } else {
                            if this.native_vnc.awaiting_usage.as_ref().is_some_and(|usage| usage.id == id) {
                                this.native_vnc.awaiting_usage = None;
                            }
                            #[cfg(feature = "native-vnc-reviewed-text-preview")]
                            this.native_vnc.text.cancel_draft();
                            this.native_vnc.lane.request_close(id, window, cx);
                        }
                        cx.notify();
                    })))
                .when(closed, |row| {
                    let unconfirmed = matches!(status, Some(PaneStatus::Closed(Err(_)))) || matches!(status, Some(PaneStatus::Closed(Ok(r))) if r.cleanup == SessionCleanup::Unconfirmed);
                    row.when(unconfirmed, |row| row.child(
                        Button::new(SharedString::from(format!("vnc-ack-{id:?}"))).small().label(tr(cx, UiMessage::NativeDesktopAcknowledgeRemove))
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard() && this.native_vnc.visible() && this.native_vnc.exact_window(window)
                                    && window.is_window_active() && !window.has_active_dialog(cx) && this.native_vnc.lane.status(id, cx) == status
                                    && !this.native_vnc.text_blocks_removal(id)
                                    && { window.invalidate_interaction_scope(); this.native_vnc.lane.remove_closed(id, RemovePolicy::ReviewedUnconfirmed, cx) } {
                                    this.native_vnc.titles.retain(|(current, _)| *current != id);
                                    this.native_vnc.forget_text_destination(id); cx.notify();
                                }
                            }))
                    ))
                })
        }).collect::<Vec<_>>();
        root = root.child(div().flex().flex_wrap().gap_2().p_2().children(tabs));
        #[cfg(feature = "native-vnc-reviewed-text-preview")]
        if let Some(panel) = self.render_native_vnc_text(window, cx) {
            root = root.child(panel);
        }
        if let Some(setup) = &self.native_vnc.setup {
            let stamp = setup.stamp;
            let reviewed = setup
                .review
                .as_ref()
                .filter(|r| review_matches(r, stamp, &setup.raw(cx), setup.composing(cx)));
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
                            .child(
                                Button::new("vnc-open-saved")
                                    .small()
                                    .label(tr(cx, UiMessage::NativeDesktopSelectSavedVnc))
                                    .disabled(!actionable || setup.picking)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.open_saved_vnc(stamp, window, cx);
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
                                .filter(|r| r.kind() == ProtocolKind::StrictVnc)
                                .map(|template| {
                                    let template = template.clone();
                                    let label = template.label().to_owned();
                                    Button::new(SharedString::from(format!(
                                        "vnc-saved-row-{}",
                                        template.id()
                                    )))
                                    .small()
                                    .label(label)
                                    .disabled(!actionable)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.choose_saved_vnc(stamp, &template, window, cx);
                                            }
                                        },
                                    ))
                                })
                                .collect::<Vec<_>>();
                            row.child(if rows.is_empty() {
                                tr(cx, UiMessage::NativeDesktopNoSavedVnc)
                            } else {
                                tr(cx, UiMessage::NativeDesktopOnlySelectVnc)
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
                            Button::new("vnc-detach-saved")
                                .small()
                                .ghost()
                                .label(tr(cx, UiMessage::NativeDesktopExitSaved))
                                .disabled(!actionable || setup.picking)
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if !event.is_keyboard() {
                                            this.detach_saved_vnc(stamp, window, cx);
                                        }
                                    },
                                )),
                        )
                    })
                    .child(
                        Button::new("vnc-select-ca")
                            .small()
                            .label(if setup.ca.is_some() {
                                tr(cx, UiMessage::NativeDesktopReselectCa)
                            } else {
                                tr(cx, UiMessage::NativeDesktopSelectCa)
                            })
                            .disabled(!actionable || setup.picking || setup.catalog.is_some())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_vnc_ca(stamp, window, cx)
                            })),
                    )
                    .when(setup.saved.is_none() && setup.catalog.is_none(), |row| {
                        row.child(div().flex().gap_1().children(
                            [Access::ViewOnly, Access::Interactive].map(|access| {
                                Button::new(if access == Access::ViewOnly {
                                    "vnc-view"
                                } else {
                                    "vnc-interact"
                                })
                                .small()
                                .selected(setup.access == access)
                                .label(if access == Access::ViewOnly {
                                    tr(cx, UiMessage::NativeDesktopViewOnly)
                                } else {
                                    tr(cx, UiMessage::NativeDesktopInteractive)
                                })
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if this.native_vnc.actionable(window, cx)
                                            && this.native_vnc.gate.current(stamp)
                                            && let Some(s) =
                                                this.native_vnc.setup.as_mut().filter(|s| {
                                                    s.stamp == stamp
                                                        && !s.picking
                                                        && s.saved.is_none()
                                                        && s.catalog.is_none()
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
                    })
                    .child(
                        Button::new("vnc-prepare-review")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopReviewVnc))
                            .disabled(!actionable || setup.picking || setup.catalog.is_some())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review_native_vnc(stamp, window, cx)
                            })),
                    )
                    .when_some(reviewed, |row, review| {
                        row.child(review.summary.text(active(cx).effective)).child(
                            Button::new("vnc-start-reviewed")
                                .small()
                                .label(tr(cx, UiMessage::NativeDesktopConfirmVnc))
                                .disabled(!actionable)
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| {
                                        if !event.is_keyboard() {
                                            this.start_native_vnc(stamp, window, cx);
                                        }
                                    },
                                )),
                        )
                    })
                    .child(
                        Button::new("vnc-cancel-setup")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopCancel))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_vnc.gate.current(stamp)
                                    && this
                                        .native_vnc
                                        .setup
                                        .as_ref()
                                        .is_some_and(|s| s.stamp == stamp)
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_vnc.setup = None;
                                    cx.notify();
                                }
                            })),
                    ),
            );
        } else if let Some(pending) = &self.native_vnc.pending {
            let stamp = pending.stamp;
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .child(pending.summary.text(active(cx).effective))
                    .when_some(pending.saved.as_ref(), |row, saved| {
                        row.child(format!(
                            "{}{}",
                            tr(cx, UiMessage::NativeDesktopSavedTemplate),
                            saved.label
                        ))
                    })
                    .when_some(pending.prompt.as_ref(), |row, prompt| {
                        row.child(tr(cx, UiMessage::NativeDesktopTlsVerified))
                            .child(Input::new(&prompt.field))
                            .child(
                                Button::new("vnc-submit-password")
                                    .small()
                                    .label(tr(cx, UiMessage::NativeDesktopSubmitPassword))
                                    .disabled(!actionable)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            if !event.is_keyboard() {
                                                this.send_vnc_password(stamp, window, cx);
                                            }
                                        },
                                    )),
                            )
                    })
                    .child(
                        Button::new("vnc-cancel-pending")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopCancelConnection))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .native_vnc
                                    .pending
                                    .as_ref()
                                    .is_some_and(|p| p.stamp == stamp)
                                {
                                    this.native_vnc.cancel_pending(window, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            );
        } else if let Some(id) = self.native_vnc.lane.active() {
            root = root.child(
                div()
                    .flex()
                    .gap_2()
                    .p_2()
                    .child(
                        Button::new("native-vnc-arm")
                            .small()
                            .label(tr(cx, UiMessage::NativeDesktopEnableVncInput))
                            .disabled(!actionable)
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if !event.is_keyboard()
                                    && this.native_vnc.gate.mode == mode
                                    && this.native_vnc.scope_revision == scope_revision
                                    && this.native_vnc.actionable(window, cx)
                                    && !this.native_vnc.busy()
                                    && this.native_vnc.lane.active() == Some(id)
                                    && matches!(
                                        this.native_vnc.lane.status(id, cx),
                                        Some(PaneStatus::Live)
                                    )
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_vnc.bump_scope();
                                    this.native_vnc.lane.activate(id, true, window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("native-vnc-disarm")
                            .small()
                            .ghost()
                            .label(tr(cx, UiMessage::NativeDesktopStopInput))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this.native_vnc.gate.mode == mode
                                    && this.native_vnc.scope_revision == scope_revision
                                    && this.native_vnc.exact_window(window)
                                    && this.native_vnc.lane.active() == Some(id)
                                {
                                    window.invalidate_interaction_scope();
                                    this.native_vnc.bump_scope();
                                    this.native_vnc.lane.disarm_active(window, cx);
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
                    .children(self.native_vnc.lane.active_element()),
            );
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn usage_never_commits_without_current_scope_and_paint() {
        assert_eq!(usage_poll(true, false), UsagePoll::Wait);
        assert_eq!(usage_poll(false, false), UsagePoll::Drop);
        assert_eq!(usage_poll(false, true), UsagePoll::Drop);
        assert_eq!(usage_poll(true, true), UsagePoll::Commit);
    }

    #[::core::prelude::v1::test]
    fn saved_vnc_binding_is_strict_immutable_and_detects_aba() {
        use session_core::external_desktop::Protocol;
        use session_core::profiles::protocol_templates::ProtocolInput;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("protocol-templates.json");
        let mut store = ProtocolStore::at(path).unwrap();
        store.migrate_strict_vnc_v3().unwrap();
        let strict = |label| {
            ProtocolInput::strict_vnc(
                label,
                "192.0.2.7:5900",
                "vnc.example.invalid",
                &"ab".repeat(32),
                StrictVncAccess::ViewOnly,
            )
            .unwrap()
        };
        let row = store.create(strict("strict")).unwrap();
        let external = store
            .create(
                ProtocolInput::external("external", Protocol::Vnc, "192.0.2.7", 5900, None)
                    .unwrap(),
            )
            .unwrap();
        assert!(SavedBinding::select(&store, &external).is_none());
        let saved = SavedBinding::select(&store, &row).unwrap();
        let exact = Summary {
            endpoint: "192.0.2.7:5900".parse().unwrap(),
            identity: "vnc.example.invalid".into(),
            fingerprints: vec![[0xab; 32]],
            access: Access::ViewOnly,
        };
        assert!(saved.current() && saved.matches(&exact));
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            for text in [exact.text(locale), saved.text(locale)] {
                assert!(text.contains("192.0.2.7:5900"));
                assert!(text.contains("vnc.example.invalid"));
                assert!(text.contains(&"ab".repeat(32)));
                assert!(text.contains(UiMessage::NativeDesktopViewOnly.text(locale)));
            }
        }
        assert!(!saved.matches_certificate(&CertificateDer::from(vec![0u8; 3])));
        for wrong in [
            Summary {
                endpoint: "192.0.2.8:5900".parse().unwrap(),
                ..exact.clone()
            },
            Summary {
                identity: "bad.example.invalid".into(),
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
                access: Access::Interactive,
                ..exact.clone()
            },
        ] {
            assert!(!saved.matches(&wrong));
        }
        let changed = store.replace(&row, strict("changed")).unwrap();
        assert!(!saved.current());
        assert!(store.replace(&changed, strict("strict")).unwrap() == row);
        assert!(!saved.current()); // original prepared revision is never rebound
        assert!(saved.matches(&exact)); // equality alone is not current authority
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
    fn ca_picker_rejects_private_multiple_and_overlarge_material() {
        assert!(
            parse_ca_pem("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----").is_none()
        );
        assert!(parse_ca_pem("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----").is_none());
        assert!(parse_ca_pem(&"A".repeat(MAX_CA_PEM_BYTES + 1)).is_none());
    }
}
