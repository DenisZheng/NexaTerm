//! Native vault management, explicit persistent references and one-shot direct SSH.
//! No raw secret is returned to the UI.
use super::{RestoreScope, TerminalTab, Workspace};
use crate::localization::{UiMessage, VaultText, active};
use crate::ssh_view::SshView;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    component::{
        Disableable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        input::{Input, InputState},
    },
    *,
};
use session_core::profiles::ui_preferences::Locale;
use session_core::profiles::{ProfileAuth, SavedProfile};
use session_core::{
    vault::{MasterPassword, SecretKind, SecretMetadata, SecretRef, SecretValue},
    vault_worker::{Applied, Operation, Outcome, Receipt, Snapshot, Status, Task, VaultWorker},
};
use std::{cell::Cell, rc::Rc};
#[path = "vault_binding_ui.rs"]
mod bindings;
use bindings::BindingUi;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Create,
    Unlock,
    List,
    Insert(SecretKind),
    Replace(SecretRef),
    Remove(SecretRef),
    Rekey,
}
impl Action {
    fn mutates(self) -> bool {
        matches!(
            self,
            Self::Create | Self::Insert(_) | Self::Replace(_) | Self::Remove(_) | Self::Rekey
        )
    }
    fn allowed(self, status: Status) -> bool {
        match self {
            Self::Create | Self::Unlock => status == Status::Locked,
            _ => status == Status::Unlocked,
        }
    }
    fn matches_applied(self, applied: &Applied) -> bool {
        match (self, applied) {
            (Self::Create, Applied::Created)
            | (Self::Unlock, Applied::Unlocked)
            | (Self::List, Applied::Listed(_))
            | (Self::Remove(_), Applied::Removed)
            | (Self::Rekey, Applied::Rekeyed) => true,
            (Self::Insert(kind), Applied::Inserted(reference)) => {
                reference.kind() == kind && reference.revision() == 1
            }
            (Self::Replace(old), Applied::Replaced(new)) => {
                old.kind() == new.kind()
                    && old.id_hex() == new.id_hex()
                    && old.revision().checked_add(1) == Some(new.revision())
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
struct ReceiptGate {
    id: u64,
    epoch: u64,
    action: Action,
    retired: bool,
}
impl ReceiptGate {
    fn exact(self, receipt: &Receipt) -> bool {
        self.id == receipt.id && self.epoch == receipt.epoch
    }
    fn current_completed(self, applied: &Applied, snapshot: Snapshot) -> bool {
        if self.retired || snapshot.busy || !self.action.matches_applied(applied) {
            return false;
        }
        if self.action == Action::Rekey {
            // Core intentionally rotates epoch and locks after commit.
            snapshot.status == Status::Locked && self.epoch.checked_add(1) == Some(snapshot.epoch)
        } else {
            snapshot.status == Status::Unlocked && snapshot.epoch == self.epoch
        }
    }
}
struct Pending {
    gate: ReceiptGate,
    task: Task,
}

struct Draft {
    token: Rc<()>,
    epoch: u64,
    action: Action,
    target: Option<SecretMetadata>,
    label: Option<Entity<InputState>>,
    secrets: Vec<Entity<InputState>>,
    scope: FocusHandle,
    _leave: Subscription,
}
impl Draft {
    fn fields(&self) -> impl Iterator<Item = &Entity<InputState>> {
        self.label.iter().chain(self.secrets.iter())
    }
    fn clear(&self, window: &mut Window, cx: &mut Context<Workspace>) {
        for field in self.fields() {
            field.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.fields().any(|field| field.read(cx).is_composing())
    }
    fn valid(&self, cx: &App) -> bool {
        if let Some(label) = &self.label {
            let text = label.read(cx).text();
            if !(1..=128).contains(&text.len()) || text.chars().any(char::is_control) {
                return false;
            }
        }
        if self
            .secrets
            .iter()
            .any(|field| !(1..=4096).contains(&field.read(cx).text().len()))
        {
            return false;
        }
        let count = self.secrets.len();
        match self.action {
            Action::Create => {
                count == 2
                    && self.secrets[0].read(cx).text().chars().count() >= 12
                    && same_text(&self.secrets[0], &self.secrets[1], cx)
            }
            Action::Unlock | Action::Insert(_) | Action::Replace(_) => count == 1,
            Action::Remove(_) => count == 0,
            Action::Rekey => {
                count == 3
                    && self.secrets[1].read(cx).text().chars().count() >= 12
                    && same_text(&self.secrets[1], &self.secrets[2], cx)
            }
            Action::List => false,
        }
    }
    fn operation(&self, cx: &App) -> Option<Operation> {
        if !self.valid(cx) {
            return None;
        }
        // Read only once into the consuming zeroizing core constructor.
        let master = |index: usize| {
            MasterPassword::from_string(self.secrets[index].read(cx).text().to_string()).ok()
        };
        let value = || SecretValue::from_string(self.secrets[0].read(cx).text().to_string()).ok();
        let label = || {
            self.label
                .as_ref()
                .map(|field| field.read(cx).text().to_string())
        };
        match self.action {
            Action::Create => Some(Operation::Create(master(0)?)),
            Action::Unlock => Some(Operation::Unlock(master(0)?)),
            Action::Insert(kind) => Some(Operation::Insert {
                kind,
                label: label()?,
                value: value()?,
            }),
            Action::Replace(reference) => Some(Operation::Replace {
                reference,
                label: label()?,
                value: value()?,
            }),
            Action::Remove(reference) => Some(Operation::Remove(reference)),
            Action::Rekey => Some(Operation::Rekey {
                old: master(0)?,
                new: master(1)?,
            }),
            Action::List => None,
        }
    }
}
fn same_text(a: &Entity<InputState>, b: &Entity<InputState>, cx: &App) -> bool {
    // Borrow rope iterators rather than materializing temporary secret strings.
    a.read(cx).text().chars().eq(b.read(cx).text().chars())
}

struct ConnectPick {
    token: Rc<()>,
    epoch: u64,
    metadata: SecretMetadata,
}
struct VaultLaunch {
    owner: EntityId,
    epoch: u64,
    panel: Rc<()>,
    started: Rc<Cell<bool>>,
    scope: Option<RestoreScope>,
}
impl VaultLaunch {
    fn matches(&self, owner: EntityId, panel: &Rc<()>, epoch: u64) -> bool {
        self.owner == owner && self.epoch == epoch && Rc::ptr_eq(&self.panel, panel)
    }
    fn allows_scope(&self, current: RestoreScope) -> bool {
        self.scope.is_none_or(|scope| scope == current)
    }
}
#[derive(Default)]
pub(super) struct VaultUi {
    worker: Option<VaultWorker>,
    panel: Option<Rc<()>>,
    draft: Option<Draft>,
    pending: Option<Pending>,
    rows: Vec<SecretMetadata>,
    rows_epoch: Option<u64>,
    notice: Option<String>,
    requires_ack: bool,
    last: Option<Snapshot>,
    connect_pick: Option<ConnectPick>,
    launch: Option<VaultLaunch>,
    bindings: BindingUi,
}
impl VaultUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some()
    }
    fn snapshot(&self) -> Snapshot {
        self.worker
            .as_ref()
            .map(VaultWorker::snapshot)
            .unwrap_or(Snapshot {
                epoch: 0,
                status: Status::Closed,
                busy: false,
            })
    }
    fn busy(&self) -> bool {
        self.pending.is_some() || self.bindings.busy() || self.snapshot().busy
    }
    fn clear_rows(&mut self) {
        self.rows.clear();
        self.rows_epoch = None;
        self.connect_pick = None;
        self.bindings.clear_metadata();
    }
    fn exact_row(&self, epoch: u64, target: &SecretMetadata) -> bool {
        self.rows_epoch == Some(epoch) && self.rows.contains(target)
    }
    fn ready_to_close(&self) -> bool {
        !self.busy()
            && self.launch.is_none()
            && !self.requires_ack
            && matches!(
                self.snapshot().status,
                Status::Locked | Status::Unavailable(_) | Status::Closed
            )
    }
    fn submit(&mut self, epoch: u64, action: Action, op: Operation, locale: Locale) -> bool {
        if self.pending.is_some() || self.bindings.busy() {
            return false;
        }
        let Some(worker) = &self.worker else {
            return false;
        };
        match worker.submit(epoch, op) {
            Ok(task) => {
                let gate = ReceiptGate {
                    id: task.id(),
                    epoch: task.epoch(),
                    action,
                    retired: false,
                };
                self.pending = Some(Pending { gate, task });
                true
            }
            Err(error) => {
                self.notice =
                    Some(VaultText::VaultAdmissionRejected([format!("{error:?}")]).text(locale));
                false
            }
        }
    }
    fn refresh_rows(&mut self, locale: Locale) {
        let snapshot = self.snapshot();
        self.clear_rows();
        if snapshot.status == Status::Unlocked && !snapshot.busy && self.pending.is_none() {
            let prior = self.notice.clone();
            if !self.submit(snapshot.epoch, Action::List, Operation::List, locale)
                && let Some(prior) = prior
            {
                self.notice = Some(VaultText::VaultRefreshRejected([prior]).text(locale));
            }
        }
    }
    fn request_lock(&mut self) {
        self.clear_rows();
        self.bindings.retire();
        if let Some(p) = self.pending.as_mut() {
            p.gate.retired = true;
            p.task.cancel();
        }
        if let Some(worker) = &self.worker {
            let snap = worker.snapshot();
            if !matches!(
                snap.status,
                Status::Closed | Status::Unavailable(_) | Status::Locking
            ) && (snap.status != Status::Locked || snap.busy)
            {
                worker.request_lock();
            }
        }
    }
    fn receipt(&mut self, gate: ReceiptGate, receipt: Receipt, visible: bool, locale: Locale) {
        let snap = self.snapshot();
        if !gate.exact(&receipt) {
            self.request_lock();
            self.requires_ack = true;
            self.notice = Some(UiMessage::VaultReceiptMismatch.text(locale).into());
            return;
        }
        match receipt.outcome {
            Outcome::Completed(applied) => {
                if !gate.action.matches_applied(&applied) {
                    self.request_lock();
                    self.requires_ack = true;
                    self.notice = Some(UiMessage::VaultReceiptUnknown.text(locale).into());
                    return;
                }
                if !visible || !gate.current_completed(&applied, snap) {
                    // A completed mutation may have crossed the commit point
                    // before a subsequent UI lock/focus retirement.
                    self.request_lock();
                    self.requires_ack = gate.action.mutates();
                    self.notice = Some(
                        if gate.action.mutates() {
                            UiMessage::VaultRetiredCommitted.text(locale)
                        } else {
                            UiMessage::VaultRetiredResult.text(locale)
                        }
                        .into(),
                    );
                    return;
                }
                match applied {
                    Applied::Listed(rows) => {
                        self.rows = rows;
                        self.rows_epoch = Some(snap.epoch);
                        if self.notice.is_none() {
                            self.notice =
                                Some(UiMessage::VaultMetadataRefreshed.text(locale).into());
                        }
                    }
                    Applied::ProfileBound(_) => {
                        // Core binding exists but this panel does not yet
                        // admit that operation. Never consume an unsolicited receipt.
                        self.request_lock();
                        self.requires_ack = true;
                        self.notice = Some(UiMessage::VaultUnexpectedBinding.text(locale).into());
                    }
                    Applied::Rekeyed => {
                        self.clear_rows();
                        self.notice = Some(UiMessage::VaultRekeyed.text(locale).into());
                    }
                    Applied::Created
                    | Applied::Unlocked
                    | Applied::Inserted(_)
                    | Applied::Replaced(_)
                    | Applied::Removed => {
                        self.notice = Some(
                            match gate.action {
                                Action::Create => UiMessage::VaultCreated.text(locale),
                                Action::Unlock => UiMessage::VaultUnlocked.text(locale),
                                Action::Insert(_) => UiMessage::VaultInserted.text(locale),
                                Action::Replace(_) => UiMessage::VaultReplaced.text(locale),
                                Action::Remove(_) => UiMessage::VaultRemoved.text(locale),
                                _ => UiMessage::VaultCompleted.text(locale),
                            }
                            .into(),
                        );
                        self.refresh_rows(locale);
                    }
                }
            }
            Outcome::Failed(error) => {
                self.notice =
                    Some(VaultText::VaultOperationFailed([error.to_string()]).text(locale));
                if snap.status != Status::Unlocked || snap.epoch != gate.epoch {
                    self.clear_rows();
                } else if gate.action.mutates() {
                    // Conservative: re-list before admitting another editing operation.
                    self.refresh_rows(locale);
                }
            }
            Outcome::CancelledBeforeExecution => {
                self.clear_rows();
                self.notice = Some(UiMessage::VaultCancelledBeforeExecution.text(locale).into());
            }
            Outcome::Retired { committed } => {
                self.clear_rows();
                if committed {
                    self.requires_ack = true;
                    self.notice = Some(UiMessage::VaultLockCommitted.text(locale).into());
                } else {
                    self.notice = Some(UiMessage::VaultRetiredUnconfirmed.text(locale).into());
                }
            }
            Outcome::WorkerStopped => {
                self.request_lock();
                self.requires_ack = true;
                self.notice = Some(UiMessage::VaultWorkerUnknown.text(locale).into());
            }
        }
    }
}

impl Workspace {
    pub(crate) fn vault_scope(
        &self,
        owner: EntityId,
        panel: &Rc<()>,
        epoch: u64,
    ) -> Option<RestoreScope> {
        let launch = self.vault_ui.launch.as_ref()?;
        let snapshot = self.vault_ui.snapshot();
        if !launch.matches(owner, panel, epoch)
            || self
                .vault_ui
                .panel
                .as_ref()
                .is_none_or(|active| !Rc::ptr_eq(active, panel))
            || snapshot.status != Status::Unlocked
            || snapshot.epoch != epoch
            || !snapshot.busy
            || !self.vault_surface_clear()
            || self.vault_ui.requires_ack
            || self.vault_ui.draft.is_some()
        {
            return None;
        }
        let tab = self.active()?;
        if tab.active != owner
            || tab.panes.len() != 1
            || !matches!(&tab.view,TerminalTab::One(pane) if pane.entity_id()==owner)
        {
            return None;
        }
        let current = RestoreScope {
            tab: tab.id,
            owner,
            context: self.files_context,
            close_epoch: self.close_epoch,
        };
        if !launch.allows_scope(current) {
            return None;
        }
        Some(current)
    }
    fn pick_vault_connection(
        &mut self,
        panel: &Rc<()>,
        epoch: u64,
        metadata: SecretMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.vault_current(panel, window, cx)
            || self.vault_ui.busy()
            || self.vault_ui.bindings.blocks_new()
            || self.vault_ui.launch.is_some()
            || self.vault_ui.requires_ack
            || self.vault_ui.draft.is_some()
            || metadata.reference.kind() != SecretKind::SshPassword
            || !self.vault_ui.exact_row(epoch, &metadata)
            || self.vault_ui.snapshot().epoch != epoch
            || self.vault_ui.snapshot().status != Status::Unlocked
        {
            return;
        }
        self.vault_ui.connect_pick = Some(ConnectPick {
            token: Rc::new(()),
            epoch,
            metadata,
        });
        cx.notify();
    }
    fn open_vault_pane(
        &mut self,
        panel: &Rc<()>,
        pick: &Rc<()>,
        saved: SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.vault_current(panel, window, cx)
            || self.vault_ui.busy()
            || self.vault_ui.bindings.blocks_new()
            || self.vault_ui.launch.is_some()
            || self.vault_ui.requires_ack
            || self.vault_ui.draft.is_some()
        {
            return;
        }
        if self
            .vault_ui
            .connect_pick
            .as_ref()
            .is_none_or(|choice| !Rc::ptr_eq(&choice.token, pick))
        {
            return;
        }
        let Some(choice) = self.vault_ui.connect_pick.take() else {
            return;
        };
        let snap = self.vault_ui.snapshot();
        if snap.epoch != choice.epoch
            || snap.status != Status::Unlocked
            || !self.vault_ui.exact_row(choice.epoch, &choice.metadata)
        {
            cx.notify();
            return;
        }
        let attempt = (|| {
            let store = self.profiles.snapshot_profile_store().ok()?;
            self.vault_ui
                .worker
                .as_ref()?
                .review_saved_password(store, &saved, choice.epoch, choice.metadata.reference)
                .ok()
        })();
        let Some(attempt) = attempt else {
            self.vault_ui.notice = Some(UiMessage::VaultSelectionChanged.text(locale).into());
            cx.notify();
            return;
        };
        let title = VaultText::VaultPaneTitle([saved.profile.label.to_string()]).text(locale);
        let initial = saved.profile.initial_dir.clone();
        let workspace = cx.weak_entity();
        let panel = panel.clone();
        let epoch = choice.epoch;
        let started = Rc::new(Cell::new(false));
        let pane = cx.new(|cx| {
            SshView::new_parked_saved_vault(
                attempt,
                choice.metadata,
                (panel.clone(), epoch, started.clone()),
                workspace,
                window,
                cx,
            )
        });
        self.add(title, TerminalTab::One(pane.clone()), initial, window, cx);
        let owner = pane.entity_id();
        self.vault_ui.launch = Some(VaultLaunch {
            owner,
            epoch,
            panel: panel.clone(),
            started,
            scope: None,
        });
        let scope = self.vault_scope(owner, &panel, epoch);
        self.vault_ui
            .launch
            .as_mut()
            .expect("just-created vault launch")
            .scope = scope;
        pane.update(cx, |pane, cx| pane.bind_vault_scope(scope, cx));
        self.vault_ui.notice = Some(UiMessage::VaultReviewPane.text(locale).into());
        cx.notify();
    }
    pub(super) fn retire_vault_pane(&mut self, cx: &mut Context<Self>) {
        self.vault_ui.connect_pick = None;
        if self.vault_ui.bindings.retire() {
            self.vault_ui.request_lock();
        }
        if let Some(owner) = self.vault_ui.launch.as_ref().map(|launch| launch.owner) {
            self.vault_ui.request_lock();
            if let Some(pane) = self
                .panes()
                .into_iter()
                .find(|pane| pane.entity_id() == owner)
            {
                pane.update(cx, |pane, cx| pane.retire_vault_launch(cx));
            }
        }
    }
    fn poll_vault_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let Some(launch) = self.vault_ui.launch.as_ref() else {
            return;
        };
        let owner = launch.owner;
        let started = launch.started.get();
        let pane = self.panes().into_iter().find(|p| p.entity_id() == owner);
        let Some(pane) = pane else {
            self.vault_ui.launch = None;
            self.vault_ui.request_lock();
            if started {
                self.vault_ui.requires_ack = true;
                self.vault_ui.notice = Some(UiMessage::VaultPaneRemoved.text(locale).into());
            }
            cx.notify();
            return;
        };
        if pane.read(cx).vault_shell_admitted() {
            self.vault_ui.launch = None;
            self.vault_ui.notice = Some(UiMessage::VaultShellConfirmed.text(locale).into());
            cx.notify();
            return;
        }
        if !pane.read(cx).vault_launch_pending() {
            self.vault_ui.launch = None;
            if started {
                self.vault_ui.requires_ack = true;
                self.vault_ui.notice = Some(UiMessage::VaultShellUnconfirmed.text(locale).into());
            } else {
                self.vault_ui.notice = Some(UiMessage::VaultAuthCancelled.text(locale).into());
            }
            cx.notify();
            return;
        }
        if !window.is_window_active()
            || self
                .vault_scope(owner, &launch.panel, launch.epoch)
                .is_none()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            self.retire_vault_pane(cx);
        }
    }
    pub(super) fn can_open_vault(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.vault_ui.panel_open()
            && self.vault_surface_clear()
            && self.profiles_visible()
            && self.allows_open_connection()
            && self.profiles.selection_idle()
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
            && !self.profiles.search_composing(cx)
            && self.close_notice.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && !self.group_connect.has_active_attempt()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.can_open_vault(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        if self.vault_ui.worker.is_none()
            || matches!(
                self.vault_ui.snapshot().status,
                Status::Closed | Status::Unavailable(_)
            )
        {
            match VaultWorker::start_default() {
                Ok(worker) => {
                    self.vault_ui.worker = Some(worker);
                    self.vault_ui.notice = None;
                }
                Err(error) => {
                    self.vault_ui.worker = None;
                    self.vault_ui.notice =
                        Some(VaultText::VaultStartFailed([error.to_string()]).text(locale));
                }
            }
        }
        self.cancel_pending_jump_reviews(cx);
        self.vault_ui.panel = Some(Rc::new(()));
        self.vault_ui.last = None;
        self.vault_ui.clear_rows();
        cx.notify();
    }
    fn vault_surface_clear(&self) -> bool {
        self.vault_other_surfaces_clear() && self.close_notice.is_none() && !self.show_files
    }

    // Shared with the narrow read-only binding-catalog recovery path. The
    // ordinary vault surface still additionally rejects close notice and Files.
    fn vault_other_surfaces_clear(&self) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !self.launcher_panel_open()
            && self.closing.is_none()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.scheduled_inventory.panel_open()
            && !self.docker_inventory.panel_open()
            && self.command_panel.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.network_diagnostic.panel_open()
            && !self.forwarding.panel_open()
            && !self.group_connect.preview_open()
            && !self.group_connect.has_active_attempt()
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.profiles.selection_idle()
    }

    // Closing/locking/acknowledging are safe revocations, even if another
    // sidebar has unexpectedly appeared from a stale control.
    fn vault_panel_current(
        &self,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.vault_ui
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(p, token))
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    fn vault_current(&self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.vault_panel_current(token, window, cx)
            && self.closing.is_none()
            && self.close_notice.is_none()
            && self.vault_surface_clear()
    }
    fn clear_vault_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(draft) = self.vault_ui.draft.take() {
            draft.clear(window, cx);
        }
    }
    pub(super) fn retire_vault_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let status = self.vault_ui.snapshot().status;
        let should_retire = self.vault_ui.draft.is_some()
            || self.vault_ui.bindings.has_current_review()
            || self
                .vault_ui
                .pending
                .as_ref()
                .is_some_and(|p| !p.gate.retired)
            || matches!(status, Status::Initializing | Status::Unlocked);
        if !should_retire {
            return;
        }
        self.clear_vault_draft(window, cx);
        self.retire_vault_pane(cx);
        self.vault_ui.request_lock();
        if !self.vault_ui.requires_ack {
            self.vault_ui.notice = Some(UiMessage::VaultWindowInactive.text(locale).into());
        }
        cx.notify();
    }
    fn lock_vault(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.vault_panel_current(token, window, cx) {
            return;
        }
        self.clear_vault_draft(window, cx);
        self.retire_vault_pane(cx);
        self.vault_ui.request_lock();
        if !self.vault_ui.requires_ack {
            self.vault_ui.notice = Some(UiMessage::VaultLockRequested.text(locale).into());
        }
        cx.notify();
    }
    fn close_vault(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.vault_panel_current(token, window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.clear_vault_draft(window, cx);
        self.retire_vault_pane(cx);
        if self.vault_ui.bindings.refresh_required {
            self.vault_ui.request_lock();
            if !self.vault_ui.requires_ack {
                self.vault_ui.notice =
                    Some(UiMessage::VaultBindingReloadRequired.text(locale).into());
            }
            cx.notify();
            return;
        }
        if self.vault_ui.ready_to_close() {
            self.vault_ui.clear_rows();
            self.vault_ui.panel = None;
        } else {
            self.vault_ui.request_lock();
            if !self.vault_ui.requires_ack {
                self.vault_ui.notice = Some(UiMessage::VaultCloseWait.text(locale).into());
            }
        }
        cx.notify();
    }
    pub(super) fn guard_vault_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let locale = active(cx).effective;
        if self.vault_ui.worker.is_none()
            && !self.vault_ui.requires_ack
            && self.vault_ui.pending.is_none()
            && !self.vault_ui.bindings.busy()
        {
            self.clear_vault_draft(window, cx);
            return true;
        }
        if self.vault_ui.ready_to_close() {
            self.clear_vault_draft(window, cx);
            return true;
        }
        self.clear_vault_draft(window, cx);
        self.retire_vault_pane(cx);
        self.vault_ui.request_lock();
        if self.vault_ui.panel.is_none() {
            self.vault_ui.panel = Some(Rc::new(()));
        }
        if !self.vault_ui.requires_ack {
            self.vault_ui.notice = Some(UiMessage::VaultWindowCloseWait.text(locale).into());
        }
        cx.notify();
        false
    }
    fn acknowledge_vault(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.vault_panel_current(token, window, cx)
            || !self.vault_ui.requires_ack
            || self.vault_ui.busy()
        {
            return;
        }
        self.vault_ui.requires_ack = false;
        self.vault_ui.notice = Some(
            if self.vault_ui.bindings.refresh_required {
                UiMessage::VaultAckBinding.text(locale)
            } else {
                UiMessage::VaultAckVault.text(locale)
            }
            .into(),
        );
        cx.notify();
    }
    pub(super) fn poll_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        self.poll_bindings(window, cx);
        self.poll_vault_pane(window, cx);
        if self.vault_ui.worker.is_none() {
            return;
        }
        if !window.is_window_active() || (self.vault_ui.panel_open() && !self.vault_surface_clear())
        {
            self.retire_vault_window(window, cx);
        }
        let snapshot = self.vault_ui.snapshot();
        if self
            .vault_ui
            .rows_epoch
            .is_some_and(|epoch| epoch != snapshot.epoch || snapshot.status != Status::Unlocked)
        {
            self.vault_ui.clear_rows();
            cx.notify();
        }
        if self
            .vault_ui
            .draft
            .as_ref()
            .is_some_and(|d| d.epoch != snapshot.epoch || !d.action.allowed(snapshot.status))
        {
            self.clear_vault_draft(window, cx);
            cx.notify();
        }
        if let Some(receipt) = self.vault_ui.pending.as_mut().and_then(|p| p.task.poll()) {
            let pending = self.vault_ui.pending.take().expect("receipt owner");
            let visible = self.vault_ui.panel_open()
                && window.is_window_active()
                && self.vault_surface_clear();
            self.vault_ui
                .receipt(pending.gate, receipt, visible, locale);
            cx.notify();
        }
        let snapshot = self.vault_ui.snapshot();
        if self.vault_ui.last != Some(snapshot) {
            self.vault_ui.last = Some(snapshot);
            cx.notify();
        }
    }

    fn begin_vault_action(
        &mut self,
        panel: &Rc<()>,
        epoch: u64,
        action: Action,
        target: Option<SecretMetadata>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.vault_current(panel, window, cx)
            || self.vault_ui.busy()
            || self.vault_ui.bindings.blocks_new()
            || self.vault_ui.launch.is_some()
            || self.vault_ui.requires_ack
            || self.vault_ui.draft.is_some()
        {
            return;
        }
        let snapshot = self.vault_ui.snapshot();
        if snapshot.epoch != epoch || !action.allowed(snapshot.status) {
            return;
        }
        match (action, &target) {
            (Action::Replace(reference) | Action::Remove(reference), Some(target))
                if reference == target.reference && self.vault_ui.exact_row(epoch, target) => {}
            (Action::Replace(_) | Action::Remove(_), _) => return,
            (_, None) => {}
            _ => return,
        }
        self.vault_ui.connect_pick = None;
        if action == Action::List {
            self.vault_ui.notice = None;
            self.vault_ui.refresh_rows(locale);
            cx.notify();
            return;
        }
        let token = Rc::new(());
        let field = |window: &mut Window, cx: &mut Context<Self>, text: &'static str| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder(text)
            })
        };
        let secrets = match action {
            Action::Create => vec![
                field(window, cx, UiMessage::VaultNewMaster.text(locale)),
                field(window, cx, UiMessage::VaultRepeatMaster.text(locale)),
            ],
            Action::Unlock => vec![field(window, cx, UiMessage::VaultMaster.text(locale))],
            Action::Insert(_) | Action::Replace(_) => {
                vec![field(window, cx, UiMessage::VaultNewSecret.text(locale))]
            }
            Action::Rekey => vec![
                field(window, cx, UiMessage::VaultOldMaster.text(locale)),
                field(window, cx, UiMessage::VaultNewMaster.text(locale)),
                field(window, cx, UiMessage::VaultRepeatNewMaster.text(locale)),
            ],
            Action::Remove(_) | Action::List => Vec::new(),
        };
        let label = matches!(action, Action::Insert(_) | Action::Replace(_)).then(|| {
            let value = target.as_ref().map(|t| t.label.clone()).unwrap_or_default();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .context_menu(false)
                    .default_value(value)
                    .placeholder(UiMessage::VaultNonsecretLabel.text(locale))
            })
        });
        let scope = cx.focus_handle();
        let leave_token = token.clone();
        let leave_panel = panel.clone();
        let leave = cx.on_focus_out(&scope, window, move |this, _, window, cx| {
            if this
                .vault_ui
                .panel
                .as_ref()
                .is_some_and(|p| Rc::ptr_eq(p, &leave_panel))
                && this
                    .vault_ui
                    .draft
                    .as_ref()
                    .is_some_and(|d| Rc::ptr_eq(&d.token, &leave_token))
            {
                this.clear_vault_draft(window, cx);
                this.vault_ui.notice = Some(UiMessage::VaultFocusLost.text(locale).into());
                cx.notify();
            }
        });
        let focus = label.as_ref().or_else(|| secrets.first()).cloned();
        self.vault_ui.draft = Some(Draft {
            token: token.clone(),
            epoch,
            action,
            target,
            label,
            secrets,
            scope: scope.clone(),
            _leave: leave,
        });
        self.vault_ui.notice = None;
        let weak = cx.weak_entity();
        let panel = panel.clone();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && weak.upgrade().is_some_and(|w| {
                    let this = w.read(cx);
                    this.vault_ui
                        .panel
                        .as_ref()
                        .is_some_and(|p| Rc::ptr_eq(p, &panel))
                        && this
                            .vault_ui
                            .draft
                            .as_ref()
                            .is_some_and(|d| Rc::ptr_eq(&d.token, &token))
                })
            {
                if let Some(field) = focus {
                    field.read(cx).focus_handle(cx).focus(window, cx);
                } else {
                    scope.focus(window, cx);
                }
            }
        });
        cx.notify();
    }
    fn cancel_vault_draft(
        &mut self,
        panel: &Rc<()>,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if self
            .vault_ui
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(p, panel))
            && self
                .vault_ui
                .draft
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(&d.token, token))
        {
            self.clear_vault_draft(window, cx);
            self.vault_ui.notice = Some(UiMessage::VaultReviewCancelled.text(locale).into());
            cx.notify();
        }
    }
    fn submit_vault_draft(
        &mut self,
        panel: &Rc<()>,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.vault_current(panel, window, cx)
            || self.vault_ui.busy()
            || self.vault_ui.bindings.blocks_new()
            || self.vault_ui.requires_ack
        {
            return;
        }
        let Some(draft) = self
            .vault_ui
            .draft
            .as_ref()
            .filter(|d| Rc::ptr_eq(&d.token, token))
        else {
            return;
        };
        let snap = self.vault_ui.snapshot();
        let exact = snap.epoch == draft.epoch
            && draft.action.allowed(snap.status)
            && draft.scope.contains_focused(window, cx)
            && match (draft.action, draft.target.as_ref()) {
                (Action::Replace(reference) | Action::Remove(reference), Some(target)) => {
                    target.reference == reference && self.vault_ui.exact_row(draft.epoch, target)
                }
                (Action::Replace(_) | Action::Remove(_), None) => false,
                (_, None) => true,
                (_, Some(_)) => false,
            };
        if !exact {
            self.clear_vault_draft(window, cx);
            self.vault_ui.notice = Some(UiMessage::VaultReviewChanged.text(locale).into());
            cx.notify();
            return;
        }
        if draft.composing(cx) {
            return;
        }
        let action = draft.action;
        let epoch = draft.epoch;
        let op = draft.operation(cx);
        self.clear_vault_draft(window, cx);
        if let Some(op) = op {
            self.vault_ui.notice = None;
            self.vault_ui.submit(epoch, action, op, locale);
        } else {
            self.vault_ui.notice = Some(UiMessage::VaultInvalidInput.text(locale).into());
        }
        cx.notify();
    }
    pub(super) fn render_vault_panel(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let panel = self.vault_ui.panel.as_ref()?.clone();
        let snapshot = self.vault_ui.snapshot();
        let busy = self.vault_ui.busy();
        let can_act = !busy
            && !self.vault_ui.requires_ack
            && self.vault_ui.draft.is_none()
            && self.vault_ui.launch.is_none()
            && !self.vault_ui.bindings.blocks_new();
        let status = match snapshot.status {
            Status::Initializing => UiMessage::VaultInitializing.text(locale).into(),
            Status::Locked => UiMessage::VaultLocked.text(locale).into(),
            Status::Unlocked => UiMessage::VaultMetadataOnly.text(locale).into(),
            Status::Locking => UiMessage::VaultLocking.text(locale).into(),
            Status::Unavailable(error) => {
                VaultText::VaultUnavailable([error.to_string()]).text(locale)
            }
            Status::Closed => UiMessage::VaultWorkerClosed.text(locale).into(),
        };
        let lock = panel.clone();
        let close = panel.clone();
        let ack = panel.clone();
        let mut root = div()
            .id("native-vault-panel")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .gap_2()
            .p_2()
            .child(div().text_sm().child(UiMessage::VaultTitle.text(locale)))
            .child(div().text_xs().child(UiMessage::VaultIntro.text(locale)))
            .child(div().text_sm().child(status))
            .when(busy, |r| {
                r.child(div().text_xs().child(UiMessage::VaultBusy.text(locale)))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("vault-lock")
                            .xsmall()
                            .label(UiMessage::VaultLockCancel.text(locale))
                            .disabled(
                                matches!(
                                    snapshot.status,
                                    Status::Closed | Status::Unavailable(_) | Status::Locking
                                ) || (snapshot.status == Status::Locked && !busy),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.lock_vault(&lock, window, cx)
                            })),
                    )
                    .child(
                        Button::new("vault-close")
                            .xsmall()
                            .ghost()
                            .label(UiMessage::VaultClose.text(locale))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_vault(&close, window, cx)
                            })),
                    ),
            )
            .children(
                self.vault_ui
                    .notice
                    .as_ref()
                    .map(|s| div().text_xs().child(s.clone())),
            )
            .when(self.vault_ui.requires_ack, |r| {
                r.child(
                    Button::new("vault-ack")
                        .xsmall()
                        .primary()
                        .label(UiMessage::VaultAcknowledge.text(locale))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.acknowledge_vault(&ack, window, cx)
                        })),
                )
            });
        root = root.child(self.render_binding_section(&panel, cx));
        let v6_enabled = self
            .profiles
            .snapshot_profile_store()
            .ok()
            .and_then(|store| store.vault_catalog_revision())
            .is_some();
        let epoch = snapshot.epoch;
        if snapshot.status == Status::Locked {
            let create = panel.clone();
            let unlock = panel.clone();
            root = root
                .child(div().text_xs().child(UiMessage::VaultFirstUse.text(locale)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("vault-create")
                                .xsmall()
                                .label(UiMessage::VaultCreate.text(locale))
                                .disabled(!can_act)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_vault_action(
                                        &create,
                                        epoch,
                                        Action::Create,
                                        None,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new("vault-unlock")
                                .xsmall()
                                .primary()
                                .label(UiMessage::VaultUnlock.text(locale))
                                .disabled(!can_act)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_vault_action(
                                        &unlock,
                                        epoch,
                                        Action::Unlock,
                                        None,
                                        window,
                                        cx,
                                    )
                                })),
                        ),
                );
        } else if snapshot.status == Status::Unlocked {
            let refresh = panel.clone();
            let rekey = panel.clone();
            root = root
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new("vault-refresh")
                                .xsmall()
                                .label(UiMessage::VaultRefreshMetadata.text(locale))
                                .disabled(!can_act)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_vault_action(
                                        &refresh,
                                        epoch,
                                        Action::List,
                                        None,
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new("vault-rekey")
                                .xsmall()
                                .label(UiMessage::VaultChangeMaster.text(locale))
                                .disabled(!can_act)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_vault_action(
                                        &rekey,
                                        epoch,
                                        Action::Rekey,
                                        None,
                                        window,
                                        cx,
                                    )
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .child(UiMessage::VaultEnterCredential.text(locale)),
                )
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [
                            SecretKind::SshPassword,
                            SecretKind::KeyPassphrase,
                            SecretKind::ProxyUsername,
                            SecretKind::ProxyPassword,
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, kind)| {
                            let token = panel.clone();
                            Button::new(("vault-insert", i))
                                .xsmall()
                                .label(kind_label(kind, locale))
                                .disabled(!can_act)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_vault_action(
                                        &token,
                                        epoch,
                                        Action::Insert(kind),
                                        None,
                                        window,
                                        cx,
                                    )
                                }))
                        }),
                    ),
                );
            if let Some(pick) = &self.vault_ui.connect_pick {
                let pick_token = pick.token.clone();
                let cancel_token = pick.token.clone();
                let selected = pick.metadata.label.escape_debug().to_string();
                let profiles = self
                    .profiles
                    .snapshot_profile_store()
                    .ok()
                    .map(|store| store.search_records(""))
                    .unwrap_or_default();
                root = root
                    .child(
                        div()
                            .text_xs()
                            .child(VaultText::VaultPickConnection([selected]).text(locale)),
                    )
                    .child(
                        Button::new("vault-picker-cancel")
                            .xsmall()
                            .label(UiMessage::VaultCancelSelection.text(locale))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .vault_ui
                                    .connect_pick
                                    .as_ref()
                                    .is_some_and(|p| Rc::ptr_eq(&p.token, &cancel_token))
                                {
                                    this.vault_ui.connect_pick = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .children(
                        profiles
                            .into_iter()
                            .filter(|saved| {
                                saved.profile.auth == ProfileAuth::Password
                                    && saved.profile.proxy.is_none()
                                    && saved.profile.jump_profile_id.is_none()
                                    && saved
                                        .profile
                                        .vault_password_ref
                                        .as_deref()
                                        .is_none_or(|bound| *bound == pick.metadata.reference)
                            })
                            .take(100)
                            .map(|saved| {
                                let saved = saved.clone();
                                let token = panel.clone();
                                let pick = pick_token.clone();
                                Button::new(format!("vault-connect-{}", saved.id.as_str()))
                                    .xsmall()
                                    .label(format!(
                                        "{} · {}@{}",
                                        saved.profile.label.escape_debug(),
                                        saved.profile.user.escape_debug(),
                                        saved.profile.address.escape_debug()
                                    ))
                                    .disabled(!can_act)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_vault_pane(
                                            &token,
                                            &pick,
                                            saved.clone(),
                                            window,
                                            cx,
                                        )
                                    }))
                            }),
                    );
            }
            if self.vault_ui.rows_epoch == Some(epoch) {
                root = root
                    .child(
                        div().text_xs().child(
                            VaultText::VaultMetadataCount([self.vault_ui.rows.len().to_string()])
                                .text(locale),
                        ),
                    )
                    .children(self.vault_ui.rows.iter().map(|row| {
                        let replace = row.clone();
                        let remove = row.clone();
                        let replace_token = panel.clone();
                        let remove_token = panel.clone();
                        let launch_token = panel.clone();
                        let launch_row = row.clone();
                        let bind_token = panel.clone();
                        let bind_row = row.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_1()
                            .border_b_1()
                            .child(div().text_sm().child(format!(
                                "{} · {}",
                                kind_label(row.reference.kind(), locale),
                                row.label.escape_debug()
                            )))
                            .child(
                                div().text_xs().child(
                                    VaultText::VaultReference([
                                        row.reference.id_hex().to_string(),
                                        row.reference.revision().to_string(),
                                    ])
                                    .text(locale),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(
                                        Button::new(format!(
                                            "vault-replace-{}",
                                            row.reference.id_hex()
                                        ))
                                        .xsmall()
                                        .label(UiMessage::VaultReplace.text(locale))
                                        .disabled(!can_act)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.begin_vault_action(
                                                    &replace_token,
                                                    epoch,
                                                    Action::Replace(replace.reference),
                                                    Some(replace.clone()),
                                                    window,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    )
                                    .when(row.reference.kind() == SecretKind::SshPassword, |bar| {
                                        bar.child(
                                            Button::new(format!(
                                                "vault-use-{}",
                                                row.reference.id_hex()
                                            ))
                                            .xsmall()
                                            .label(UiMessage::VaultOneShotSsh.text(locale))
                                            .disabled(!can_act)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.pick_vault_connection(
                                                    &launch_token,
                                                    epoch,
                                                    launch_row.clone(),
                                                    window,
                                                    cx,
                                                )
                                            })),
                                        )
                                    })
                                    .when(
                                        row.reference.kind() == SecretKind::SshPassword
                                            && v6_enabled,
                                        |bar| {
                                            bar.child(
                                                Button::new(format!(
                                                    "vault-bind-{}",
                                                    row.reference.id_hex()
                                                ))
                                                .xsmall()
                                                .label(UiMessage::VaultSaveBinding.text(locale))
                                                .disabled(
                                                    !can_act
                                                        || self.vault_ui.connect_pick.is_some(),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.begin_binding_pick(
                                                            &bind_token,
                                                            epoch,
                                                            bind_row.clone(),
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                )),
                                            )
                                        },
                                    )
                                    .child(
                                        Button::new(format!(
                                            "vault-remove-{}",
                                            row.reference.id_hex()
                                        ))
                                        .xsmall()
                                        .label(UiMessage::VaultDelete.text(locale))
                                        .disabled(!can_act)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.begin_vault_action(
                                                    &remove_token,
                                                    epoch,
                                                    Action::Remove(remove.reference),
                                                    Some(remove.clone()),
                                                    window,
                                                    cx,
                                                )
                                            }),
                                        ),
                                    ),
                            )
                    }));
            }
        }
        if let Some(draft) = &self.vault_ui.draft {
            let token = draft.token.clone();
            let cancel_token = token.clone();
            let submit_panel = panel.clone();
            let cancel_panel = panel.clone();
            let mut review = div()
                .track_focus(&draft.scope)
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .child(div().text_sm().child(action_label(draft.action, locale)))
                .children(draft.target.as_ref().map(|row| {
                    div().text_xs().child(
                        VaultText::VaultReviewReference([
                            kind_label(row.reference.kind(), locale).to_string(),
                            row.label.escape_debug().to_string(),
                            row.reference.id_hex().to_string(),
                            row.reference.revision().to_string(),
                        ])
                        .text(locale),
                    )
                }))
                .when(draft.action == Action::Rekey, |p| {
                    p.child(
                        div()
                            .text_xs()
                            .child(UiMessage::VaultRekeyWarning.text(locale)),
                    )
                })
                .when(
                    matches!(draft.action, Action::Remove(_) | Action::Replace(_)),
                    |p| {
                        p.child(
                            div()
                                .text_xs()
                                .child(UiMessage::VaultReplaceDeleteWarning.text(locale)),
                        )
                    },
                )
                .children(draft.label.as_ref().map(|field| Input::new(field).small()))
                .children(draft.secrets.iter().map(|field| Input::new(field).small()));
            review = review.child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("vault-submit")
                            .small()
                            .primary()
                            .label(UiMessage::VaultConfirm.text(locale))
                            .disabled(busy || draft.composing(cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.submit_vault_draft(&submit_panel, &token, window, cx)
                            })),
                    )
                    .child(
                        Button::new("vault-cancel-draft")
                            .small()
                            .ghost()
                            .label(UiMessage::VaultCancelClear.text(locale))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.cancel_vault_draft(&cancel_panel, &cancel_token, window, cx)
                            })),
                    ),
            );
            root = root.child(review);
        }
        Some(root.into_any_element())
    }
}

fn kind_label(kind: SecretKind, locale: Locale) -> &'static str {
    match kind {
        SecretKind::SshPassword => UiMessage::VaultSshPassword.text(locale),
        SecretKind::KeyPassphrase => UiMessage::VaultKeyPassphrase.text(locale),
        SecretKind::ProxyUsername => UiMessage::VaultProxyUsername.text(locale),
        SecretKind::ProxyPassword => UiMessage::VaultProxyPassword.text(locale),
    }
}
fn action_label(action: Action, locale: Locale) -> &'static str {
    match action {
        Action::Create => UiMessage::VaultReviewCreate.text(locale),
        Action::Unlock => UiMessage::VaultReviewUnlock.text(locale),
        Action::List => UiMessage::VaultRefreshMetadata.text(locale),
        Action::Insert(_) => UiMessage::VaultReviewInsert.text(locale),
        Action::Replace(_) => UiMessage::VaultReviewReplace.text(locale),
        Action::Remove(_) => UiMessage::VaultReviewDelete.text(locale),
        Action::Rekey => UiMessage::VaultReviewRekey.text(locale),
    }
}

#[cfg(test)]
mod tests {
    #[::core::prelude::v1::test]
    fn vault_launch_scope_rejects_panel_epoch_owner_and_layout_replacement() {
        let panel = Rc::new(());
        let owner = EntityId::from(12u64);
        let scope = RestoreScope::fixture(8, 12, 4);
        let launch = VaultLaunch {
            owner,
            epoch: 3,
            panel: panel.clone(),
            started: Rc::new(Cell::new(false)),
            scope: Some(scope),
        };
        assert!(launch.matches(owner, &panel, 3));
        assert!(launch.allows_scope(scope));
        assert!(!launch.matches(owner, &Rc::new(()), 3));
        assert!(!launch.matches(owner, &panel, 4));
        assert!(!launch.matches(EntityId::from(13u64), &panel, 3));
        assert!(!launch.allows_scope(RestoreScope::fixture(8, 12, 5)));
        assert!(!launch.allows_scope(RestoreScope::fixture(9, 12, 4)));
    }

    use super::*;
    use session_core::vault::Vault;

    fn snap(epoch: u64, status: Status) -> Snapshot {
        Snapshot {
            epoch,
            status,
            busy: false,
        }
    }
    #[::core::prelude::v1::test]
    fn current_receipt_gate_requires_exact_epoch_kind_and_worker_idle() {
        let gate = ReceiptGate {
            id: 8,
            epoch: 3,
            action: Action::Unlock,
            retired: false,
        };
        let receipt = Receipt {
            id: 8,
            epoch: 3,
            outcome: Outcome::Completed(Applied::Unlocked),
        };
        assert!(gate.exact(&receipt));
        assert!(gate.current_completed(&Applied::Unlocked, snap(3, Status::Unlocked)));
        assert!(!gate.current_completed(&Applied::Created, snap(3, Status::Unlocked)));
        assert!(!gate.current_completed(&Applied::Unlocked, snap(4, Status::Unlocked)));
        assert!(!gate.current_completed(
            &Applied::Unlocked,
            Snapshot {
                busy: true,
                ..snap(3, Status::Unlocked)
            }
        ));
        assert!(
            !ReceiptGate {
                retired: true,
                ..gate
            }
            .current_completed(&Applied::Unlocked, snap(3, Status::Unlocked))
        );
        assert!(!gate.exact(&Receipt { id: 9, ..receipt }));
        let rekey = ReceiptGate {
            action: Action::Rekey,
            ..gate
        };
        assert!(rekey.current_completed(&Applied::Rekeyed, snap(4, Status::Locked)));
        assert!(!rekey.current_completed(&Applied::Rekeyed, snap(3, Status::Locked)));
    }
    #[::core::prelude::v1::test]
    fn exact_metadata_and_replacement_requires_same_typed_id_next_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = Vault::at(tmp.path().to_path_buf()).unwrap();
        let lease = vault
            .create(MasterPassword::from_string("fixture master".into()).unwrap())
            .unwrap();
        let a = lease
            .insert(
                SecretKind::SshPassword,
                "fixture label".into(),
                SecretValue::from_string("fixture".into()).unwrap(),
            )
            .unwrap();
        let rows = lease.list().unwrap();
        let b = lease
            .replace(
                a,
                "fixture label".into(),
                SecretValue::from_string("changed".into()).unwrap(),
            )
            .unwrap();
        let other = lease
            .insert(
                SecretKind::SshPassword,
                "other".into(),
                SecretValue::from_string("fixture".into()).unwrap(),
            )
            .unwrap();
        let mut ui = VaultUi {
            rows,
            rows_epoch: Some(3),
            ..Default::default()
        };
        let row = ui.rows[0].clone();
        assert!(ui.exact_row(3, &row));
        assert!(!ui.exact_row(4, &row));
        assert!(!ui.exact_row(
            3,
            &SecretMetadata {
                reference: b,
                label: row.label.clone()
            }
        ));
        assert!(Action::Replace(a).matches_applied(&Applied::Replaced(b)));
        assert!(!Action::Replace(a).matches_applied(&Applied::Replaced(other)));
        assert!(!Action::Replace(a).matches_applied(&Applied::Replaced(a)));
        ui.clear_rows();
        assert!(!ui.exact_row(3, &row));
    }
    #[::core::prelude::v1::test]
    fn retired_commit_and_unknown_require_explicit_ack_and_no_close() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let mut ui = VaultUi::default();
            let gate = ReceiptGate {
                id: 1,
                epoch: 1,
                action: Action::Create,
                retired: true,
            };
            ui.receipt(
                gate,
                Receipt {
                    id: 1,
                    epoch: 1,
                    outcome: Outcome::Retired { committed: true },
                },
                false,
                locale,
            );
            assert!(ui.requires_ack && !ui.ready_to_close());
            assert_eq!(
                ui.notice.as_deref(),
                Some(UiMessage::VaultLockCommitted.text(locale))
            );
            ui.requires_ack = false;
            assert!(ui.ready_to_close());
            ui.receipt(
                gate,
                Receipt {
                    id: 1,
                    epoch: 1,
                    outcome: Outcome::WorkerStopped,
                },
                false,
                locale,
            );
            assert!(ui.requires_ack && !ui.ready_to_close());
            assert_eq!(
                ui.notice.as_deref(),
                Some(UiMessage::VaultWorkerUnknown.text(locale))
            );
            let mut never_started = VaultUi::default();
            never_started.receipt(
                gate,
                Receipt {
                    id: 1,
                    epoch: 1,
                    outcome: Outcome::CancelledBeforeExecution,
                },
                false,
                locale,
            );
            assert!(!never_started.requires_ack && never_started.ready_to_close());
            assert_eq!(
                never_started.notice.as_deref(),
                Some(UiMessage::VaultCancelledBeforeExecution.text(locale))
            );
        }
    }
}
