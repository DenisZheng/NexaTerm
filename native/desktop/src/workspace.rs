use gpui_kit::prelude::FluentBuilder;
use std::{collections::HashMap, time::Duration};

use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Selectable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        input::InputState,
    },
    *,
};
use session_core::{Target, profiles::ProfileStore};

use crate::{
    split_view::{QuadView, SplitView},
    ssh_view::{Launch, SshView},
    workspace_editor::Document,
    workspace_files::{
        FileState, PendingEditor, RemoteChangeBarrier, Transfer, TransferRetryPrompt,
    },
    workspace_profiles::Profiles,
};

// Activation gate, NOT a user preference or configurable feature flag.
// Locked GPUI batches focus transitions until paint. A synchronous
// focus/modal/drag lifecycle epoch must be available and covered by
// cross-platform tests before enabling the credential dispatch bridge.
pub(crate) const EPHEMERAL_PROXY_LAUNCH_PROVEN: bool = false;

mod ai_ui;
mod command_library_ui;
mod docker_inventory_ui;
mod external_desktop_ui;
mod global_search;
mod group_connect;
mod grow_split;
mod hotkeys;
mod jump_ui;
mod local_forward_ui;
mod local_profiles_ui;
mod macros_ui;
mod mixed_saved_ui;
pub(crate) use mixed_saved_ui::MixedLayoutWitness;
mod monitor;
mod move_split;
mod multi_exec;
mod network_diagnostic_ui;
mod pane_modal;
pub(crate) use pane_modal::PaneModalToken;
#[cfg(feature = "native-rdp-preview")]
mod native_rdp_ui;
#[cfg(feature = "native-vnc-preview")]
mod native_vnc_ui;
mod protocol_catalog_ui;
mod scheduled_inventory_ui;
mod serial_terminal;
mod settings_hub;
mod snapshot_close_ledger;
mod snapshots;
mod startup_settings;
mod telnet_ui;
mod terminal_display_ui;
mod vault_ui;
#[cfg(windows)]
mod windows_subsystem;
mod x11_ui;

use settings_hub::UiSettingsDialog;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeDesktopSurface {
    Terminal,
    Rdp,
    Vnc,
    Conflict,
}

fn native_desktop_surface(rdp_visible: bool, vnc_visible: bool) -> NativeDesktopSurface {
    use NativeDesktopSurface::{Conflict, Rdp, Terminal, Vnc};
    match (rdp_visible, vnc_visible) {
        (false, false) => Terminal,
        (true, false) => Rdp,
        (false, true) => Vnc,
        (true, true) => Conflict,
    }
}

#[cfg(any(feature = "native-rdp-preview", feature = "native-vnc-preview"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeDesktopLane {
    Rdp,
    Vnc,
}

// Close the visible lane first; only once it leaves may a hidden lane
// enter to show its exact cleanup receipts. Never preempt a visible lane.
#[cfg(any(feature = "native-rdp-preview", feature = "native-vnc-preview"))]
fn native_desktop_close_order(vnc_visible: bool) -> [NativeDesktopLane; 2] {
    use NativeDesktopLane::{Rdp, Vnc};
    if vnc_visible { [Vnc, Rdp] } else { [Rdp, Vnc] }
}

#[cfg(all(test, feature = "native-rdp-preview", feature = "native-vnc-preview"))]
#[::core::prelude::v1::test]
fn mixed_native_desktop_close_never_preempts_visible_lane() {
    use NativeDesktopLane::{Rdp, Vnc};
    assert_eq!(native_desktop_close_order(true), [Vnc, Rdp]);
    assert_eq!(native_desktop_close_order(false), [Rdp, Vnc]);
}

#[cfg(all(test, feature = "native-rdp-preview", feature = "native-vnc-preview"))]
#[::core::prelude::v1::test]
fn mixed_native_desktop_admission_requires_terminal_surface() {
    use NativeDesktopSurface::{Conflict, Rdp, Terminal, Vnc};
    // A suspended/hidden lane cannot claim another foreground surface.
    assert_eq!(native_desktop_surface(false, false), Terminal);
    assert_eq!(native_desktop_surface(true, false), Rdp);
    assert_eq!(native_desktop_surface(false, true), Vnc);
    assert_eq!(native_desktop_surface(true, true), Conflict);
    // Entry guard and ordinary routes require Terminal; neither owner
    // nor the contradictory state is an eligible replacement recipient.
    for (rdp, vnc) in [(true, false), (false, true), (true, true)] {
        assert_ne!(native_desktop_surface(rdp, vnc), Terminal);
    }
}

pub(crate) struct Workspace {
    pub(crate) profiles: Profiles,
    group_connect: group_connect::BatchUi,
    forwarding: local_forward_ui::ForwardUi,
    command_panel: Option<command_library_ui::CommandPanel>,
    snapshot_panel: Option<snapshots::SnapshotPanel>,
    snapshot_notice: Option<String>,
    snapshot_recorder: Option<snapshots::AutoRecorder>,
    snapshot_write_seq: u128,
    snapshot_final_close: Option<snapshots::FinalClose>,
    monitor_panel: Option<monitor::MonitorPanel>,
    network_diagnostic: network_diagnostic_ui::DiagnosticUi,
    docker_inventory: docker_inventory_ui::DockerUi,
    scheduled_inventory: scheduled_inventory_ui::ScheduledUi,
    vault_ui: vault_ui::VaultUi,
    macro_ui: macros_ui::MacroUi,
    ai_ui: ai_ui::AiUi,
    display_settings: terminal_display_ui::DisplayUi,
    ui_settings_dialog: Option<UiSettingsDialog>,
    settings_notice: Option<crate::localization::UiMessage>,
    telnet_setup: Option<telnet_ui::TelnetSetup>,
    local_profiles_setup: Option<local_profiles_ui::LocalProfilesSetup>,
    local_template_commit: Option<local_profiles_ui::TemplateCommit>,
    protocol_template_commit: Option<protocol_catalog_ui::ProtocolCommit>,
    protocol_catalog: Option<protocol_catalog_ui::ProtocolCatalogPanel>,
    #[cfg(target_os = "linux")]
    x11_setup: Option<x11_ui::X11Setup>,
    external_desktop: Option<external_desktop_ui::ExternalDesktopPanel>,
    #[cfg(feature = "native-rdp-preview")]
    native_rdp: native_rdp_ui::RdpWorkspace,
    #[cfg(feature = "native-vnc-preview")]
    native_vnc: native_vnc_ui::VncWorkspace,
    restore_lane: crate::ssh_view::RestoreLane,
    quick_search: Option<global_search::SearchDraft>,
    multi_exec: Option<multi_exec::Draft>,
    multi_exec_receipt: Option<std::rc::Rc<multi_exec::Receipt>>,
    command_history_stamp: session_core::profiles::command_history::SessionStamp,
    tabs: Vec<Tab>,
    grow: Option<grow_split::GrowDraft>,
    moving: Option<move_split::MoveDraft>,
    serial: Option<serial_terminal::SerialPanel>,
    #[cfg(windows)]
    wsl: Option<windows_subsystem::WslPanel>,
    ordinals: HashMap<String, usize>,
    next_tab: u64,
    active_tab: Option<TabId>,
    pub(crate) show_files: bool,
    pub(crate) files: HashMap<EntityId, FileState>,
    pub(crate) transfers: Vec<Transfer>,
    pub(crate) transfer_paused: bool,
    pub(crate) next_transfer: usize,
    pub(crate) transfer_retry: Option<TransferRetryPrompt>,
    pub(crate) next_transfer_retry_nonce: u64,
    pub(crate) choosing_transfer_path: bool,
    #[cfg(windows)]
    pub(crate) external_copy_busy: bool,
    #[cfg(windows)]
    pub(crate) external_copy_notice: Option<String>,
    pub(crate) files_context: u64,
    pane_modal: pane_modal::PaneModalGate,
    pub(crate) documents: HashMap<EntityId, Entity<Document>>,
    pub(crate) shown_editor: Option<EntityId>,
    pub(crate) pending_editor: Option<PendingEditor>,
    close_notice: Option<Close>,
    closing: Option<Close>,
    closing_wait: bool,
    close_epoch: u64,
}

// 运行期标签身份不随分屏容器替换，也不写入恢复文件。
#[derive(Clone, Copy, PartialEq, Eq)]
struct TabId(u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    Tab(TabId),
    Pane(PaneClose),
    Editor(EntityId),
    Window,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseBlock {
    EditorSave,
    #[cfg(windows)]
    ExternalCopy,
    RemotePending,
    RemoteUnknown,
    BatchReceipt,
    TreeReceipt,
    TransferReceipt,
    OutputLog,
    SpecialKey,
    ForwardActive,
    ForwardUnknown,
}

enum ReceiptView {
    Transfers,
    Files { tab: TabId, owner: EntityId },
}

// The close notice is a reviewed action for one exact epoch, target and reason.
// Resolve the current Files owner only after validating those three fields.
fn close_receipt_view(
    expected: (u64, Close, CloseBlock),
    current: (u64, Option<Close>, Option<CloseBlock>),
    resolve: impl FnOnce(RemoteChangeBarrier) -> Option<(TabId, EntityId)>,
) -> Option<ReceiptView> {
    let (epoch, target, reason) = expected;
    if current != (epoch, Some(target), Some(reason)) {
        return None;
    }
    let barrier = match reason {
        CloseBlock::TransferReceipt => return Some(ReceiptView::Transfers),
        CloseBlock::BatchReceipt => RemoteChangeBarrier::BatchReceipt,
        CloseBlock::TreeReceipt => RemoteChangeBarrier::TreeReceipt,
        CloseBlock::RemoteUnknown => RemoteChangeBarrier::Unknown,
        _ => return None,
    };
    let (tab, owner) = resolve(barrier)?;
    Some(ReceiptView::Files { tab, owner })
}

// Count is part of the layout snapshot: 4→3 keeps the view entity.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneClose {
    tab_id: TabId,
    split_id: EntityId,
    owner: EntityId,
    count: usize,
}

struct Tab {
    id: TabId,
    title: String,
    split_titles: Option<[String; 2]>,
    quad_closed_slot: Option<usize>,
    quad_addresses: Option<[String; 4]>,
    promoted_slots: Option<[usize; 2]>,
    panes: Vec<Entity<SshView>>,
    active: EntityId,
    view: TerminalTab,
    focus_hooks: Vec<Subscription>,
}

// 旧焦点回调只认仍在原标签内的实体，不能命中同一位置的新窗格。
fn update_pane_focus(
    active: &mut EntityId,
    owner: EntityId,
    members: impl IntoIterator<Item = EntityId>,
    before_change: impl FnOnce(),
) -> bool {
    if *active == owner || !members.into_iter().any(|member| member == owner) {
        return false;
    }
    before_change();
    *active = owner;
    true
}

fn close_pane_index(
    expected_split: EntityId,
    current_split: EntityId,
    panes: &[EntityId],
    owner: EntityId,
    required: usize,
) -> Option<usize> {
    if expected_split != current_split || panes.len() != required {
        return None;
    }
    panes.iter().position(|member| *member == owner)
}

enum TerminalTab {
    One(Entity<SshView>),
    Split(Entity<SplitView>),
    Quad(Entity<QuadView>),
}

impl Tab {
    fn pane_slot(&self, index: usize) -> usize {
        if let Some(slots) = self.promoted_slots {
            return slots[index];
        }
        index + usize::from(self.quad_closed_slot.is_some_and(|closed| index >= closed))
    }

    fn view(&self) -> AnyElement {
        match &self.view {
            TerminalTab::One(view) => view.clone().into_any_element(),
            TerminalTab::Split(view) => view.clone().into_any_element(),
            TerminalTab::Quad(view) => view.clone().into_any_element(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct TemporaryTicket {
    tab: TabId,
    owner: EntityId,
    context: u64,
    close_epoch: u64,
    generation: u64,
    profile: session_core::profiles::Profile,
}
impl TemporaryTicket {
    pub(crate) fn profile(&self) -> &session_core::profiles::Profile {
        &self.profile
    }

    fn matches_owner(&self, tab: TabId, owner: EntityId, context: u64, close_epoch: u64) -> bool {
        self.tab == tab
            && self.owner == owner
            && self.context == context
            && self.close_epoch == close_epoch
    }
}
impl Workspace {
    pub(crate) fn temporary_ticket(&self, cx: &App) -> Option<TemporaryTicket> {
        if !self.allows_open_connection()
            || !self.profiles_visible()
            || self.shown_editor.is_some()
            || self.close_notice.is_some()
        {
            return None;
        }
        let tab = self.active()?;
        let p = self.active_pane()?;
        let (generation, profile) = p.read(cx).temporary_snapshot()?;
        Some(TemporaryTicket {
            tab: tab.id,
            owner: p.entity_id(),
            context: self.files_context,
            close_epoch: self.close_epoch,
            generation,
            profile,
        })
    }
    pub(crate) fn resolve_temporary(
        &self,
        t: &TemporaryTicket,
        cx: &App,
    ) -> Option<Entity<SshView>> {
        if !self.allows_open_connection()
            || !self.profiles_visible()
            || self.shown_editor.is_some()
            || self.close_notice.is_some()
        {
            return None;
        }
        let tab = self.active()?;
        let p = self.active_pane()?;
        (t.matches_owner(tab.id, p.entity_id(), self.files_context, self.close_epoch)
            && p.read(cx).can_promote_temporary(t.generation, &t.profile))
        .then(|| p.clone())
    }
    pub(crate) fn attach_temporary(
        &mut self,
        t: &TemporaryTicket,
        p: &Entity<SshView>,
        saved: session_core::profiles::SavedProfile,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .resolve_temporary(t, cx)
            .as_ref()
            .is_none_or(|current| current.entity_id() != p.entity_id())
            || p.entity_id() != t.owner
        {
            return false;
        }
        let name = saved.profile.label.clone();
        let bound = p.update(cx, |pane, _| {
            pane.promote_temporary(t.generation, &t.profile, saved)
        });
        if bound
            && let Some(tab) = self.tabs.iter_mut().find(|tab| {
                tab.id == t.tab && tab.panes.len() == 1 && tab.panes[0].entity_id() == t.owner
            })
        {
            tab.title = format!("{name} · 已保存终端");
        }
        bound
    }
    pub(crate) fn open_temporary(
        &mut self,
        profile: session_core::profiles::Profile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        if !self.allows_open_connection() || !self.profiles_visible() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "临时会话已变化，请重新选择。",
            ));
        }
        let origin = session_core::profiles::TemporaryOrigin::new(profile.clone())?;
        let pane = cx.new(|cx| SshView::new_temporary(origin, window, cx));
        let ordinal = self.ordinals.entry(profile.label.clone()).or_default();
        *ordinal += 1;
        let title = format!("{} · 临时终端 {}", profile.label, *ordinal);
        self.add(
            title,
            TerminalTab::One(pane),
            profile.initial_dir,
            window,
            cx,
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct OrganizerDragContext {
    workspace: EntityId,
    window: WindowId,
    tab: Option<TabId>,
    pane: Option<EntityId>,
    files_context: u64,
    close_epoch: u64,
}
impl OrganizerDragContext {
    pub(crate) fn window_id(&self) -> WindowId {
        self.window
    }
}
impl Workspace {
    pub(crate) fn organizer_drag_context(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<OrganizerDragContext> {
        if !window.is_window_active()
            || !self.profiles_visible()
            || !self.profiles.selection_idle()
            || !self.allows_open_connection()
            || self.close_notice.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
        {
            return None;
        }
        Some(OrganizerDragContext {
            workspace: cx.entity_id(),
            window: window.window_handle().window_id(),
            tab: self.active_tab,
            pane: self.active_pane().map(Entity::entity_id),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct ProfileTestContext {
    window: WindowId,
    tab: Option<TabId>,
    owner: Option<EntityId>,
    files_context: u64,
    close_epoch: u64,
}
#[cfg(test)]
pub(crate) fn test_profile_import_context(
    files_context: u64,
    close_epoch: u64,
) -> ProfileTestContext {
    ProfileTestContext {
        window: WindowId::from(1),
        tab: None,
        owner: None,
        files_context,
        close_epoch,
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct RestoreScope {
    tab: TabId,
    owner: EntityId,
    context: u64,
    close_epoch: u64,
}

#[cfg(test)]
impl RestoreScope {
    pub(crate) fn fixture(tab: u64, owner: u64, context: u64) -> Self {
        Self {
            tab: TabId(tab),
            owner: EntityId::from(owner),
            context,
            close_epoch: 0,
        }
    }
}

impl Workspace {
    pub(crate) fn restored_scope(&self, owner: EntityId) -> Option<RestoreScope> {
        if !self.allows_open_connection()
            || self.close_notice.is_some()
            || self.quick_search.is_some()
            || self.multi_exec.is_some()
            || self.group_connect.preview_open()
            || self.group_connect.has_active_attempt()
            || self.serial.is_some()
            || self.wsl_selecting()
            || self.grow.is_some()
            || self.moving.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
            || !self.profiles.selection_idle()
        {
            return None;
        }
        let tab = self.active()?;
        if tab.active != owner || !tab.panes.iter().any(|p| p.entity_id() == owner) {
            return None;
        }
        Some(RestoreScope {
            tab: tab.id,
            owner,
            context: self.files_context,
            close_epoch: self.close_epoch,
        })
    }

    pub(crate) fn verify_restored_scope(
        &self,
        scope: RestoreScope,
        saved: &session_core::profiles::SavedProfile,
    ) -> bool {
        self.restored_scope(scope.owner) == Some(scope)
            && self
                .profiles
                .verify_profile_selection(std::slice::from_ref(saved))
                .is_ok()
    }
}

impl Workspace {
    /// Limit any private MCP monitor review to one actually active single-pane
    /// SSH view; the profile panel itself does not establish a terminal owner.
    pub(crate) fn mcp_monitor_pane(&self, window: &Window) -> Option<Entity<SshView>> {
        self.profile_test_context(window)?;
        if self.native_desktop_visible()
            || self.snapshot_panel.is_some()
            || self.forwarding.panel_open()
            || self.monitor_panel.is_some()
            || self.network_diagnostic.panel_open()
            || self.docker_inventory.panel_open()
            || self.scheduled_inventory.panel_open()
            || self.vault_ui.panel_open()
            || self.macro_ui.panel_open()
            || self.ai_ui.panel_open()
            || self.display_settings.panel_open()
            || self.group_connect.preview_open()
            || self.group_connect.has_active_attempt()
            || self.serial.is_some()
            || self.wsl_selecting()
            || self.grow.is_some()
            || self.moving.is_some()
        {
            return None;
        }
        let tab = self.active()?;
        let TerminalTab::One(view) = &tab.view else {
            return None;
        };
        let pane = self.active_pane()?;
        (tab.panes.len() == 1 && view.entity_id() == pane.entity_id()).then(|| pane.clone())
    }

    /// Revoke before an app-owned recipient, layout or overlay mutation.
    /// A repaint/notify by itself is not such a transition. This never
    /// acquires authority or rearms an existing worker witness.
    pub(crate) fn invalidate_owner_transition(&mut self, window: &Window) {
        window.invalidate_interaction_scope();
        self.revoke_mcp_live_monitor();
    }

    pub(crate) fn profile_test_context(&self, window: &Window) -> Option<ProfileTestContext> {
        if !window.is_window_active() {
            return None;
        }
        self.profile_import_context(window)
    }

    // The native file picker may temporarily deactivate its owning window.
    // Keep its window/pane/visibility/close identity, not its active flag.
    pub(crate) fn profile_import_context(&self, window: &Window) -> Option<ProfileTestContext> {
        if !self.profiles_visible()
            || !self.allows_open_connection()
            || self.close_notice.is_some()
            || self.shown_editor.is_some()
            || self.quick_search.is_some()
            || self.multi_exec.is_some()
            || self.pending_editor.is_some()
            || self.choosing_transfer_path
        {
            return None;
        }
        Some(ProfileTestContext {
            window: window.window_handle().window_id(),
            tab: self.active_tab,
            owner: self.active_pane().map(Entity::entity_id),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        })
    }
}

impl Workspace {
    pub fn new(launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            profiles: Profiles::new(ProfileStore::open(), window, cx),
            group_connect: group_connect::BatchUi::default(),
            forwarding: Default::default(),
            command_panel: None,
            snapshot_panel: None,
            snapshot_notice: None,
            snapshot_recorder: None,
            snapshot_write_seq: 0,
            snapshot_final_close: None,
            monitor_panel: None,
            network_diagnostic: Default::default(),
            docker_inventory: Default::default(),
            scheduled_inventory: Default::default(),
            vault_ui: Default::default(),
            macro_ui: Default::default(),
            ai_ui: Default::default(),
            display_settings: Default::default(),
            ui_settings_dialog: None,
            settings_notice: None,
            telnet_setup: None,
            local_profiles_setup: None,
            local_template_commit: None,
            protocol_template_commit: None,
            protocol_catalog: None,
            #[cfg(target_os = "linux")]
            x11_setup: None,
            external_desktop: None,
            #[cfg(feature = "native-rdp-preview")]
            native_rdp: Default::default(),
            #[cfg(feature = "native-vnc-preview")]
            native_vnc: Default::default(),
            restore_lane: Default::default(),
            quick_search: None,
            multi_exec: None,
            multi_exec_receipt: None,
            command_history_stamp: Default::default(),
            tabs: Vec::new(),
            grow: None,
            moving: None,
            serial: None,
            #[cfg(windows)]
            wsl: None,
            ordinals: HashMap::new(),
            next_tab: 0,
            active_tab: None,
            show_files: false,
            files: HashMap::new(),
            transfers: Vec::new(),
            transfer_paused: false,
            next_transfer: 0,
            transfer_retry: None,
            next_transfer_retry_nonce: 0,
            choosing_transfer_path: false,
            #[cfg(windows)]
            external_copy_busy: false,
            #[cfg(windows)]
            external_copy_notice: None,
            files_context: 0,
            pane_modal: Default::default(),
            documents: HashMap::new(),
            shown_editor: None,
            pending_editor: None,
            close_notice: None,
            closing: None,
            closing_wait: false,
            close_epoch: 0,
        };
        match launch {
            Launch::Workspace => this.restore_normal_startup(window, cx),
            Launch::Ssh(target) => {
                let title = target.address.clone();
                this.open(target, title, None, window, cx);
            }
            Launch::Split([a, b]) => {
                this.open_split([(a, None), (b, None)], window, cx);
            }
            _ => {}
        }
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                #[cfg(feature = "native-rdp-preview")]
                this.deactivate_native_rdp(window, cx);
                #[cfg(feature = "native-vnc-preview")]
                this.deactivate_native_vnc(window, cx);
                this.retire_final_snapshot_close_review(cx);
                this.close_ui_settings(window, cx);
                this.profiles.invalidate_organizer_drag();
                this.invalidate_profile_test(window, cx);
                this.retire_ephemeral_proxy_draft(cx);
                this.retire_vault_window(window, cx);
                this.suspend_macro(window, cx);
                this.invalidate_ai_review(window, cx);
                this.cancel_pending_jump_reviews(cx);
                for pane in this.panes() {
                    pane.update(cx, |pane, cx| {
                        pane.retire_ephemeral_proxy_attempt(window, cx)
                    });
                }
                this.cancel_pending_telnet_reviews(cx);
                this.cancel_pending_x11_reviews(cx);
                this.retire_x11_on_deactivate(window, cx);
                this.telnet_setup = None;
                this.protocol_catalog = None;
                this.retire_local_profiles_on_deactivate(window, cx);
                this.retire_external_setup(window, cx);
                this.invalidate_multi_exec(cx);
                this.invalidate_command_review(cx);
                this.snapshot_panel = None;
                this.monitor_panel = None;
                this.suspend_network_diagnostic(window, cx);
                this.suspend_docker_inventory(window, cx);
                this.suspend_scheduled_inventory(window, cx);
                this.clear_forward_secret(window, cx);
                cx.notify();
            }
        })
        .detach();
        #[cfg(any(feature = "native-rdp-preview", feature = "native-vnc-preview"))]
        {
            cx.observe_window_visibility(window, |this, visibility, window, cx| {
                if !visibility.is_visible() {
                    #[cfg(feature = "native-rdp-preview")]
                    this.deactivate_native_rdp(window, cx);
                    #[cfg(feature = "native-vnc-preview")]
                    this.deactivate_native_vnc(window, cx);
                }
            })
            .detach();
            cx.observe_window_bounds(window, |this, window, cx| {
                #[cfg(feature = "native-rdp-preview")]
                this.deactivate_native_rdp(window, cx);
                #[cfg(feature = "native-vnc-preview")]
                this.deactivate_native_vnc(window, cx);
            })
            .detach();
        }
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                if this
                    .update_in(cx, |this, window, cx| {
                        #[cfg(feature = "native-rdp-preview")]
                        this.poll_native_rdp(window, cx);
                        #[cfg(feature = "native-vnc-preview")]
                        this.poll_native_vnc(window, cx);
                        this.poll_pane_modal(window, cx);
                        this.poll_ui_settings(window, cx);
                        this.poll_files(window, cx);
                        this.poll_editors(window, cx);
                        this.poll_saved_ready(cx);
                        if !cx.has_active_drag() {
                            this.profiles.invalidate_active_organizer_drag();
                        }
                        this.poll_global_search(window, cx);
                        this.poll_profile_test(window, cx);
                        this.poll_mobaxterm_import(window, cx);
                        this.poll_portable_backup(window, cx);
                        this.poll_multi_exec(window, cx);
                        this.poll_group_connect(window, cx);
                        if !this.native_desktop_visible() {
                            this.poll_snapshot_recorder(cx);
                        }
                        this.poll_monitor(window, cx);
                        this.poll_network_diagnostic(window, cx);
                        this.poll_docker_inventory(window, cx);
                        this.poll_scheduled_inventory(window, cx);
                        this.poll_forwarding(cx);
                        this.poll_command_library(window, cx);
                        this.poll_vault(window, cx);
                        this.poll_macro(window, cx);
                        this.poll_ai(window, cx);
                        this.poll_telnet_setup(window, cx);
                        this.poll_protocol_catalog(window, cx);
                        this.poll_local_template_commit(window, cx);
                        this.poll_protocol_commit(window, cx);
                        this.poll_local_profiles_setup(window, cx);
                        this.poll_x11_setup(window, cx);
                        this.poll_external_desktop(window, cx);
                        // A closing pane's log writer may finish without a new terminal frame.
                        // Refresh the close-barrier receipt while it exists.
                        if this.close_notice.is_some_and(|target| {
                            matches!(
                                this.close_state(target, cx).0,
                                Some(CloseBlock::OutputLog | CloseBlock::SpecialKey)
                            )
                        }) {
                            cx.notify();
                        }
                        this.poll_final_snapshot_close(window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| {
                    // Repeated OS close cannot mutate an existing final review
                    // or dirty/transfer confirmation.
                    if this.snapshot_final_close.is_some() || this.closing.is_some() {
                        return false;
                    }
                    if !this.window_close_preflight(window, cx)
                        || !this.guard_close(Close::Window, window, cx)
                    {
                        return false;
                    }
                    this.begin_window_snapshot_close(snapshots::WindowConsent::Clean, window, cx)
                })
                .unwrap_or(true)
        });
        this
    }

    /// The existing OS close preflight, shared by clean close, previously
    /// confirmed dirty/transfer close, and final receipt recheck.
    fn window_close_preflight(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.invalidate_owner_transition(window);
        #[cfg(any(feature = "native-rdp-preview", feature = "native-vnc-preview"))]
        for lane in native_desktop_close_order(self.native_vnc_visible()) {
            match lane {
                NativeDesktopLane::Rdp =>
                {
                    #[cfg(feature = "native-rdp-preview")]
                    if !self.guard_native_rdp_window_close(window, cx) {
                        return false;
                    }
                }
                NativeDesktopLane::Vnc =>
                {
                    #[cfg(feature = "native-vnc-preview")]
                    if !self.guard_native_vnc_window_close(window, cx) {
                        return false;
                    }
                }
            }
        }
        if !self.guard_protocol_commit_close(cx) {
            return false;
        }
        if !self.guard_local_template_commit_close(cx) {
            return false;
        }
        self.close_ui_settings(window, cx);
        if !self.guard_portable_backup_close(window, cx) {
            return false;
        }
        self.retire_mobaxterm_import(cx);
        self.cancel_pending_telnet_reviews(cx);
        self.cancel_pending_x11_reviews(cx);
        self.retire_x11_setup(window, cx);
        self.telnet_setup = None;
        self.protocol_catalog = None;
        self.retire_local_profiles_setup(window, cx);
        if !self.guard_macro_close(window, cx) {
            return false;
        }
        if !self.guard_external_desktop_close(cx) {
            return false;
        }
        let ai_clear = self.guard_ai_close(window, cx);
        let vault_clear = self.guard_vault_close(window, cx);
        if !ai_clear || !vault_clear {
            return false;
        }
        if !self.guard_display_settings_close(cx) || !self.guard_command_library_close(cx) {
            return false;
        }
        for pane in self.panes() {
            pane.update(cx, |pane, cx| pane.clear_auth_prompt(window, cx));
        }
        self.poll_saved_ready(cx);
        self.close_global_search_on_window_close(window, cx);
        self.invalidate_profile_test(window, cx);
        self.close_multi_exec_on_window_close(window, cx);
        self.snapshot_panel = None;
        self.monitor_panel = None;
        self.suspend_network_diagnostic(window, cx);
        self.suspend_docker_inventory(window, cx);
        self.suspend_scheduled_inventory(window, cx);
        self.clear_forward_secret(window, cx);
        self.pause_group_on_window_close(window, cx);
        true
    }

    pub(crate) fn open(
        &mut self,
        target: Target,
        title: String,
        initial_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.native_desktop_visible() {
            return;
        }
        let ordinal = self.ordinals.entry(title.clone()).or_default();
        *ordinal += 1;
        let title = format!("{title} · 终端 {ordinal}");
        let pane = cx.new(|cx| SshView::new(target, "", true, Default::default(), window, cx));
        self.add(title, TerminalTab::One(pane), initial_dir, window, cx);
    }

    fn open_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allows_open_connection() {
            return;
        }
        let ordinal = self.ordinals.entry("本地终端".to_owned()).or_default();
        *ordinal += 1;
        let title = format!("本地终端 {}", ordinal);
        let pane = cx.new(|cx| SshView::new_local(window, cx));
        self.add(title, TerminalTab::One(pane), None, window, cx);
    }

    pub(crate) fn open_split(
        &mut self,
        [(a, dir_a), (b, dir_b)]: [(Target, Option<String>); 2],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.allows_open_connection() {
            return;
        }
        let titles = [a.address.clone(), b.address.clone()];
        let view = cx.new(|cx| SplitView::new([a, b], window, cx));
        self.add_with_dirs(
            "双窗格 SSH".into(),
            TerminalTab::Split(view),
            [dir_a, dir_b],
            window,
            cx,
        );
        self.tabs.last_mut().expect("刚打开的标签").split_titles = Some(titles);
    }

    pub(crate) fn open_quad(
        &mut self,
        plan: session_core::profiles::QuadTargets,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.allows_open_connection() {
            return;
        }
        let [(a, da), (b, db), (c, dc), (d, dd)] = plan;
        let addresses = [&a, &b, &c, &d].map(|target| target.address.clone());
        let quad = cx.new(|cx| QuadView::new([a, b, c, d], window, cx));
        self.add_with_dirs(
            "四窗格 SSH".into(),
            TerminalTab::Quad(quad),
            [da, db, dc, dd],
            window,
            cx,
        );
        self.tabs.last_mut().expect("刚打开的标签").quad_addresses = Some(addresses);
    }

    // Bind the snapshot only at a synchronous saved-profile launch; CLI
    // and unsaved local/serial/WSL starts never have a saved origin.
    pub(crate) fn saved_launch_marker(&self) -> u64 {
        self.next_tab
    }

    pub(crate) fn bind_last_saved_launch(
        &self,
        marker: u64,
        expected: &[session_core::profiles::SavedProfile],
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tabs.last().filter(|tab| {
            tab.id == TabId(marker)
                && marker.checked_add(1) == Some(self.next_tab)
                && Some(tab.id) == self.active_tab
                && tab.panes.len() == expected.len()
        }) {
            for (pane, saved) in tab.panes.iter().zip(expected) {
                pane.update(cx, |pane, _| pane.bind_saved_origin(saved.clone()));
            }
        }
    }

    fn poll_saved_ready(&mut self, cx: &mut Context<Self>) {
        let receipts = self
            .panes()
            .into_iter()
            .filter_map(|pane| pane.update(cx, |pane, _| pane.take_saved_ready()))
            .collect();
        self.profiles.record_saved_ready(receipts, cx);
    }

    pub(crate) fn profiles_visible(&self) -> bool {
        !self.native_desktop_visible()
            && !self.macro_ui.panel_open()
            && !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.command_panel.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.forwarding.panel_open()
            && !self.group_connect.preview_open()
            && !self.show_files
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
    }

    fn add(
        &mut self,
        title: String,
        view: TerminalTab,
        initial_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_with_dirs(title, view, [initial_dir], window, cx);
    }

    fn add_with_dirs<const N: usize>(
        &mut self,
        title: String,
        view: TerminalTab,
        initial_dirs: [Option<String>; N],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_owner_transition(window);
        self.cancel_pending_telnet_reviews(cx);
        self.cancel_pending_x11_reviews(cx);
        self.retire_x11_setup(window, cx);
        self.telnet_setup = None;
        self.protocol_catalog = None;
        self.retire_local_profiles_setup(window, cx);
        self.retire_external_setup(window, cx);
        let panes = match &view {
            TerminalTab::One(pane) => vec![pane.clone()],
            TerminalTab::Split(split) => split.read(cx).panes().to_vec(),
            TerminalTab::Quad(quad) => quad.read(cx).panes().cloned().collect(),
        };
        assert_eq!(panes.len(), N);
        let tab_id = TabId(self.next_tab);
        self.next_tab = self
            .next_tab
            .checked_add(1)
            .expect("workspace tab ID exhausted");
        let mut tab = Tab {
            id: tab_id,
            title,
            split_titles: None,
            quad_closed_slot: None,
            quad_addresses: None,
            promoted_slots: None,
            active: panes[0].entity_id(),
            panes,
            view,
            focus_hooks: Vec::new(),
        };
        for (pane, initial_dir) in tab.panes.iter().zip(initial_dirs) {
            tab.focus_hooks
                .push(self.register_pane(tab_id, pane, initial_dir, window, cx));
        }
        #[cfg(windows)]
        {
            self.wsl = None;
        }
        self.serial = None;
        self.profiles.clear_split_selection();
        self.grow = None;
        self.moving = None;
        self.tabs.push(tab);
        self.active_tab = Some(tab_id);
        self.shown_editor = None;
        self.advance_files_context();
        self.show_files = false;
        cx.notify();
    }

    fn register_pane(
        &mut self,
        tab_id: TabId,
        pane: &Entity<SshView>,
        initial_dir: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let workspace = cx.entity().downgrade();
        let window_id = window.window_handle().window_id();
        pane.update(cx, |pane, _| {
            pane.bind_pane_modal_workspace(workspace, window_id);
        });
        if pane.read(cx).is_ssh() {
            let jump = cx.new(|cx| InputState::new(window, cx).placeholder("远程绝对路径"));
            self.files
                .insert(pane.entity_id(), FileState::new(initial_dir, jump));
        }
        Self::bind_pane_focus(tab_id, pane, window, cx)
    }

    fn bind_pane_focus(
        tab_id: TabId,
        pane: &Entity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let focus = pane.read(cx).focus_handle();
        let owner = pane.entity_id();
        cx.on_focus(&focus, window, move |this, window, cx| {
            if this.active_tab == Some(tab_id)
                && let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id == tab_id)
                && update_pane_focus(
                    &mut tab.active,
                    owner,
                    tab.panes.iter().map(Entity::entity_id),
                    || window.invalidate_interaction_scope(),
                )
            {
                this.advance_files_context();
                cx.notify();
            }
        })
    }

    fn active(&self) -> Option<&Tab> {
        if self.native_desktop_visible() {
            return None;
        }
        self.tabs.iter().find(|tab| Some(tab.id) == self.active_tab)
    }

    pub(crate) fn begin_pane_modal(
        &mut self,
        owner: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneModalToken> {
        if !window.is_window_active()
            || window.has_active_dialog(cx)
            || self.ui_settings_dialog.is_some()
            || self
                .active()
                .is_none_or(|tab| !tab.panes.iter().any(|pane| pane.entity_id() == owner))
        {
            return None;
        }
        let window_id = window.window_handle().window_id();
        // The caller creates its dialog synchronously after this method.
        // Reconcile a previous programmatic close only when the actual
        // window has no active dialog, not merely on focus/owner change.
        self.pane_modal.reconcile(window_id, true);
        self.invalidate_owner_transition(window);
        let token = self.pane_modal.begin(owner, window_id)?;
        // Do not read/update the SshView: its button listener owns that
        // entity during this callback. Retain accepted transfers/receipts,
        // but invalidate stale unadmitted Files review/selection tickets.
        self.advance_files_context();
        cx.notify();
        Some(token)
    }

    fn poll_pane_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let window_id = window.window_handle().window_id();
        let no_active_dialog = !window.has_active_dialog(cx);
        if self.pane_modal.reconcile(window_id, no_active_dialog) {
            cx.notify();
        }
    }

    pub(crate) fn active_title(&self) -> Option<String> {
        self.active().map(|tab| match tab.view {
            TerminalTab::One(_) => tab.title.clone(),
            TerminalTab::Split(_) | TerminalTab::Quad(_) => {
                const LABELS: [&str; 4] = ["窗格 A", "窗格 B", "窗格 C", "窗格 D"];
                let label = tab
                    .panes
                    .iter()
                    .position(|pane| pane.entity_id() == tab.active)
                    .map(|i| tab.pane_slot(i))
                    .and_then(|i| LABELS.get(i))
                    .copied()
                    .unwrap_or("窗格");
                format!("{} · {label}", tab.title)
            }
        })
    }

    pub(crate) fn active_pane(&self) -> Option<&Entity<SshView>> {
        let tab = self.active()?;
        tab.panes.iter().find(|pane| pane.entity_id() == tab.active)
    }

    pub(crate) fn panes(&self) -> Vec<Entity<SshView>> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.panes.iter().cloned())
            .collect()
    }

    fn switch(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_desktop_visible() {
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == id) {
            return;
        }
        if self.active_tab != Some(id) {
            self.invalidate_owner_transition(window);
            self.retire_ephemeral_proxy_draft(cx);
            self.close_ui_settings(window, cx);
            for pane in self.panes() {
                pane.update(cx, |p, cx| {
                    p.invalidate_special_review();
                    p.invalidate_display_review();
                    if p.invalidate_live_search() | p.invalidate_select_all() {
                        cx.notify();
                    }
                });
            }
            self.suspend_macro(window, cx);
            self.cancel_pending_jump_reviews(cx);
            for pane in self.panes() {
                pane.update(cx, |pane, cx| {
                    pane.retire_ephemeral_proxy_attempt(window, cx)
                });
            }
            self.cancel_pending_telnet_reviews(cx);
            self.cancel_pending_x11_reviews(cx);
            self.retire_x11_setup(window, cx);
            self.telnet_setup = None;
            self.protocol_catalog = None;
            self.retire_local_profiles_setup(window, cx);
            self.retire_external_setup(window, cx);
            self.retire_vault_pane(cx);
            self.invalidate_ai_review(window, cx);
            self.grow = None;
            self.moving = None;
            self.advance_files_context();
            self.shown_editor = None;
        }
        self.active_tab = Some(id);
        if !self
            .active_pane()
            .is_some_and(|pane| pane.read(cx).is_ssh())
        {
            self.show_files = false;
        }
        if let Some(editor) = self
            .shown_editor
            .and_then(|owner| self.documents.get(&owner))
        {
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        } else if let Some(pane) = self.active_pane() {
            pane.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn show_editor(
        &mut self,
        owner: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing.is_none()
            && self
                .active_pane()
                .is_some_and(|pane| pane.entity_id() == owner)
            && let Some(editor) = self.documents.get(&owner).cloned()
        {
            if self.shown_editor != Some(owner) {
                self.invalidate_owner_transition(window);
                self.advance_files_context();
                self.shown_editor = Some(owner);
            }
            let presentation = self.files_context;
            editor.update(cx, |editor, cx| editor.present(presentation, window, cx));
            cx.notify();
        }
    }

    /// Reload/discard must be bound to the active, visible document presentation.
    /// The context advances on hide/show, tab and pane changes, and close intent.
    pub(crate) fn editor_presentation(&self, owner: EntityId) -> Option<u64> {
        (self.closing.is_none()
            && self.shown_editor == Some(owner)
            && self
                .active_pane()
                .is_some_and(|pane| pane.entity_id() == owner))
        .then_some(self.files_context)
    }

    /// UI events can arrive before the next polling tick. Require the exact
    /// currently displayed document entity when accepting a destructive draft
    /// confirmation, even if an old entity is still held by GPUI.
    pub(crate) fn editor_presentation_for_document(
        &self,
        owner: EntityId,
        document: EntityId,
    ) -> Option<u64> {
        (self.documents.get(&owner)?.entity_id() == document)
            .then(|| self.editor_presentation(owner))
            .flatten()
    }

    fn hide_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_editor.is_some() {
            self.invalidate_owner_transition(window);
            self.shown_editor = None;
            self.advance_files_context();
        }
        if let Some(pane) = self.active_pane() {
            pane.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    fn close_editor(&mut self, owner: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.documents.contains_key(&owner) {
            self.invalidate_owner_transition(window);
        }
        self.documents.remove(&owner);
        if self.shown_editor == Some(owner) {
            self.hide_editor(window, cx);
        }
        cx.notify();
    }

    fn close_tab(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        self.invalidate_owner_transition(window);
        self.suspend_macro(window, cx);
        self.poll_saved_ready(cx);
        let tab = self.tabs.remove(index);
        for pane in &tab.panes {
            self.release_pane(pane, window, cx);
        }
        if self.active_tab == Some(id) {
            self.active_tab = None;
            if let Some(tab) = self.tabs.get(index.min(self.tabs.len().saturating_sub(1))) {
                self.switch(tab.id, window, cx);
            } else {
                self.show_files = false;
            }
        }
        cx.notify();
    }

    fn release_pane(
        &mut self,
        pane: &Entity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_owner_transition(window);
        pane.read(cx).revoke_mcp_monitor();
        if let Some(receipt) = pane.update(cx, |pane, _| pane.take_saved_ready()) {
            self.profiles.record_saved_ready(vec![receipt], cx);
        }
        pane.update(cx, |pane, cx| pane.retire_from_workspace(window, cx));
        let owner = pane.entity_id();
        self.files.remove(&owner);
        self.documents.remove(&owner);
        if self
            .pending_editor
            .as_ref()
            .is_some_and(|pending| pending.owner() == owner)
        {
            self.pending_editor = None;
        }
        if self.shown_editor == Some(owner) {
            self.shown_editor = None;
        }
        for transfer in self
            .transfers
            .iter_mut()
            .filter(|transfer| transfer.owner == owner)
        {
            transfer.cancel();
        }
    }

    fn pane_close_slot(
        &self,
        PaneClose {
            tab_id,
            split_id,
            owner,
            count,
        }: PaneClose,
    ) -> Option<(usize, usize)> {
        let tab_index = self.tabs.iter().position(|tab| tab.id == tab_id)?;
        let tab = &self.tabs[tab_index];
        let (view, required) = match &tab.view {
            TerminalTab::Split(view) => (view.entity_id(), 2),
            TerminalTab::Quad(view) => (
                view.entity_id(),
                if tab.quad_closed_slot.is_none() { 4 } else { 3 },
            ),
            _ => return None,
        };
        if required != count {
            return None;
        }
        let panes = tab.panes.iter().map(Entity::entity_id).collect::<Vec<_>>();
        close_pane_index(split_id, view, &panes, owner, required).map(|index| (tab_index, index))
    }

    fn close_pane(
        &mut self,
        target: PaneClose,
        restore_control_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PaneClose {
            tab_id: id, owner, ..
        } = target;
        let Some((tab_index, index)) = self.pane_close_slot(target) else {
            return;
        };
        self.invalidate_owner_transition(window);
        self.poll_saved_ready(cx);
        let tab = &mut self.tabs[tab_index];
        let previous = tab.active;
        if let TerminalTab::Quad(quad) = &tab.view {
            if tab.quad_closed_slot.is_some() {
                let Some(plan) = quad.read(cx).promotion(owner, window) else {
                    return;
                };
                let [first, second] = plan.panes.each_ref().map(Entity::entity_id);
                let kept = tab
                    .panes
                    .iter()
                    .filter(|pane| pane.entity_id() != owner)
                    .map(Entity::entity_id)
                    .collect::<Vec<_>>();
                let reverse = match kept.as_slice() {
                    [a, b] if *a == first && *b == second => false,
                    [a, b] if *a == second && *b == first => true,
                    _ => return,
                };
                let next = if kept.contains(&previous) {
                    previous
                } else {
                    first
                };
                let departing = tab.panes.remove(index);
                let restore_focus = departing.read(cx).owns_keyboard_focus(window, cx)
                    || plan.divider_focused
                    || restore_control_focus
                    || (previous != next && window.focused(cx).is_none());
                drop(tab.focus_hooks.remove(index));
                if reverse {
                    tab.panes.swap(0, 1);
                    tab.focus_hooks.swap(0, 1);
                }
                let survivor = tab
                    .panes
                    .iter()
                    .find(|pane| pane.entity_id() == next)
                    .cloned();
                tab.title = "双窗格 SSH".into();
                tab.active = next;
                tab.quad_closed_slot = None;
                tab.promoted_slots = Some(plan.slots);
                tab.split_titles = tab
                    .quad_addresses
                    .take()
                    .map(|titles| plan.slots.map(|slot| titles[slot].clone()));
                tab.view =
                    TerminalTab::Split(cx.new(|cx| {
                        SplitView::with_layout(plan.panes, plan.stacked, plan.ratio, cx)
                    }));
                self.release_pane(&departing, window, cx);
                if self.active_tab == Some(id) {
                    if previous != next {
                        self.advance_files_context();
                    }
                    if restore_focus
                        && self.shown_editor.is_none()
                        && let Some(survivor) = survivor
                    {
                        survivor.read(cx).focus_handle().focus(window, cx);
                    }
                }
                cx.notify();
                return;
            }
            // Re-check exact ownership in the layout before releasing any resources.
            let plan = quad.update(cx, |view, cx| {
                view.prune(index, owner, previous, window, cx)
            });
            let Some((next, removed_divider_focused)) = plan else {
                return;
            };
            let departing = tab.panes.remove(index);
            let restore_focus = departing.read(cx).owns_keyboard_focus(window, cx)
                || removed_divider_focused
                || restore_control_focus
                || (previous != next && window.focused(cx).is_none());
            drop(tab.focus_hooks.remove(index));
            tab.quad_closed_slot = Some(index);
            tab.title = "三窗格 SSH".into();
            tab.active = next;
            let survivor = tab
                .panes
                .iter()
                .find(|pane| pane.entity_id() == next)
                .cloned();
            self.release_pane(&departing, window, cx);
            if self.active_tab == Some(id) {
                if previous != next {
                    self.advance_files_context();
                }
                if restore_focus
                    && self.shown_editor.is_none()
                    && let Some(survivor) = survivor
                {
                    survivor.read(cx).focus_handle().focus(window, cx);
                }
            }
            cx.notify();
            return;
        }
        let departing = tab.panes.remove(index);
        drop(tab.focus_hooks.remove(index));
        let survivor = tab.panes[0].clone();
        let survivor_id = survivor.entity_id();
        let restore_focus = tab.promoted_slots.is_none()
            || departing.read(cx).owns_keyboard_focus(window, cx)
            || restore_control_focus
            || matches!(&tab.view, TerminalTab::Split(view) if view.read(cx).divider_is_focused(window))
            || (previous != survivor_id && window.focused(cx).is_none());
        tab.active = survivor_id;
        tab.view = TerminalTab::One(survivor.clone());
        tab.promoted_slots = None;
        if let Some(mut titles) = tab.split_titles.take() {
            tab.title = std::mem::take(&mut titles[1 - index]);
        }
        self.release_pane(&departing, window, cx);
        survivor.update(cx, |pane, cx| pane.mark_single(cx));
        if self.active_tab == Some(id) && previous != survivor_id {
            self.advance_files_context();
        }
        if self.active_tab == Some(id) && self.shown_editor.is_none() && restore_focus {
            survivor.read(cx).focus_handle().focus(window, cx);
        }
        cx.notify();
    }

    fn close_pane_buttons(&self, cx: &Context<Self>) -> Vec<Button> {
        let Some(tab) = self.active() else {
            return Vec::new();
        };
        let split = match &tab.view {
            TerminalTab::Split(view) => view.entity_id(),
            TerminalTab::Quad(view) => view.entity_id(),
            _ => return Vec::new(),
        };
        let id = tab.id;
        tab.panes
            .iter()
            .enumerate()
            .map(|(index, pane)| {
                let owner = pane.entity_id();
                let target = PaneClose {
                    tab_id: id,
                    split_id: split,
                    owner,
                    count: tab.panes.len(),
                };
                Button::new(format!(
                    "close-split-pane-{}-{}-{}",
                    split.as_u64(),
                    target.count,
                    owner.as_u64()
                ))
                .xsmall()
                .ghost()
                .label(
                    ["关闭窗格 A", "关闭窗格 B", "关闭窗格 C", "关闭窗格 D"][tab.pane_slot(index)],
                )
                .disabled(self.closing.is_some())
                .on_click(cx.listener(
                    move |this, event: &ClickEvent, window, cx| {
                        if this.active_tab == Some(id)
                            && this.pane_close_slot(target).is_some()
                            && this.guard_close(Close::Pane(target), window, cx)
                        {
                            this.close_pane(target, event.is_keyboard(), window, cx);
                        }
                    },
                ))
            })
            .collect()
    }

    fn close_owners(&self, target: Close) -> Vec<EntityId> {
        match target {
            Close::Tab(id) => self
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| tab.panes.iter().map(Entity::entity_id).collect())
                .unwrap_or_default(),
            Close::Pane(target) => self
                .pane_close_slot(target)
                .map_or_else(Vec::new, |_| vec![target.owner]),
            Close::Editor(owner) => vec![owner],
            Close::Window => self.panes().iter().map(Entity::entity_id).collect(),
        }
    }

    fn close_state(&self, target: Close, cx: &App) -> (Option<CloseBlock>, bool, bool) {
        let owners = self.close_owners(target);
        let mut saving = false;
        let mut dirty = false;
        for document in owners.iter().filter_map(|owner| self.documents.get(owner)) {
            saving |= document.read(cx).saving();
            dirty |= document.read(cx).dirty(cx);
        }
        let uploads = !matches!(target, Close::Editor(_))
            && self
                .transfers
                .iter()
                .any(|t| (target == Close::Window || owners.contains(&t.owner)) && !t.finished());
        let mut blocked = saving.then_some(CloseBlock::EditorSave);
        #[cfg(windows)]
        if target == Close::Window && self.external_copy_busy {
            blocked = Some(CloseBlock::ExternalCopy);
        }
        if blocked.is_none() && !matches!(target, Close::Editor(_)) {
            for files in owners.iter().filter_map(|owner| self.files.get(owner)) {
                match files.remote_change_barrier() {
                    Some(RemoteChangeBarrier::Pending) => {
                        blocked = Some(CloseBlock::RemotePending);
                        break;
                    }
                    Some(RemoteChangeBarrier::Unknown) => blocked = Some(CloseBlock::RemoteUnknown),
                    Some(RemoteChangeBarrier::BatchReceipt) => {
                        blocked = Some(CloseBlock::BatchReceipt)
                    }
                    Some(RemoteChangeBarrier::TreeReceipt) => {
                        blocked = Some(CloseBlock::TreeReceipt)
                    }
                    None => {}
                }
            }
        }
        // Pane/tab closure preserves the workspace-wide queue. Window closure
        // would discard even retired-pane receipts, so require explicit review.
        if blocked.is_none()
            && target == Close::Window
            && self.transfers.iter().any(Transfer::needs_acknowledgement)
        {
            blocked = Some(CloseBlock::TransferReceipt);
        }
        if blocked.is_none()
            && !matches!(target, Close::Editor(_))
            && self
                .panes()
                .iter()
                .any(|p| owners.contains(&p.entity_id()) && p.read(cx).log_status().is_some())
        {
            blocked = Some(CloseBlock::OutputLog);
        }
        if blocked.is_none()
            && !matches!(target, Close::Editor(_))
            && self.panes().iter().any(|p| {
                owners.contains(&p.entity_id()) && p.read(cx).special_key_status().is_some()
            })
        {
            blocked = Some(CloseBlock::SpecialKey);
        }
        if blocked.is_none() && target == Close::Window {
            if self.forwarding.has_active() {
                blocked = Some(CloseBlock::ForwardActive);
            } else if !self.forwarding.remote_unknown_ids().is_empty() {
                blocked = Some(CloseBlock::ForwardUnknown);
            }
        }
        (blocked, dirty, uploads)
    }

    fn guard_close(&mut self, target: Close, window: &Window, cx: &mut Context<Self>) -> bool {
        if self.closing.is_some() || self.ui_settings_dialog.is_some() {
            return false;
        }
        self.invalidate_owner_transition(window);
        for pane in self.panes() {
            pane.update(cx, |p, cx| {
                p.invalidate_special_review();
                p.invalidate_display_review();
                if p.invalidate_live_search() | p.invalidate_select_all() {
                    cx.notify();
                }
            });
        }
        // Any close epoch change invalidates parked plaintext reviews.
        self.cancel_pending_telnet_reviews(cx);
        self.cancel_pending_x11_reviews(cx);
        self.retire_x11_setup(window, cx);
        self.telnet_setup = None;
        self.protocol_catalog = None;
        self.local_profiles_setup = None;
        self.retire_external_setup(window, cx);
        self.grow = None;
        self.moving = None;
        if !matches!(target, Close::Editor(_)) {
            for owner in self.close_owners(target) {
                if let Some(files) = self.files.get_mut(&owner) {
                    files.stop_delete_batch_tail();
                }
            }
        }
        self.close_epoch += 1;
        let (blocked, dirty, uploads) = self.close_state(target, cx);
        self.close_notice = blocked.map(|_| target);
        if blocked.is_none() && (dirty || uploads) {
            self.closing = Some(target);
            self.advance_files_context();
        }
        cx.notify();
        !(blocked.is_some() || dirty || uploads)
    }

    fn request_close(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.native_desktop_visible() {
            return;
        }
        if !self.tabs.iter().any(|tab| tab.id == id) {
            return;
        }
        self.suspend_macro(window, cx);
        if self.guard_close(Close::Tab(id), window, cx) {
            self.close_tab(id, window, cx);
        }
    }

    fn confirm_close(
        &mut self,
        epoch: u64,
        keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.closing else {
            return;
        };
        if self.closing_wait || self.close_epoch != epoch {
            return;
        }
        self.invalidate_owner_transition(window);
        if self.close_state(target, cx).0.is_some() {
            self.close_notice = Some(target);
            self.closing = None;
            cx.notify();
            return;
        }
        if let Close::Editor(owner) = target {
            self.closing = None;
            self.close_editor(owner, window, cx);
            return;
        }
        let mut window_consent = if target == Close::Window {
            match self.discard_window_consent(window, cx) {
                Ok(consent) => Some(consent),
                Err(_) => {
                    self.snapshot_notice = Some(
                        crate::localization::tr(
                            cx,
                            crate::localization::UiMessage::FinalCloseReviewChanged,
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let owners = self.close_owners(target);
        let drafts: Vec<_> = owners
            .iter()
            .filter_map(|owner| {
                self.documents
                    .get(owner)
                    .map(|editor| (editor.clone(), editor.read(cx).buffer(cx)))
            })
            .collect();
        for transfer in self
            .transfers
            .iter_mut()
            .filter(|transfer| target == Close::Window || owners.contains(&transfer.owner))
        {
            transfer.cancel();
        }
        self.closing_wait = true;
        let confirm_focus = keyboard.then(|| window.focused(cx)).flatten();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                let done = this.update_in(cx, |this, window, cx| {
                    if this.closing != Some(target) || this.close_epoch != epoch {
                        return true;
                    }
                    if this.close_state(target, cx).0.is_some() {
                        this.invalidate_owner_transition(window);
                        this.closing = None;
                        this.closing_wait = false;
                        this.close_notice = Some(target);
                        cx.notify();
                        return true;
                    }
                    if this.transfers.iter().any(|transfer| {
                        (target == Close::Window || owners.contains(&transfer.owner))
                            && !transfer.finished()
                    }) {
                        return false;
                    }
                    this.closing_wait = false;
                    // 输入法结束等迟到修改仍需用户确认，不能默默丢弃。
                    if drafts
                        .iter()
                        .any(|(editor, acknowledged)| editor.read(cx).buffer(cx) != *acknowledged)
                    {
                        cx.notify();
                        return true;
                    }
                    if window_consent
                        .as_ref()
                        .is_some_and(|consent| !this.window_consent_live(consent, window, cx))
                    {
                        // Replacement document or late buffer change needs new explicit consent.
                        cx.notify();
                        return true;
                    }
                    this.invalidate_owner_transition(window);
                    this.closing = None;
                    match target {
                        Close::Tab(id) => this.close_tab(id, window, cx),
                        Close::Pane(target) => {
                            let restore = confirm_focus.as_ref().is_some_and(|original| {
                                window
                                    .focused(cx)
                                    .is_none_or(|current| current == *original)
                            });
                            this.close_pane(target, restore, window, cx)
                        }
                        Close::Window => {
                            if let Some(consent) = window_consent.take()
                                && this.begin_window_snapshot_close(consent, window, cx)
                            {
                                window.remove_window();
                            }
                        }
                        Close::Editor(_) => unreachable!(),
                    }
                    true
                });
                if done.unwrap_or(true) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn native_rdp_visible(&self) -> bool {
        #[cfg(feature = "native-rdp-preview")]
        {
            self.native_rdp.visible()
        }
        #[cfg(not(feature = "native-rdp-preview"))]
        {
            false
        }
    }

    fn native_vnc_visible(&self) -> bool {
        #[cfg(feature = "native-vnc-preview")]
        {
            self.native_vnc.visible()
        }
        #[cfg(not(feature = "native-vnc-preview"))]
        {
            false
        }
    }

    fn native_desktop_visible(&self) -> bool {
        native_desktop_surface(self.native_rdp_visible(), self.native_vnc_visible())
            != NativeDesktopSurface::Terminal
    }

    pub(crate) fn allows_open_connection(&self) -> bool {
        !self.native_desktop_visible()
            && !self.macro_ui.panel_open()
            && !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && self.closing.is_none()
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.command_panel.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.forwarding.panel_open()
    }

    /// No read of the pane entity itself: the search listener owns it.
    pub(crate) fn allows_live_terminal_search(&self, owner: EntityId) -> bool {
        self.active_pane()
            .is_some_and(|pane| pane.entity_id() == owner)
            && self.allows_open_connection()
            && !self.pane_modal.active()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && self.quick_search.is_none()
            && self.close_notice.is_none()
            && !self.choosing_transfer_path
            && self.grow.is_none()
            && self.moving.is_none()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && !self.group_connect.preview_open()
    }

    pub(crate) fn allows_file_action(&self) -> bool {
        !self.native_desktop_visible()
            && !self.pane_modal.active()
            && !self.macro_ui.panel_open()
            && !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && self.show_files
            && self.closing.is_none()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.command_panel.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.forwarding.panel_open()
    }

    #[cfg(not(windows))]
    fn wsl_selecting(&self) -> bool {
        false
    }

    #[cfg(not(windows))]
    fn wsl_button(&self, _cx: &Context<Self>) -> Option<AnyElement> {
        None
    }

    #[cfg(not(windows))]
    fn wsl_panel(&self, _cx: &Context<Self>) -> Option<AnyElement> {
        None
    }

    fn split_layout_button(&self, cx: &Context<Self>) -> Option<Button> {
        let tab = self.active()?;
        let TerminalTab::Split(view) = &tab.view else {
            return None;
        };
        let tab_id = tab.id;
        let split_id = view.entity_id();
        let label = if view.read(cx).stacked() {
            "切换为左右"
        } else {
            "切换为上下"
        };
        Some(
            Button::new("native-split-layout")
                .xsmall()
                .ghost()
                .label(label)
                .disabled(self.closing.is_some() || self.shown_editor.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.closing.is_some() || this.shown_editor.is_some() {
                        return;
                    }
                    let Some(tab) = this.active().filter(|tab| tab.id == tab_id) else {
                        return;
                    };
                    if let TerminalTab::Split(view) = &tab.view
                        && view.entity_id() == split_id
                    {
                        view.update(cx, |view, cx| view.toggle_layout(window, cx));
                        cx.notify();
                    }
                })),
        )
    }

    fn split_equalize_button(&self, cx: &Context<Self>) -> Option<Button> {
        let tab = self.active()?;
        let view_id = match &tab.view {
            TerminalTab::Split(view) => view.entity_id(),
            TerminalTab::Quad(view) => view.entity_id(),
            _ => return None,
        };
        let tab_id = tab.id;
        Some(
            Button::new("native-split-equalize")
                .xsmall()
                .ghost()
                .label("均分窗格")
                .disabled(self.closing.is_some() || self.shown_editor.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.closing.is_some() || this.shown_editor.is_some() {
                        return;
                    }
                    if let Some(tab) = this.active().filter(|tab| tab.id == tab_id) {
                        match &tab.view {
                            TerminalTab::Split(view) if view.entity_id() == view_id => {
                                view.update(cx, |view, cx| view.equalize(window, cx))
                            }
                            TerminalTab::Quad(view) if view.entity_id() == view_id => {
                                view.update(cx, |view, cx| view.equalize(window, cx))
                            }
                            _ => (),
                        }
                    }
                })),
        )
    }

    fn tab_strip(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("native-tabs")
            .flex()
            .gap_1()
            .p_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .overflow_x_scroll()
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id;
                div()
                    .flex()
                    .flex_none()
                    .child(
                        Button::new(("native-tab", id.0))
                            .xsmall()
                            .ghost()
                            .selected(self.active_tab == Some(id))
                            .label(tab.title.clone())
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.switch(id, window, cx)),
                            ),
                    )
                    .child(
                        Button::new(("native-close-tab", id.0))
                            .xsmall()
                            .ghost()
                            .label("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.request_close(id, window, cx)
                            })),
                    )
            }))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.retire_stale_ephemeral_proxy_draft(window, cx);
        self.retire_hidden_ephemeral_proxy_attempts(window, cx);
        if self.snapshot_final_close.is_some() {
            return self.render_final_snapshot_close(cx);
        }
        // Defensive fail-closed rendering if a future route violates the
        // mutual-exclusion entry gate. Neither protocol can receive input.
        if native_desktop_surface(self.native_rdp_visible(), self.native_vnc_visible())
            == NativeDesktopSurface::Conflict
        {
            return div()
                .size_full()
                .child("原生远程桌面活动范围冲突；已暂停显示。");
        }
        #[cfg(feature = "native-rdp-preview")]
        if self.native_rdp_visible() {
            return self.render_native_rdp(window, cx);
        }
        #[cfg(feature = "native-vnc-preview")]
        if self.native_vnc_visible() {
            return self.render_native_vnc(window, cx);
        }
        self.poll_mobaxterm_import(window, cx);
        self.poll_portable_backup(window, cx);
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            self.profiles.invalidate_active_organizer_drag();
        }
        let macro_open = self.macro_ui.panel_open();
        let macro_available = self.can_open_macro(window, cx);
        let local_profiles_available = self.can_open_local_profiles(window, cx);
        let telnet_available = self.can_open_telnet(window, cx);
        let telnet_open = self.telnet_setup.is_some();
        let protocol_catalog_available = self.can_open_protocol_catalog(window, cx);
        let protocol_catalog_open = self.protocol_catalog.is_some();
        let external_desktop_available = self.can_open_external_desktop(window, cx);
        let external_desktop_open = self.external_desktop.is_some();
        let launcher_open = self.launcher_panel_open();
        let ai_available = self.can_open_ai(window, cx);
        let ai_open = self.ai_ui.panel_open();
        let vault_available = !macro_open && !ai_open && self.can_open_vault(window, cx);
        let vault_open = self.vault_ui.panel_open();
        let display_open = self.display_settings.panel_open();
        let settings_open = self.ui_settings_dialog.is_some() || display_open;
        let settings_available = self.can_open_settings_hub(window, cx);
        let quick_search_available = !macro_open && self.can_open_global_search(window, cx);
        let multi_exec_available = !macro_open && self.can_open_multi_exec(window, cx);
        let snapshot_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.can_open_snapshots(window, cx);
        let monitor_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.can_open_monitor(window, cx);
        let diagnostic_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && self.can_open_network_diagnostic(window, cx);
        let docker_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && self.can_open_docker_inventory(window, cx);
        let scheduled_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && self.can_open_scheduled_inventory(window, cx);
        let forward_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.can_open_forwarding(window, cx);
        let command_library_available = !macro_open
            && !ai_open
            && !display_open
            && !vault_open
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && !self.network_diagnostic.panel_open()
            && self.can_open_command_library(window, cx);
        let has_remote_files = self
            .active_pane()
            .is_some_and(|pane| pane.read(cx).is_ssh());
        let sidebar = div()
            .flex()
            .flex_col()
            .w(px(284.))
            .flex_none()
            .overflow_hidden()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .p_2()
                    .child(
                        Button::new("sessions")
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::Sessions,
                            ))
                            .small()
                            .ghost()
                            .disabled(
                                macro_open
                                    || launcher_open
                                    || ai_open
                                    || vault_open
                                    || display_open,
                            )
                            .selected(
                                !self.show_files && !self.wsl_selecting() && self.serial.is_none(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.macro_ui.panel_open()
                                    || this.launcher_panel_open()
                                    || this.vault_ui.panel_open()
                                    || this.display_settings.panel_open()
                                {
                                    return;
                                }
                                if this.grow.is_some()
                                    || this.moving.is_some()
                                    || this.serial.is_some()
                                    || this.wsl_selecting()
                                    || this.show_files
                                {
                                    this.invalidate_owner_transition(window);
                                }
                                let had_grow = this.grow.take().is_some();
                                if this.moving.take().is_some() || had_grow {
                                    cx.notify();
                                }
                                if this.serial.take().is_some() {
                                    cx.notify();
                                }
                                #[cfg(windows)]
                                if this.wsl.take().is_some() {
                                    cx.notify();
                                }
                                if this.show_files {
                                    this.cancel_pending_x11_reviews(cx);
                                    this.retire_x11_setup(window, cx);
                                    this.show_files = false;
                                    this.advance_files_context();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("files")
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::RemoteFiles,
                            ))
                            .small()
                            .ghost()
                            .disabled(
                                macro_open
                                    || launcher_open
                                    || ai_open
                                    || vault_open
                                    || display_open
                                    || !has_remote_files,
                            )
                            .selected(self.show_files)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.macro_ui.panel_open()
                                    || this.launcher_panel_open()
                                    || this.vault_ui.panel_open()
                                    || this.display_settings.panel_open()
                                {
                                    return;
                                }
                                if this.grow.is_some()
                                    || this.moving.is_some()
                                    || (!this.show_files
                                        && this
                                            .active_pane()
                                            .is_some_and(|pane| pane.read(cx).is_ssh()))
                                {
                                    this.invalidate_owner_transition(window);
                                }
                                let had_grow = this.grow.take().is_some();
                                if this.moving.take().is_some() || had_grow {
                                    cx.notify();
                                }
                                if !this.show_files
                                    && this
                                        .active_pane()
                                        .is_some_and(|pane| pane.read(cx).is_ssh())
                                {
                                    #[cfg(windows)]
                                    {
                                        this.wsl = None;
                                    }
                                    this.serial = None;
                                    this.cancel_pending_x11_reviews(cx);
                                    this.retire_x11_setup(window, cx);
                                    this.show_files = true;
                                    this.advance_files_context();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("new-local-terminal")
                            .label("本地终端")
                            .small()
                            .disabled(!self.allows_open_connection())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_local(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("local-profiles-selector")
                            .small()
                            .ghost()
                            .label("选择 Shell…")
                            .selected(self.local_profiles_setup.is_some())
                            .disabled(!local_profiles_available)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.open_local_profiles_setup(w, cx)),
                            ),
                    )
                    .child(
                        Button::new("workspace-quick-search")
                            .small()
                            .ghost()
                            .label("快速打开")
                            .disabled(!quick_search_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_global_search(window, cx)
                            })),
                    )
                    .child(
                        Button::new("workspace-snapshot")
                            .small()
                            .ghost()
                            .label("工作区快照")
                            .disabled(!snapshot_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                    && !this.docker_inventory.panel_open()
                                    && !this.network_diagnostic.panel_open()
                                {
                                    this.open_snapshots(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-monitor")
                            .small()
                            .ghost()
                            .label("主机监控")
                            .disabled(!monitor_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                    && !this.docker_inventory.panel_open()
                                    && !this.network_diagnostic.panel_open()
                                {
                                    this.open_monitor(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-network-diagnostic")
                            .small()
                            .ghost()
                            .label("网络诊断")
                            .disabled(!diagnostic_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                    && !this.docker_inventory.panel_open()
                                {
                                    this.open_network_diagnostic(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-docker-inventory")
                            .small()
                            .ghost()
                            .label(
                                if self
                                    .active_pane()
                                    .is_some_and(|p| !p.read(cx).docker_inventory_route_supported())
                                {
                                    "Docker（跳板待支持）"
                                } else {
                                    "Docker"
                                },
                            )
                            .disabled(!docker_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                {
                                    this.open_docker_inventory(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-scheduled-inventory")
                            .small()
                            .ghost()
                            .label(
                                if self
                                    .active_pane()
                                    .is_some_and(|p| !p.read(cx).docker_inventory_route_supported())
                                {
                                    "计划任务（跳板待支持）"
                                } else {
                                    "计划任务"
                                },
                            )
                            .disabled(!scheduled_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                {
                                    this.open_scheduled_inventory(window, cx)
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-forwarding")
                            .small()
                            .ghost()
                            .label(format!("隧道 ({})", self.forwarding.active_count()))
                            .disabled(!forward_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                    && !this.docker_inventory.panel_open()
                                    && !this.network_diagnostic.panel_open()
                                {
                                    this.open_forwarding(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-command-library")
                            .small()
                            .ghost()
                            .label("命令库")
                            .disabled(!command_library_available)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if !this.macro_ui.panel_open()
                                    && !this.ai_ui.panel_open()
                                    && !this.display_settings.panel_open()
                                    && !this.vault_ui.panel_open()
                                    && !this.scheduled_inventory.panel_open()
                                    && !this.docker_inventory.panel_open()
                                    && !this.network_diagnostic.panel_open()
                                {
                                    this.open_command_library(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("workspace-macro")
                            .small()
                            .ghost()
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::Macro,
                            ))
                            .disabled(!macro_available)
                            .selected(macro_open)
                            .on_click(cx.listener(|this, _, w, cx| this.open_macro(w, cx))),
                    )
                    .child(
                        Button::new("workspace-preferences")
                            .small()
                            .ghost()
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::Preferences,
                            ))
                            .disabled(!settings_available)
                            .selected(settings_open)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings_hub(window, cx)
                            })),
                    )
                    .child(
                        Button::new("workspace-vault")
                            .small()
                            .ghost()
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::Vault,
                            ))
                            .disabled(!vault_available)
                            .selected(vault_open)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_vault(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("workspace-ai")
                            .small()
                            .ghost()
                            .label("AI 助手")
                            .disabled(!ai_available)
                            .selected(ai_open)
                            .on_click(cx.listener(|this, _, w, cx| this.open_ai(w, cx))),
                    )
                    .children(self.snapshot_recording_button(cx))
                    .child(
                        Button::new("workspace-protocol-catalog")
                            .small()
                            .ghost()
                            .label(crate::localization::tr(
                                cx,
                                crate::localization::UiMessage::ProtocolTemplates,
                            ))
                            .selected(protocol_catalog_open)
                            .disabled(!protocol_catalog_available)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.open_protocol_catalog(w, cx)),
                            ),
                    )
                    .child(
                        Button::new("workspace-telnet")
                            .small()
                            .ghost()
                            .label("Telnet")
                            .selected(telnet_open)
                            .disabled(!telnet_available)
                            .on_click(cx.listener(|this, _, w, cx| this.open_telnet_setup(w, cx))),
                    )
                    .child(
                        Button::new("workspace-external-desktop")
                            .small()
                            .ghost()
                            .label("RDP / VNC（外部）")
                            .selected(external_desktop_open)
                            .disabled(!external_desktop_available)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.open_external_desktop(w, cx)),
                            ),
                    )
                    .children(self.wsl_button(cx))
                    .child(self.serial_button(cx)),
            )
            .children(self.settings_notice.map(|notice| {
                div()
                    .p_2()
                    .text_sm()
                    .child(crate::localization::tr(cx, notice))
            }))
            .children(
                self.snapshot_notice
                    .as_ref()
                    .map(|s| div().p_2().text_sm().child(s.clone())),
            )
            .children(self.render_local_template_commit(cx))
            .children(self.render_protocol_commit(cx))
            .children(self.render_group_connect_run(cx))
            .child(if let Some(panel) = self.render_macro(cx) {
                panel
            } else if let Some(panel) = self.render_protocol_catalog(cx) {
                panel
            } else if let Some(panel) = self.render_external_desktop(cx) {
                panel
            } else if let Some(panel) = self.render_x11_setup(cx) {
                panel
            } else if let Some(panel) = self.render_local_profiles_setup(window, cx) {
                panel
            } else if let Some(panel) = self.render_telnet_setup(cx) {
                panel
            } else if let Some(panel) = self.render_vault_panel(cx) {
                panel
            } else if let Some(panel) = self.render_ai(cx) {
                panel
            } else if let Some(panel) = self.render_display_settings(cx) {
                panel
            } else if let Some(panel) = self.render_scheduled_inventory(cx) {
                panel
            } else if let Some(panel) = self.render_docker_inventory(cx) {
                panel
            } else if let Some(panel) = self.render_network_diagnostic(cx) {
                panel
            } else if let Some(panel) = self.render_forwarding(cx) {
                panel
            } else if let Some(panel) = &self.monitor_panel {
                self.render_monitor(panel, cx)
            } else if let Some(panel) = &self.snapshot_panel {
                self.render_snapshots(panel, cx)
            } else if let Some(preview) = self.render_group_connect_preview(cx) {
                preview
            } else if let Some(panel) = self.serial_panel(cx) {
                panel
            } else if let Some(panel) = self.wsl_panel(cx) {
                panel
            } else if let Some(draft) = &self.moving {
                self.render_move_panel(draft, cx)
            } else if let Some(draft) = &self.grow {
                self.render_grow_panel(draft, cx)
            } else if self.show_files {
                self.render_files(cx)
            } else {
                self.render_profiles(cx)
            });
        let close_epoch = self.close_epoch;
        let confirm = self.closing.map(|close| {
            let destination = match close {
                Close::Window => "整个窗口".to_owned(),
                Close::Editor(_) => "编辑器".to_owned(),
                Close::Pane(target) => self
                    .pane_close_slot(target)
                    .map_or("指定窗格", |(tab_index, index)| {
                        ["窗格 A", "窗格 B", "窗格 C", "窗格 D"]
                            [self.tabs[tab_index].pane_slot(index)]
                    })
                    .into(),
                Close::Tab(id) => self
                    .tabs
                    .iter()
                    .find(|tab| tab.id == id)
                    .map(|tab| tab.title.clone())
                    .unwrap_or_else(|| "指定标签".into()),
            };
            let (_, dirty, uploads) = self.close_state(close, cx);
            div()
                .flex()
                .items_center()
                .gap_2()
                .p_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(if self.closing_wait {
                    format!("{destination}：正在收尾传输…")
                } else {
                    let affected = match (dirty, uploads) {
                        (true, true) => "有未保存修改和未结束传输",
                        (true, false) => "有未保存修改",
                        (false, true) => "有未结束传输",
                        _ => "仍待确认关闭",
                    };
                    format!("{destination}：{affected}。")
                })
                .when(!self.closing_wait, |row| {
                    row.child(
                        Button::new(("close-confirm", close_epoch))
                            .label(match (dirty, uploads) {
                                (true, true) => "放弃修改、取消传输并关闭",
                                (true, false) => "放弃修改并关闭",
                                (false, true) => "取消传输并关闭",
                                _ => "关闭",
                            })
                            .small()
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                this.confirm_close(close_epoch, event.is_keyboard(), window, cx)
                            })),
                    )
                    .child(
                        Button::new(("close-keep", close_epoch))
                            .label("返回")
                            .small()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if !this.closing_wait && this.close_epoch == close_epoch {
                                    this.invalidate_owner_transition(window);
                                    this.closing = None;
                                    cx.notify();
                                }
                            })),
                    )
                })
        });
        let close_block = self.close_notice.and_then(|target| {
            self.close_state(target, cx)
                .0
                .map(|reason| (target, reason))
        });
        let content = self
            .shown_editor
            .and_then(|owner| self.documents.get(&owner).map(|view| (owner, view)))
            .map(|(owner, view)| {
                if self.closing_wait
                    && self
                        .closing
                        .is_some_and(|target| self.close_owners(target).contains(&owner))
                {
                    return div()
                        .p_6()
                        .child("正在收尾操作，编辑器暂时锁定。")
                        .into_any_element();
                }
                let location = self.capture_editor_location(owner, cx);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .p_1()
                            .items_center()
                            .child(
                                Button::new("editor-locate-folder")
                                    .small()
                                    .ghost()
                                    .label("定位所在目录")
                                    .disabled(location.is_none())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if let Some(target) = &location {
                                            this.locate_editor_folder(target, window, cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("editor-hide")
                                    .small()
                                    .ghost()
                                    .label("返回终端")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.hide_editor(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("editor-close")
                                    .small()
                                    .ghost()
                                    .label("关闭编辑器")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.shown_editor == Some(owner)
                                            && this.guard_close(Close::Editor(owner), window, cx)
                                        {
                                            this.close_editor(owner, window, cx);
                                        }
                                    })),
                            ),
                    )
                    .child(div().flex_1().min_h(px(0.)).child(view.clone()))
                    .into_any_element()
            })
            .or_else(|| self.render_file_comparison(window, cx))
            .or_else(|| self.active().map(Tab::view))
            .unwrap_or_else(|| {
                div()
                    .p_6()
                    .child(crate::localization::tr(
                        cx,
                        crate::localization::UiMessage::EmptyWorkspace,
                    ))
                    .into_any_element()
            });
        #[cfg(windows)]
        let external_notice = self.external_copy_notice.clone().map(|notice| {
            div()
                .px_2()
                .py_1()
                .text_sm()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(notice)
                .into_any_element()
        });
        #[cfg(not(windows))]
        let external_notice: Option<AnyElement> = None;
        div()
            .size_full()
            .flex()
            .flex_col()
            .capture_key_down(
                cx.listener(|this, event, window, cx| {
                    this.workspace_shortcut(event, window, cx)
                }),
            )
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .children(confirm)
            .children(external_notice)
            .children(close_block.map(|(target, reason)| {
                let message = match reason {
                    #[cfg(windows)]
                    CloseBlock::ExternalCopy => "请等待本地文本副本操作结束后再关闭。",
                    CloseBlock::EditorSave => "等待另存为结果后再关闭，以免丢失写入状态。",
                    CloseBlock::ForwardActive => "本窗口有独立 SSH 转发，先停止并等待结束回执。",
                    CloseBlock::ForwardUnknown => {
                        "远端反向监听撤销未确认；核对服务器状态或明确知悉后才能关闭。"
                    }
                    CloseBlock::OutputLog => "请停止相关窗格的会话日志并确认写入回执后再关闭。",
                    CloseBlock::SpecialKey => "请等待原窗格的特殊键回执并明确确认后再关闭。",
                    CloseBlock::RemotePending => "正在等待远端文件操作，请等待结果后再关闭。",
                    CloseBlock::RemoteUnknown => {
                        "远端文件操作结果未确认。请核对原目录，或确认已知悉后再关闭。"
                    }
                    CloseBlock::BatchReceipt => "批量删除有未确认或部分失败的回执。请切换对应窗格并查看 Files 回执，核对后清除。",
                    CloseBlock::TreeReceipt => "递归删除的最终回执尚未核对。请查看原窗格的全部 Files 回执，核对后清除。",
                    CloseBlock::TransferReceipt => {
                        "有失败或结果未确认的传输。请核对并移除相应记录后再关闭窗口。"
                    }
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .child(message)
                    .when(reason == CloseBlock::OutputLog, |row| {
                        let owners = self.close_owners(target);
                        let logs = self
                            .panes()
                            .into_iter()
                            .filter_map(|pane| {
                                if !owners.contains(&pane.entity_id()) {
                                    return None;
                                }
                                let status = pane.read(cx).log_status()?;
                                let text = pane.read(cx).log_description(status);
                                Some((pane, status, text))
                            })
                            .collect::<Vec<_>>();
                        row.child(
                            div()
                                .id("close-output-logs")
                                .flex()
                                .flex_col()
                                .gap_1()
                                .max_w(px(500.))
                                .max_h(px(150.))
                                .overflow_y_scroll()
                                .children(logs.into_iter().map(|(pane, status, description)| {
                                    let id = pane.entity_id();
                                    let ticket = status.ticket;
                                    let active = status.state.active();
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .text_xs()
                                        .child(description)
                                        .child(
                                            Button::new(("close-output-log-action", id))
                                                .small()
                                                .label(if active {
                                                    "停止该记录"
                                                } else {
                                                    "已核对回执（不删除文件）"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if this.close_epoch == close_epoch
                                                        && this.close_notice == Some(target)
                                                        && this.close_owners(target).contains(&id)
                                                    {
                                                        pane.update(cx, |p, cx| {
                                                            if active {
                                                                p.stop_log(ticket, cx);
                                                            } else {
                                                                p.acknowledge_log(ticket, cx);
                                                            }
                                                        });
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                })),
                        )
                    })
                    .when(reason == CloseBlock::SpecialKey, |row| {
                        let owners = self.close_owners(target);
                        let receipts = self
                            .panes()
                            .into_iter()
                            .filter_map(|pane| {
                                if !owners.contains(&pane.entity_id()) {
                                    return None;
                                }
                                let status = pane.read(cx).special_key_status()?;
                                let text = pane.read(cx).special_key_description(status);
                                Some((pane, status, text))
                            })
                            .collect::<Vec<_>>();
                        row.child(
                            div()
                                .id("close-special-key-receipts")
                                .flex()
                                .flex_col()
                                .gap_1()
                                .max_w(px(500.))
                                .max_h(px(150.))
                                .overflow_y_scroll()
                                .children(receipts.into_iter().map(|(pane, status, text)| {
                                    let id = pane.entity_id();
                                    div().flex().flex_col().text_xs().child(text).child(
                                        Button::new(("close-special-key-action", id))
                                            .small()
                                            .label(if status.outcome.is_none() {
                                                "尝试取消未领取写入"
                                            } else {
                                                "已知悉准确回执"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if this.close_epoch == close_epoch
                                                    && this.close_notice == Some(target)
                                                    && this.close_owners(target).contains(&id)
                                                {
                                                    pane.update(cx, |p, cx| {
                                                        p.special_key_action(status, cx)
                                                    });
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                })),
                        )
                    })
                    .when(reason == CloseBlock::ForwardActive, |row| {
                        let expected = self.forwarding.active_ids();
                        row.child(
                            Button::new("close-stop-forward-all")
                                .small()
                                .label("停止全部 SSH 转发")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.close_epoch == close_epoch
                                        && this.close_notice == Some(target)
                                        && this.close_state(target, cx).0
                                            == Some(CloseBlock::ForwardActive)
                                    {
                                        this.stop_all_forwarding(&expected, cx);
                                    }
                                })),
                        )
                    })
                    .when(reason == CloseBlock::ForwardUnknown, |row| {
                        let expected = self.forwarding.remote_unknown_ids();
                        row.child(
                            div()
                                .id("close-forward-unknown-list")
                                .max_h(px(120.))
                                .max_w(px(420.))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .children(
                                    self.forwarding
                                        .remote_unknown_descriptions()
                                        .into_iter()
                                        .map(|description| div().text_xs().child(description)),
                                ),
                        )
                        .child(
                            Button::new("close-acknowledge-forward-unknown")
                                .small()
                                .label(format!("已知悉 {} 项远端撤销未确认", expected.len()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if this.close_epoch == close_epoch
                                        && this.close_notice == Some(target)
                                        && this.close_state(target, cx).0
                                            == Some(CloseBlock::ForwardUnknown)
                                        && this.forwarding.acknowledge_remote_unknown(&expected)
                                    {
                                        this.invalidate_owner_transition(window);
                                        this.close_notice = None;
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .when(matches!(reason, CloseBlock::TransferReceipt | CloseBlock::BatchReceipt | CloseBlock::TreeReceipt | CloseBlock::RemoteUnknown), |row| {
                        row.child(
                            Button::new("close-view-transfer-receipts")
                                .label(if reason != CloseBlock::TransferReceipt { "查看 Files 回执" } else { "查看全部传输记录" })
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let Some(view) = close_receipt_view(
                                        (close_epoch, target, reason),
                                        (this.close_epoch, this.close_notice, this.close_state(target, cx).0),
                                        |wanted| {
                                            let owner = this.close_owners(target).into_iter().find(|owner| {
                                                this.files.get(owner).is_some_and(|files|
                                                    files.remote_change_barrier() == Some(wanted))
                                            })?;
                                            let tab = this.tabs.iter().find(|tab| tab.panes.iter().any(|pane| pane.entity_id() == owner))?;
                                            Some((tab.id, owner))
                                        },
                                    ) else { return };
                                    this.invalidate_owner_transition(window);
                                    if let ReceiptView::Files { tab: tab_id, owner } = view {
                                        let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id == tab_id && tab.panes.iter().any(|pane| pane.entity_id() == owner)) else { return };
                                        tab.active = owner;
                                        this.shown_editor = None; // preserve actual draft entity
                                        this.grow = None;
                                        this.moving = None;
                                        this.switch(tab_id, window, cx);
                                    }
                                    this.serial = None;
                                    #[cfg(windows)]
                                    {
                                        this.wsl = None;
                                    }
                                    // Retire the overlays before showing the receipt. Dropping
                                    // a monitor panel cancels its read-only ExecTask, just as
                                    // its explicit close button does. Files receipts and the
                                    // snapshot recorder are independent and remain untouched.
                                    this.snapshot_panel = None;
                                    this.monitor_panel = None;
                                    this.retire_forwarding_panel(window, cx);
                                    this.show_files = true;
                                    this.advance_files_context();
                                    cx.notify();
                                })),
                        )
                    })
            }))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .overflow_hidden()
                    .child(sidebar)
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .min_w(px(0.0))
                                    .child(div().flex_1().min_w(px(0.0)).child(self.tab_strip(cx)))
                                    .child(
                                        Button::new("workspace-multi-exec")
                                            .xsmall()
                                            .ghost()
                                            .label(if self.multi_exec_receipt.is_some() {
                                                "MultiExec · 回执"
                                            } else {
                                                "MultiExec"
                                            })
                                            .disabled(!multi_exec_available)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_multi_exec(window, cx)
                                            })),
                                    )
                                    .children({
                                        #[cfg(feature = "native-rdp-preview")]
                                        { cfg!(windows).then(|| self.native_rdp_button(window, cx)) }
                                        #[cfg(not(feature = "native-rdp-preview"))]
                                        { None::<Button> }
                                    })
                                    .children({
                                        #[cfg(feature = "native-vnc-preview")]
                                        { Some(self.native_vnc_button(window, cx)) }
                                        #[cfg(not(feature = "native-vnc-preview"))]
                                        { None::<Button> }
                                    })
                                    .children(self.grow_button(cx))
                                    .children(self.move_button(cx))
                                    .children(self.split_layout_button(cx))
                                    .children(self.split_equalize_button(cx))
                                    .children(self.close_pane_buttons(cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .overflow_hidden()
                                    .child(content),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tab_tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn temporary_scope_rejects_owner_switch_reentry_and_close_epoch() {
        let [a, b] = [41_u64, 42].map(EntityId::from);
        let t = TemporaryTicket {
            tab: TabId(7),
            owner: a,
            context: 10,
            close_epoch: 3,
            generation: 1,
            profile: session_core::profiles::Profile {
                label: "fixture".into(),
                address: "fixture.invalid:22".into(),
                user: "tester".into(),
                auth: session_core::profiles::ProfileAuth::Password,
                identity: None,
                host_key: session_core::Fingerprint::Sha256([3; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            },
        };
        assert!(t.matches_owner(TabId(7), a, 10, 3));
        assert!(!t.matches_owner(TabId(8), a, 10, 3));
        assert!(!t.matches_owner(TabId(7), b, 10, 3));
        assert!(!t.matches_owner(TabId(7), a, 12, 3));
        assert!(!t.matches_owner(TabId(7), a, 10, 4));
    }
    #[::core::prelude::v1::test]
    fn close_receipt_navigation_requires_current_notice_and_exact_owner_route() {
        let owner = EntityId::from(41_u64);
        let tab = TabId(7);
        let target = Close::Tab(tab);
        let expected = (3, target, CloseBlock::TreeReceipt);
        let current = (3, Some(target), Some(CloseBlock::TreeReceipt));
        let resolve = |wanted| {
            assert!(wanted == RemoteChangeBarrier::TreeReceipt);
            Some((tab, owner))
        };
        assert!(matches!(
            close_receipt_view(expected, current, resolve),
            Some(ReceiptView::Files { tab: t, owner: o }) if t == tab && o == owner
        ));
        assert!(close_receipt_view(expected, current, |_| None).is_none());
        for stale in [
            (4, Some(target), Some(CloseBlock::TreeReceipt)),
            (3, Some(Close::Tab(TabId(8))), Some(CloseBlock::TreeReceipt)),
            (3, Some(target), Some(CloseBlock::BatchReceipt)),
            (3, Some(target), None),
            (3, None, Some(CloseBlock::TreeReceipt)),
        ] {
            assert!(
                close_receipt_view(expected, stale, |_| panic!("stale owner lookup")).is_none()
            );
        }
        assert!(matches!(
            close_receipt_view(
                (3, Close::Window, CloseBlock::TransferReceipt),
                (3, Some(Close::Window), Some(CloseBlock::TransferReceipt)),
                |_| panic!("global receipt must not choose a pane"),
            ),
            Some(ReceiptView::Transfers)
        ));
        assert!(
            close_receipt_view(
                (3, target, CloseBlock::RemotePending),
                (3, Some(target), Some(CloseBlock::RemotePending)),
                |_| panic!("pending operation is not a receipt"),
            )
            .is_none()
        );
    }

    #[::core::prelude::v1::test]
    fn pane_focus_tracks_member_identity_without_accepting_removed_panes() {
        let [a, b, replacement] = [1_u64, 2, 3].map(EntityId::from);
        let mut active = a;
        let epoch = std::cell::Cell::new(1u64);
        let revoke = || epoch.set(epoch.get() + 1);
        assert!(update_pane_focus(&mut active, b, [b, a], revoke));
        assert_eq!((active, epoch.get()), (b, 2));
        assert!(!update_pane_focus(&mut active, b, [a, b], revoke));
        assert_eq!(epoch.get(), 2);
        assert!(update_pane_focus(&mut active, a, [a, replacement], revoke));
        assert!(!update_pane_focus(&mut active, b, [a, replacement], revoke));
        // A→B→A must invalidate the old scope; stale removed panes do not
        // cause a transition or accidentally consume a new pane's authority.
        assert_eq!((active, epoch.get()), (a, 3));
        assert!(update_pane_focus(
            &mut active,
            replacement,
            [a, replacement],
            revoke,
        ));
        assert_eq!((active, epoch.get()), (replacement, 4));
    }
    #[::core::prelude::v1::test]
    fn close_pane_slot_is_exact_and_never_selects_the_sibling() {
        let [split, old_split, a, b, stale] = [1_u64, 2, 3, 4, 5].map(EntityId::from);
        assert_eq!(close_pane_index(split, split, &[a, b], b, 2), Some(1));
        assert_eq!(close_pane_index(split, split, &[a, b], a, 2), Some(0));
        assert_eq!(close_pane_index(old_split, split, &[a, b], b, 2), None);
        assert_eq!(close_pane_index(split, split, &[a, b], stale, 2), None);
        assert_eq!(close_pane_index(split, split, &[b], b, 2), None);
        let [c, d] = [6_u64, 7].map(EntityId::from);
        assert_eq!(close_pane_index(split, split, &[a, b, c, d], d, 4), Some(3));
        assert_eq!(
            close_pane_index(old_split, split, &[a, b, c, d], a, 4),
            None
        );
        assert_eq!(close_pane_index(split, split, &[b, c, d], b, 4), None);
        assert_eq!(close_pane_index(split, split, &[b, c, d], c, 3), Some(1));
        assert_eq!(close_pane_index(old_split, split, &[c, b], b, 2), None);
        assert_eq!(close_pane_index(split, split, &[c, b], b, 2), Some(1));
    }
}
