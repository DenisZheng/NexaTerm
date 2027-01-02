//! Explicit local workspace checkpoint and review. Restoring a layout creates
//! only fresh parked SSH panes; there is no implicit live connection.
use super::*;
mod final_close;
use super::snapshot_close_ledger::{Ticket, WriteKind};
use crate::localization::{UiMessage as M, tr};
pub(super) use final_close::{FinalClose, WindowConsent};
use gpui_kit::component::WindowExt;
use session_core::profiles::workspace_snapshot::startup_policy::{
    StartupBlock, StartupPlan, WorkspacePolicyStore,
    recording::{RecordingAuthority, RecordingOutcome, RecordingRejection},
};
use session_core::profiles::workspace_snapshot::{
    ApprovedWorkspace, Candidate, Capture, Layout, LoadedWorkspace, Ratio, StoredPane, StoredTab,
    WorkspaceReview, WorkspaceSnapshot, supports_snapshot_target,
};
use std::{
    cell::Cell,
    collections::BTreeSet,
    io,
    rc::Rc,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Instant,
};

pub(super) struct SnapshotPanel {
    token: Rc<()>,
    context: u64,
    close_epoch: u64,
    expected: Option<LoadedWorkspace>,
    capture: Result<WorkspaceSnapshot, String>,
    capture_labels: Vec<Vec<String>>,
    review: Option<WorkspaceReview>,
    selected: BTreeSet<usize>,
    previous: bool,
    notice: Option<String>,
}

const CHECKPOINT_DELAY: Duration = Duration::from_millis(500);

enum RecorderAuthority {
    Session,
    Policy {
        authority: RecordingAuthority,
        revision: String,
        retired: Rc<Cell<bool>>,
    },
}
type SnapshotTicket = Ticket<LoadedWorkspace, WorkspaceSnapshot>;
struct PendingCheckpoint {
    ticket: SnapshotTicket,
    receiver: Receiver<RecordingOutcome>,
}

pub(super) struct AutoRecorder {
    token: Rc<()>,
    authority: RecorderAuthority,
    expected: LoadedWorkspace,
    observed: WorkspaceSnapshot,
    changed_at: Instant,
    pending: Option<PendingCheckpoint>,
    stopping: bool,
    fault: Option<M>,
}

fn matches_recorded_layout(saved: &LoadedWorkspace, observed: &WorkspaceSnapshot) -> bool {
    observed.capture == Capture::Checkpoint
        && saved.current.as_ref().is_some_and(|current| {
            current.tabs == observed.tabs
                && current.active_tab == observed.active_tab
                && current.omitted_tabs == observed.omitted_tabs
                && current.files_visible == observed.files_visible
        })
}

impl AutoRecorder {
    fn new(
        expected: LoadedWorkspace,
        observed: WorkspaceSnapshot,
        now: Instant,
        authority: RecorderAuthority,
    ) -> Option<Self> {
        if observed.tabs.is_empty() || !matches_recorded_layout(&expected, &observed) {
            return None;
        }
        Some(Self {
            token: Rc::new(()),
            authority,
            expected,
            observed,
            changed_at: now,
            pending: None,
            stopping: false,
            fault: None,
        })
    }

    fn observe(&mut self, snapshot: WorkspaceSnapshot, now: Instant) {
        if self.observed != snapshot {
            self.observed = snapshot;
            self.changed_at = now;
        }
    }

    fn retired(&self) -> bool {
        matches!(&self.authority, RecorderAuthority::Policy { retired, .. } if retired.get())
    }

    fn due(&self, now: Instant) -> bool {
        !self.stopping
            && !self.retired()
            && self.fault.is_none()
            && self.pending.is_none()
            && !self.observed.tabs.is_empty()
            && !matches_recorded_layout(&self.expected, &self.observed)
            && now.saturating_duration_since(self.changed_at) >= CHECKPOINT_DELAY
    }

    fn receive(&mut self, result: RecordingOutcome, submitted: &WorkspaceSnapshot) {
        if let Some(saved) = result.confirmed_for(submitted) {
            self.expected = saved.clone();
            return;
        }
        self.stopping = true;
        self.fault = Some(match result {
            RecordingOutcome::NotAdmitted(
                RecordingRejection::PolicyLockUnavailable
                | RecordingRejection::PolicyChangedOrUnreadable,
            ) => M::RecorderPolicyRejected,
            RecordingOutcome::NotAdmitted(_) => M::RecorderSnapshotRejected,
            _ => M::RecorderUnknown,
        });
    }
}

fn invalid() -> io::Error {
    io::Error::other("窗格布局已变化，工作区快照未保存。")
}

fn layout_label(layout: &Layout) -> String {
    match layout {
        Layout::Single => "单窗格".into(),
        Layout::Dual { stacked, ratio, .. } => format!(
            "{} {:.0}% / {:.0}%",
            if *stacked { "上下" } else { "左右" },
            ratio.view() * 100.,
            (1. - ratio.view()) * 100.
        ),
        Layout::Quad {
            ratios,
            absent_slot,
        } => format!(
            "{}格 · 横 {:.0}% · 左 {:.0}% · 右 {:.0}%",
            if absent_slot.is_some() { 3 } else { 4 },
            ratios[0].view() * 100.,
            ratios[1].view() * 100.,
            ratios[2].view() * 100.
        ),
    }
}

impl Tab {
    fn snapshot_layout(&self, cx: &App) -> io::Result<Layout> {
        let actual = self.panes.iter().map(Entity::entity_id).collect::<Vec<_>>();
        let layout = match &self.view {
            TerminalTab::One(pane)
                if actual == [pane.entity_id()]
                    && self.promoted_slots.is_none()
                    && self.quad_closed_slot.is_none() =>
            {
                Layout::Single
            }
            TerminalTab::Split(view) if self.quad_closed_slot.is_none() => {
                let split = view.read(cx);
                if actual != split.panes().each_ref().map(Entity::entity_id) {
                    return Err(invalid());
                }
                let promoted_slots = match self.promoted_slots {
                    Some([a, b]) if a < 4 && b < 4 && a != b => Some([a as u8, b as u8]),
                    Some(_) => return Err(invalid()),
                    None => None,
                };
                Layout::Dual {
                    stacked: split.stacked(),
                    ratio: Ratio::from_view(split.snapshot_ratio())?,
                    promoted_slots,
                }
            }
            TerminalTab::Quad(view) if self.promoted_slots.is_none() => {
                let (slots, ratios) = view.read(cx).snapshot_layout();
                let absent = slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, p)| p.is_none().then_some(i))
                    .collect::<Vec<_>>();
                if slots.into_iter().flatten().collect::<Vec<_>>() != actual
                    || absent.as_slice() != self.quad_closed_slot.as_slice()
                {
                    return Err(invalid());
                }
                Layout::Quad {
                    ratios: [
                        Ratio::from_view(ratios[0])?,
                        Ratio::from_view(ratios[1])?,
                        Ratio::from_view(ratios[2])?,
                    ],
                    absent_slot: self.quad_closed_slot.map(|i| i as u8),
                }
            }
            _ => return Err(invalid()),
        };
        let slots = layout.slots()?;
        if slots.len() != actual.len()
            || actual
                .iter()
                .enumerate()
                .any(|(i, _)| self.pane_slot(i) != usize::from(slots[i]))
        {
            return Err(invalid());
        }
        Ok(layout)
    }

    fn snapshot_eligible(&self, cx: &App) -> bool {
        !self.panes.is_empty()
            && self.panes.iter().all(|pane| {
                let pane = pane.read(cx);
                pane.is_ssh()
                    && !pane.is_saved_jump()
                    && !pane.is_saved_x11()
                    && pane.saved_origin().is_some_and(supports_snapshot_target)
            })
    }

    fn capture_snapshot(&self, cx: &App) -> io::Result<Option<StoredTab>> {
        // Exclude complete unsupported route/tab, never restore its fragment
        // or downgrade an advanced route to a direct SSH pane.
        if !self.snapshot_eligible(cx) {
            return Ok(None);
        }
        let layout = self.snapshot_layout(cx)?;
        let slots = layout.slots()?;
        let active_slot = self
            .panes
            .iter()
            .position(|p| p.entity_id() == self.active)
            .map(|i| slots[i])
            .ok_or_else(invalid)?;
        let panes = self
            .panes
            .iter()
            .zip(slots)
            .map(|(pane, slot)| {
                let saved = pane.read(cx).saved_origin().ok_or_else(invalid)?;
                // Do not export potentially sensitive remote directory names by default.
                StoredPane::from_saved(saved, slot, None)
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Some(StoredTab {
            layout,
            panes,
            active_slot,
        }))
    }
}

/// Constructor-only guard. Even a newly created then closed tab increases
/// next_tab, and a retired settings review changes the context/close epoch.
#[derive(Clone, Copy, Eq, PartialEq)]
struct StartupOrigin {
    window: WindowId,
    next_tab: u64,
    tabs: usize,
    active: bool,
    files_context: u64,
    close_epoch: u64,
    obstructed: bool,
}

impl StartupOrigin {
    fn pristine(self) -> bool {
        self.next_tab == 0
            && self.tabs == 0
            && !self.active
            && self.files_context == 0
            && self.close_epoch == 0
            && !self.obstructed
    }
}

fn startup_block_message(reason: StartupBlock) -> M {
    match reason {
        StartupBlock::NoCurrent => M::StartupNoCurrent,
        StartupBlock::Empty => M::StartupEmpty,
        StartupBlock::OmittedTabs => M::StartupOmitted,
        StartupBlock::StoredDirectory => M::StartupOldDirectory,
        StartupBlock::TooManyPanes => M::StartupOversize,
        StartupBlock::MissingCatalog => M::StartupMissingCatalog,
        StartupBlock::UnreadyTabs => M::StartupChanged,
    }
}

impl Workspace {
    fn startup_origin(&self, window: &Window, cx: &App) -> StartupOrigin {
        StartupOrigin {
            window: window.window_handle().window_id(),
            next_tab: self.next_tab,
            tabs: self.tabs.len(),
            active: self.active_tab.is_some(),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
            obstructed: self.closing.is_some()
                || self.close_notice.is_some()
                || self.snapshot_panel.is_some()
                || self.snapshot_recorder.is_some()
                || self.ui_settings_dialog.is_some()
                || self.pane_modal.active()
                || self.shown_editor.is_some()
                || self.pending_editor.is_some()
                || self.multi_exec.is_some()
                || self.quick_search.is_some()
                || self.launcher_panel_open()
                || !self.profiles.selection_idle()
                // Constructor runs before gpui-kit installs its WindowState
                // root plugin. No user modal exists yet; the Workspace-owned
                // modal/panel fields above are sufficient at this seam.
                || cx.has_active_drag(),
        }
    }

    /// Normal Workspace construction only, before the user can interact.
    /// Synchronous bounded metadata review avoids an asynchronous startup
    /// result racing a user's opened tab. OS focus need not yet be active:
    /// no SSH admission happens here, only inert layout creation.
    pub(super) fn restore_normal_startup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let origin = self.startup_origin(window, cx);
        if !origin.pristine() {
            return;
        }
        let result = self
            .profiles
            .snapshot_profile_store()
            .and_then(|profiles| profiles.prepare_startup_restore());
        match result {
            Ok(StartupPlan::Disabled) => self.offer_saved_snapshot(cx),
            Ok(StartupPlan::Manual(reason)) => {
                self.snapshot_notice = Some(tr(cx, startup_block_message(reason)).into());
            }
            Ok(StartupPlan::Ready(plan)) => {
                let verified = self
                    .profiles
                    .snapshot_profile_store()
                    .and_then(|profiles| plan.verify(profiles));
                match verified {
                    Ok(verified) if self.startup_origin(window, cx) == origin => {
                        let (approved, targets, baseline, policy) = verified.into_parts();
                        self.hydrate_parked(approved, targets, window, cx);
                        self.snapshot_notice = Some(tr(cx, M::StartupRestoredParked).into());
                        if policy.settings().record_layouts {
                            match self.capture_workspace(cx) {
                                Ok(capture) => {
                                    self.arm_policy_recorder(policy, baseline, capture, cx)
                                }
                                Err(_) => {
                                    self.snapshot_notice =
                                        Some(tr(cx, M::RecorderArmRejected).into())
                                }
                            }
                        }
                    }
                    Ok(_) => self.snapshot_notice = Some(tr(cx, M::StartupOwnerChanged).into()),
                    Err(error) => {
                        self.snapshot_notice =
                            Some(format!("{}: {error}", tr(cx, M::StartupRestoreFailed)));
                    }
                }
            }
            Err(error) => {
                self.snapshot_notice =
                    Some(format!("{}: {error}", tr(cx, M::StartupRestoreFailed)));
            }
        }
        cx.notify();
    }

    fn offer_saved_snapshot(&mut self, cx: &App) {
        // No automatic restore, write or SSH admission merely from launch.
        match self
            .profiles
            .snapshot_profile_store()
            .and_then(|s| s.workspace_snapshot_store())
            .and_then(|s| s.load())
        {
            Ok(Some(doc)) if doc.current.is_some() || doc.previous.is_some() => {
                self.snapshot_notice = Some(tr(cx, M::StartupManualAvailable).into());
            }
            Err(e) => self.snapshot_notice = Some(format!("{}: {e}", tr(cx, M::StartupReadFailed))),
            _ => {}
        }
    }

    fn arm_policy_recorder(
        &mut self,
        policy: WorkspacePolicyStore,
        baseline: LoadedWorkspace,
        capture: WorkspaceSnapshot,
        cx: &App,
    ) {
        let exact_disk = self
            .profiles
            .snapshot_profile_store()
            .and_then(|s| s.workspace_snapshot_store())
            .and_then(|s| s.verify_loaded(Some(&baseline)));
        if exact_disk.is_err() {
            self.snapshot_notice = Some(tr(cx, M::RecorderArmRejected).into());
            return;
        }
        match policy.recording_authority() {
            Ok(Some(authority)) => {
                self.snapshot_recorder = AutoRecorder::new(
                    baseline,
                    capture,
                    Instant::now(),
                    RecorderAuthority::Policy {
                        authority,
                        revision: policy
                            .revision()
                            .expect("enabled persisted policy")
                            .to_owned(),
                        retired: Rc::new(Cell::new(false)),
                    },
                );
                self.snapshot_notice = Some(
                    tr(
                        cx,
                        if self.snapshot_recorder.is_some() {
                            M::RecorderPolicyArmed
                        } else {
                            M::RecorderArmRejected
                        },
                    )
                    .into(),
                );
            }
            Ok(None) => {}
            Err(_) => self.snapshot_notice = Some(tr(cx, M::RecorderArmRejected).into()),
        }
    }

    /// A settings Apply attempt retires the previous exact policy authority,
    /// even when its durability is uncertain. Accepted work is still drained.
    pub(super) fn snapshot_policy_retirement(
        &self,
        observed: Option<&WorkspacePolicyStore>,
    ) -> Option<Rc<Cell<bool>>> {
        match &self.snapshot_recorder.as_ref()?.authority {
            RecorderAuthority::Policy {
                revision, retired, ..
            } => {
                if observed.and_then(|s| s.revision()) != Some(revision.as_str()) {
                    retired.set(true);
                }
                Some(retired.clone())
            }
            RecorderAuthority::Session => None,
        }
    }

    pub(super) fn snapshot_recording_button(&self, cx: &Context<Self>) -> Option<Button> {
        let recorder = self.snapshot_recorder.as_ref()?;
        let token = recorder.token.clone();
        let reviewed_fault = recorder.fault;
        let label = if let Some(fault) = recorder.fault {
            if recorder.pending.is_some() {
                M::RecorderWaiting
            } else if fault == M::RecorderUnknown {
                M::RecorderAcknowledgeUnknown
            } else {
                M::RecorderAcknowledge
            }
        } else if recorder.stopping || recorder.retired() {
            M::RecorderWaiting
        } else if matches!(&recorder.authority, RecorderAuthority::Policy { .. }) {
            M::RecorderStopPolicy
        } else {
            M::RecorderStopSession
        };
        Some(
            Button::new("snapshot-stop-auto")
                .small()
                .ghost()
                .label(tr(cx, label))
                .disabled(if recorder.fault.is_some() {
                    recorder.pending.is_some()
                } else {
                    recorder.stopping || recorder.retired()
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !window.is_window_active()
                        || window.has_active_dialog(cx)
                        || cx.has_active_drag()
                        || this.closing.is_some()
                        || this.close_notice.is_some()
                    {
                        return;
                    }
                    let Some(recorder) = this.snapshot_recorder.as_mut() else {
                        return;
                    };
                    if !Rc::ptr_eq(&recorder.token, &token) || recorder.fault != reviewed_fault {
                        // An old Stop click must not acknowledge a newly unknown receipt.
                        return;
                    }
                    if recorder.fault.is_some() {
                        if recorder.pending.is_some() {
                            return;
                        }
                        // Explicit acknowledgement AND fresh read (not automatic
                        // replay, not an assertion that the old write succeeded).
                        let result = this
                            .profiles
                            .snapshot_profile_store()
                            .and_then(|s| s.workspace_snapshot_store())
                            .and_then(|s| s.load());
                        if result.is_ok() {
                            this.snapshot_recorder = None;
                            this.snapshot_notice = Some(tr(cx, M::RecorderReloaded).into());
                        } else {
                            this.snapshot_notice = Some(tr(cx, M::RecorderReadFailed).into());
                        }
                    } else {
                        recorder.stopping = true;
                        if recorder.pending.is_none() {
                            this.snapshot_recorder = None;
                            this.snapshot_notice = Some(tr(cx, M::RecorderStopped).into());
                        } else {
                            this.snapshot_notice = Some(tr(cx, M::RecorderWaiting).into());
                        }
                    }
                    cx.notify();
                })),
        )
    }

    pub(super) fn poll_snapshot_recorder(&mut self, cx: &mut Context<Self>) {
        let Some(mut recorder) = self.snapshot_recorder.take() else {
            return;
        };
        if recorder.retired() {
            recorder.stopping = true;
        }
        if let Some(pending) = recorder.pending.as_ref() {
            let result = match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(RecordingOutcome::Unknown),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                let pending = recorder.pending.take().expect("accepted checkpoint");
                recorder.receive(result, &pending.ticket.capture);
                if let Some(fault) = recorder.fault {
                    self.snapshot_notice = Some(tr(cx, fault).into());
                } else {
                    self.snapshot_notice = Some(tr(cx, M::RecorderSaved).into());
                }
                cx.notify();
            }
        }
        if recorder.fault.is_some() {
            self.snapshot_recorder = Some(recorder);
            return;
        }
        if recorder.stopping && recorder.pending.is_none() {
            self.snapshot_notice = Some(tr(cx, M::RecorderStopped).into());
            cx.notify();
            return;
        }
        if recorder.stopping || self.closing.is_some() || self.close_notice.is_some() {
            self.snapshot_recorder = Some(recorder);
            return;
        }
        let snapshot = match self.capture_workspace(cx) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                recorder.stopping = true;
                recorder.fault = Some(M::RecorderCaptureFailed);
                // Keep accepted writer and its receipt. A later confirmed
                // receipt must not erase this preexisting sticky fault.
                self.snapshot_notice = Some(tr(cx, M::RecorderCaptureFailed).into());
                self.snapshot_recorder = Some(recorder);
                cx.notify();
                return;
            }
        };
        let now = Instant::now();
        if snapshot.tabs.is_empty() && !recorder.observed.tabs.is_empty() {
            self.snapshot_notice = Some(tr(cx, M::RecorderPausedEmpty).into());
            cx.notify();
        } else if !snapshot.tabs.is_empty() && recorder.observed.tabs.is_empty() {
            self.snapshot_notice = Some(tr(cx, M::RecorderResumed).into());
            cx.notify();
        }
        recorder.observe(snapshot, now);
        if recorder.due(now) {
            let Some(id) = self.next_snapshot_write_id() else {
                recorder.fault = Some(M::RecorderSnapshotRejected);
                recorder.stopping = true;
                self.snapshot_notice = Some(tr(cx, M::RecorderSnapshotRejected).into());
                self.snapshot_recorder = Some(recorder);
                cx.notify();
                return;
            };
            let ticket = SnapshotTicket {
                id,
                kind: WriteKind::Checkpoint,
                expected: recorder.expected.clone(),
                capture: recorder.observed.clone(),
            };
            match self.spawn_snapshot_write(&recorder.authority, ticket.clone(), cx) {
                Ok(pending) => recorder.pending = Some(pending),
                Err(result) => {
                    recorder.receive(result, &ticket.capture);
                    self.snapshot_notice = recorder.fault.map(|fault| tr(cx, fault).into());
                    cx.notify();
                }
            }
        }
        self.snapshot_recorder = Some(recorder);
    }

    fn next_snapshot_write_id(&mut self) -> Option<u128> {
        self.snapshot_write_seq = self.snapshot_write_seq.checked_add(1)?;
        Some(self.snapshot_write_seq)
    }

    /// Same actual one-shot worker for ordinary checkpoints and final writes.
    /// All failures before dispatch are known not admitted; missing/error
    /// session receipts after dispatch are conservative Unknown.
    fn spawn_snapshot_write(
        &self,
        authority: &RecorderAuthority,
        ticket: SnapshotTicket,
        cx: &Context<Self>,
    ) -> Result<PendingCheckpoint, RecordingOutcome> {
        let (send, receiver) = mpsc::sync_channel(1);
        let reject =
            || RecordingOutcome::NotAdmitted(RecordingRejection::SnapshotChangedOrUnreadable);
        match authority {
            RecorderAuthority::Session => {
                let store = self
                    .profiles
                    .snapshot_profile_store()
                    .and_then(|s| s.workspace_snapshot_store())
                    .map_err(|_| reject())?;
                let expected = ticket.expected.clone();
                let submitted = ticket.capture.clone();
                cx.background_executor()
                    .spawn(async move {
                        let outcome = match store.save(Some(&expected), submitted) {
                            Ok(saved) => RecordingOutcome::Recorded(Box::new(saved)),
                            Err(_) => RecordingOutcome::Unknown,
                        };
                        let _ = send.send(outcome);
                    })
                    .detach();
            }
            RecorderAuthority::Policy {
                authority, retired, ..
            } => {
                if retired.get() {
                    return Err(RecordingOutcome::NotAdmitted(
                        RecordingRejection::PolicyChangedOrUnreadable,
                    ));
                }
                let job = authority
                    .prepare(&ticket.expected, ticket.capture.clone())
                    .map_err(|_| reject())?;
                cx.background_executor()
                    .spawn(async move {
                        let _ = send.send(job.execute());
                    })
                    .detach();
            }
        }
        Ok(PendingCheckpoint { ticket, receiver })
    }

    fn capture_workspace(&self, cx: &App) -> io::Result<WorkspaceSnapshot> {
        let mut tabs = Vec::new();
        let mut active_tab = None;
        let mut omitted_tabs = 0;
        for tab in &self.tabs {
            if let Some(saved) = tab.capture_snapshot(cx)? {
                if self.active_tab == Some(tab.id) {
                    active_tab = Some(tabs.len());
                }
                tabs.push(saved);
            } else {
                omitted_tabs += 1;
            }
        }
        let snapshot = WorkspaceSnapshot {
            capture: Capture::Checkpoint,
            tabs,
            active_tab,
            omitted_tabs,
            files_visible: active_tab.is_some() && self.show_files,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub(super) fn can_open_snapshots(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !self.launcher_panel_open()
            && !self.ai_ui.panel_open()
            && !self.display_settings.panel_open()
            && !self.vault_ui.panel_open()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.forwarding.panel_open()
            && self.snapshot_recorder.is_none()
            && self.closing.is_none()
            && self.close_notice.is_none()
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && !self.group_connect.preview_open()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.profiles.selection_idle()
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }

    pub(super) fn open_snapshots(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_snapshots(window, cx) {
            return;
        }
        self.snapshot_notice = None;
        self.profiles.invalidate_organizer_drag();
        let result = self
            .profiles
            .snapshot_profile_store()
            .and_then(|s| s.workspace_snapshot_store())
            .and_then(|s| s.load());
        match result {
            Ok(expected) => {
                self.invalidate_owner_transition(window);
                self.advance_files_context();
                self.snapshot_panel = Some(SnapshotPanel {
                    token: Rc::new(()),
                    context: self.files_context,
                    close_epoch: self.close_epoch,
                    capture: self.capture_workspace(cx).map_err(|e| e.to_string()),
                    capture_labels: self
                        .tabs
                        .iter()
                        .filter(|t| t.snapshot_eligible(cx))
                        .filter_map(|t| {
                            t.panes
                                .iter()
                                .map(|p| {
                                    p.read(cx).saved_origin().map(|r| {
                                        format!(
                                            "{} · {}@{}",
                                            r.profile.label, r.profile.user, r.profile.address
                                        )
                                    })
                                })
                                .collect::<Option<Vec<_>>>()
                        })
                        .collect(),
                    expected,
                    review: None,
                    selected: BTreeSet::new(),
                    previous: false,
                    notice: None,
                });
            }
            Err(e) => self.snapshot_notice = Some(format!("工作区快照无法读取，保留原文件：{e}")),
        }
        cx.notify();
    }

    fn snapshot_live(&self, token: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.profiles.selection_idle()
            && self.closing.is_none()
            && self.close_notice.is_none()
            && self.snapshot_panel.as_ref().is_some_and(|p| {
                Rc::ptr_eq(&p.token, token)
                    && p.context == self.files_context
                    && p.close_epoch == self.close_epoch
            })
    }

    fn save_snapshot(
        &mut self,
        token: &Rc<()>,
        auto_record: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.snapshot_live(token, window, cx) {
            return;
        }
        let panel = self.snapshot_panel.as_ref().unwrap();
        let result = (|| {
            let capture = self.capture_workspace(cx)?;
            if panel.capture.as_ref().ok() != Some(&capture) || capture.tabs.is_empty() {
                return Err(invalid());
            }
            let store = self
                .profiles
                .snapshot_profile_store()?
                .workspace_snapshot_store()?;
            let saved = store.save(panel.expected.as_ref(), capture.clone())?;
            Ok::<_, io::Error>((saved, capture))
        })();
        match result {
            Ok((saved, capture)) => {
                self.invalidate_owner_transition(window);
                self.snapshot_panel = None;
                if auto_record {
                    self.snapshot_recorder = AutoRecorder::new(
                        saved,
                        capture,
                        Instant::now(),
                        RecorderAuthority::Session,
                    );
                    self.snapshot_notice = Some(tr(cx, M::RecorderSessionArmed).into());
                } else {
                    self.snapshot_notice = Some(tr(cx, M::RecorderManualSaved).into());
                    match self
                        .profiles
                        .snapshot_profile_store()
                        .and_then(|s| s.workspace_policy_store())
                    {
                        Ok(policy) if policy.settings().record_layouts => {
                            self.arm_policy_recorder(policy, saved, capture, cx)
                        }
                        Ok(_) => {}
                        Err(_) => {
                            self.snapshot_notice =
                                Some(tr(cx, M::RecorderPolicyUnavailableAfterSave).into())
                        }
                    }
                }
            }
            Err(e) => {
                self.invalidate_owner_transition(window);
                self.snapshot_panel = None;
                self.snapshot_notice =
                    Some(format!("无法确认保存成功，请重新读取并审核工作区：{e}"));
            }
        }
        cx.notify();
    }

    fn review_snapshot(
        &mut self,
        token: &Rc<()>,
        previous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.snapshot_live(token, window, cx) {
            return;
        }
        let panel = self.snapshot_panel.as_ref().unwrap();
        let result = (|| {
            let store = self.profiles.snapshot_profile_store()?;
            store
                .workspace_snapshot_store()?
                .verify_loaded(panel.expected.as_ref())?;
            let snapshot = panel
                .expected
                .as_ref()
                .and_then(|doc| {
                    if previous {
                        doc.previous.as_ref()
                    } else {
                        doc.current.as_ref()
                    }
                })
                .ok_or_else(|| io::Error::other("没有这个工作区快照。"))?;
            store.review_workspace(snapshot)
        })();
        let panel = self.snapshot_panel.as_mut().unwrap();
        panel.selected.clear();
        panel.token = Rc::new(());
        panel.previous = previous;
        match result {
            Ok(review) => {
                panel.review = Some(review);
                panel.notice = None;
            }
            Err(e) => {
                panel.review = None;
                panel.notice = Some(e.to_string());
            }
        }
        cx.notify();
    }

    fn select_snapshot_tab(
        &mut self,
        token: &Rc<()>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.snapshot_live(token, window, cx) {
            return;
        }
        let panel = self.snapshot_panel.as_mut().unwrap();
        let Some(review) = panel.review.as_ref() else {
            return;
        };
        if !review.tabs.get(index).is_some_and(|t| t.ready()) {
            return;
        }
        if !panel.selected.remove(&index) {
            panel.selected.insert(index);
            if review
                .select(&panel.selected.iter().copied().collect::<Vec<_>>())
                .is_err()
            {
                panel.selected.remove(&index);
                panel.notice = Some("每次最多恢复 20 个已审核窗格。".into());
                cx.notify();
                return;
            }
        }
        // Invalidate stale click/restore handlers drawn against prior selection.
        panel.token = Rc::new(());
        panel.notice = None;
        cx.notify();
    }

    fn restore_snapshot(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.snapshot_live(token, window, cx) || !self.tabs.is_empty() {
            return;
        }
        let panel = self.snapshot_panel.as_ref().unwrap();
        let result = (|| {
            let store = self.profiles.snapshot_profile_store()?;
            store
                .workspace_snapshot_store()?
                .verify_loaded(panel.expected.as_ref())?;
            let approved = panel
                .review
                .as_ref()
                .ok_or_else(invalid)?
                .select(&panel.selected.iter().copied().collect::<Vec<_>>())?;
            store.verify_workspace_tabs(&approved)?;
            let targets = approved
                .tabs
                .iter()
                .map(|t| {
                    t.rows
                        .iter()
                        .map(|r| r.profile.target())
                        .collect::<io::Result<Vec<_>>>()
                })
                .collect::<io::Result<Vec<_>>>()?;
            Ok::<_, io::Error>((approved, targets))
        })();
        match result {
            Ok((approved, targets)) => {
                self.invalidate_owner_transition(window);
                self.snapshot_panel = None;
                self.hydrate_parked(approved, targets, window, cx);
                self.snapshot_notice =
                    Some("已恢复所选工作区布局，SSH 窗格仍断开；选中窗格后手动连接。".into());
            }
            Err(e) => {
                self.invalidate_owner_transition(window);
                self.snapshot_panel = None;
                self.snapshot_notice = Some(format!("未恢复，请重新审核：{e}"));
            }
        }
        cx.notify();
    }

    fn hydrate_parked(
        &mut self,
        approved: ApprovedWorkspace,
        targets: Vec<Vec<Target>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const LABELS: [&str; 4] = ["窗格 A · ", "窗格 B · ", "窗格 C · ", "窗格 D · "];
        let active_index = approved.active_tab;
        let files_visible = approved.files_visible;
        for (tab, targets) in approved.tabs.into_iter().zip(targets) {
            let layout = tab.snapshot.layout;
            let active_slot = tab.snapshot.active_slot;
            let slots = layout.slots().expect("审核通过的布局");
            let ime = crate::ssh_view::SharedIme::default();
            let mut panes = std::array::from_fn::<_, 4, _>(|_| None);
            let mut addresses = std::array::from_fn::<_, 4, _>(|_| String::new());
            let mut dirs = Vec::new();
            let mut titles = Vec::new();
            for (((stored, row), target), slot) in tab
                .snapshot
                .panes
                .into_iter()
                .zip(tab.rows)
                .zip(targets)
                .zip(slots)
            {
                let i = usize::from(slot);
                addresses[i] = target.address.clone();
                titles.push(row.profile.label.clone());
                // Stored directory metadata is not restored in this UI version.
                debug_assert_eq!(stored.slot, slot);
                dirs.push(row.profile.initial_dir.clone());
                let label = if matches!(layout, Layout::Single) {
                    ""
                } else {
                    LABELS[i]
                };
                let link = crate::ssh_view::RestoreLink::new(
                    cx.weak_entity(),
                    self.restore_lane.clone(),
                    window,
                );
                panes[i] = Some(cx.new(|cx| {
                    SshView::new_parked_ssh(target, row, label, ime.clone(), link, window, cx)
                }));
            }
            let active = panes[usize::from(active_slot)]
                .as_ref()
                .unwrap()
                .entity_id();
            let (split_titles, promoted_slots, quad_closed_slot, quad_addresses) = match layout {
                Layout::Single => {
                    let pane = panes[0].take().unwrap();
                    let ordinal = self.ordinals.entry(titles[0].clone()).or_default();
                    *ordinal += 1;
                    let title = format!("{} · 终端 {}", titles[0], ordinal);
                    self.add(
                        title,
                        TerminalTab::One(pane),
                        dirs.pop().unwrap(),
                        window,
                        cx,
                    );
                    (None, None, None, None)
                }
                Layout::Dual {
                    stacked,
                    ratio,
                    promoted_slots,
                } => {
                    let [a, b] = promoted_slots.unwrap_or([0, 1]).map(usize::from);
                    let pair = [panes[a].take().unwrap(), panes[b].take().unwrap()];
                    let view = cx.new(|cx| SplitView::with_layout(pair, stacked, ratio.view(), cx));
                    self.add_with_dirs(
                        "双窗格 SSH".into(),
                        TerminalTab::Split(view),
                        <[_; 2]>::try_from(dirs).unwrap(),
                        window,
                        cx,
                    );
                    (
                        Some([titles[0].clone(), titles[1].clone()]),
                        promoted_slots.map(|s| s.map(usize::from)),
                        None,
                        None,
                    )
                }
                Layout::Quad {
                    ratios,
                    absent_slot,
                } => {
                    let view = cx
                        .new(|cx| QuadView::from_parked_slots(panes, ratios.map(Ratio::view), cx));
                    if absent_slot.is_some() {
                        self.add_with_dirs(
                            "三窗格 SSH".into(),
                            TerminalTab::Quad(view),
                            <[_; 3]>::try_from(dirs).unwrap(),
                            window,
                            cx,
                        );
                    } else {
                        self.add_with_dirs(
                            "四窗格 SSH".into(),
                            TerminalTab::Quad(view),
                            <[_; 4]>::try_from(dirs).unwrap(),
                            window,
                            cx,
                        );
                    }
                    (None, None, absent_slot.map(usize::from), Some(addresses))
                }
            };
            window.invalidate_interaction_scope();
            let tab = self.tabs.last_mut().unwrap();
            tab.active = active;
            tab.split_titles = split_titles;
            tab.promoted_slots = promoted_slots;
            tab.quad_closed_slot = quad_closed_slot;
            tab.quad_addresses = quad_addresses;
        }
        if let Some(id) = active_index
            .and_then(|index| self.tabs.get(index))
            .map(|t| t.id)
        {
            self.switch(id, window, cx);
            if self.show_files != files_visible {
                self.invalidate_owner_transition(window);
                self.show_files = files_visible;
            }
        } else if self.active_tab.is_some() || self.show_files {
            self.invalidate_owner_transition(window);
            self.active_tab = None;
            self.show_files = false;
        }
    }

    pub(super) fn render_snapshots(&self, panel: &SnapshotPanel, cx: &Context<Self>) -> AnyElement {
        let token = panel.token.clone();
        let close = token.clone();
        let save = token.clone();
        let arm = token.clone();
        let current = token.clone();
        let previous = token.clone();
        let restore = token.clone();
        let stale = panel.context != self.files_context || panel.close_epoch != self.close_epoch;
        let capture = match &panel.capture {
            Ok(s) => format!(
                "当前：{} 个可保存标签，{} 个省略。仅保存完整已存 SSH 配置标签。",
                s.tabs.len(),
                s.omitted_tabs
            ),
            Err(e) => e.clone(),
        };
        div()
            .id("snapshot-panel")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .child(div().text_sm().child("工作区快照 · 本机"))
            .child(div().text_xs().child(capture))
            .children(stale.then(|| {
                div()
                    .text_xs()
                    .child("工作区已改变。关闭并重新打开快照面板。")
            }))
            .children(panel.capture.as_ref().ok().map(|snapshot| {
                div().flex().flex_col().gap_1().children(
                    snapshot
                        .tabs
                        .iter()
                        .zip(&panel.capture_labels)
                        .enumerate()
                        .map(|(index, (tab, labels))| {
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .text_xs()
                                .child(format!(
                                    "{} 标签 {} · {}",
                                    if snapshot.active_tab == Some(index) {
                                        "●"
                                    } else {
                                        "○"
                                    },
                                    index + 1,
                                    layout_label(&tab.layout)
                                ))
                                .children(tab.panes.iter().zip(labels).map(|(p, label)| {
                                    div().child(format!(
                                        "{} 格 {}：{}",
                                        if p.slot == tab.active_slot {
                                            "●"
                                        } else {
                                            "○"
                                        },
                                        char::from(b'A' + p.slot),
                                        label.escape_debug()
                                    ))
                                }))
                        }),
                )
            }))
            .child(
                Button::new("snapshot-save")
                    .small()
                    .label(tr(cx, M::RecorderSaveCurrent))
                    .disabled(stale || !panel.capture.as_ref().is_ok_and(|s| !s.tabs.is_empty()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.save_snapshot(&save, false, window, cx)
                    })),
            )
            .child(
                Button::new("snapshot-save-auto")
                    .small()
                    .label(tr(cx, M::RecorderSaveSession))
                    .disabled(stale || !panel.capture.as_ref().is_ok_and(|s| !s.tabs.is_empty()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.save_snapshot(&arm, true, window, cx)
                    })),
            )
            .child(
                Button::new("snapshot-review-current")
                    .small()
                    .label("审核最近快照")
                    .disabled(stale || panel.expected.as_ref().is_none_or(|d| d.current.is_none()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.review_snapshot(&current, false, window, cx)
                    })),
            )
            .child(
                Button::new("snapshot-review-previous")
                    .small()
                    .label("审核上一份快照")
                    .disabled(stale || panel.expected.as_ref().is_none_or(|d| d.previous.is_none()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.review_snapshot(&previous, true, window, cx)
                    })),
            )
            .children(
                panel
                    .notice
                    .as_ref()
                    .map(|e| div().text_xs().child(e.clone())),
            )
            .children(panel.review.as_ref().map(|review| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child(if panel.previous {
                        "上一份快照"
                    } else {
                        "最近快照"
                    }))
                    .child(div().text_xs().child(format!(
                        "省略 {} 个标签。选择完整标签，无自动连接；不恢复旧远端目录。",
                        review.snapshot.omitted_tabs
                    )))
                    .children(review.tabs.iter().enumerate().map(|(index, tab)| {
                        let t = token.clone();
                        let selected = panel.selected.contains(&index);
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_1()
                            .child(
                                Button::new(("snapshot-tab", index))
                                    .small()
                                    .label(format!(
                                        "{} 标签 {} · {} 格",
                                        if selected { "✓" } else { "选择" },
                                        index + 1,
                                        tab.snapshot.panes.len()
                                    ))
                                    .disabled(stale || !tab.ready())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_snapshot_tab(&t, index, window, cx)
                                    })),
                            )
                            .child(div().text_xs().child(format!(
                                "{} · {}",
                                layout_label(&tab.snapshot.layout),
                                if review.snapshot.active_tab == Some(index) {
                                    "原活动标签"
                                } else {
                                    "原后台标签"
                                }
                            )))
                            .children(tab.candidates.iter().zip(&tab.snapshot.panes).map(
                                |(c, p)| {
                                    let label = match c {
                                        Candidate::Ready(row) => format!(
                                            "{} · {}@{}",
                                            row.profile.label,
                                            row.profile.user,
                                            row.profile.address
                                        ),
                                        Candidate::Missing => "配置已删除或不存在".into(),
                                        Candidate::Changed => {
                                            "连接目标已改变，禁止原快照恢复".into()
                                        }
                                    };
                                    div().text_xs().child(format!(
                                        "格 {}：{}",
                                        char::from(b'A' + p.slot),
                                        label.escape_debug()
                                    ))
                                },
                            ))
                    }))
                    .child(
                        Button::new("snapshot-restore")
                            .small()
                            .label("确认恢复所选布局")
                            .disabled(stale || !self.tabs.is_empty() || panel.selected.is_empty())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.restore_snapshot(&restore, window, cx)
                            })),
                    )
                    .children((!self.tabs.is_empty()).then(|| {
                        div()
                            .text_xs()
                            .child("请先关闭现有标签，再恢复，避免覆盖。")
                    }))
            }))
            .child(
                Button::new("snapshot-close")
                    .small()
                    .ghost()
                    .label("关闭快照面板")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this
                            .snapshot_panel
                            .as_ref()
                            .is_some_and(|p| Rc::ptr_eq(&p.token, &close))
                        {
                            this.invalidate_owner_transition(window);
                            this.snapshot_panel = None;
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::workspace_snapshot::WorkspaceSnapshotStore;

    fn fixture_snapshot(tmp: &tempfile::TempDir) -> WorkspaceSnapshot {
        use session_core::profiles::{Profile, ProfileAuth, ProfileStore};
        let mut profiles =
            ProfileStore::at(tmp.path().canonicalize().unwrap().join("profiles.json")).unwrap();
        let id = profiles
            .insert_with_id(Profile {
                label: "fixture".into(),
                address: "fixture.invalid:22".into(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: session_core::Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        WorkspaceSnapshot {
            capture: Capture::Checkpoint,
            tabs: vec![StoredTab {
                layout: Layout::Single,
                panes: vec![
                    StoredPane::from_saved(profiles.get_by_id(&id).unwrap(), 0, None).unwrap(),
                ],
                active_slot: 0,
            }],
            active_tab: Some(0),
            omitted_tabs: 0,
            files_visible: false,
        }
    }

    #[::core::prelude::v1::test]
    fn constructor_origin_is_blank_once_and_cannot_overwrite_user_work() {
        let origin = StartupOrigin {
            window: WindowId::from(1),
            next_tab: 0,
            tabs: 0,
            active: false,
            files_context: 0,
            close_epoch: 0,
            obstructed: false,
        };
        assert!(origin.pristine());
        let changed = [
            StartupOrigin {
                next_tab: 1,
                ..origin
            }, // tab opened and closed
            StartupOrigin { tabs: 1, ..origin },
            StartupOrigin {
                active: true,
                ..origin
            },
            StartupOrigin {
                files_context: 1,
                ..origin
            },
            StartupOrigin {
                close_epoch: 1,
                ..origin
            },
            StartupOrigin {
                obstructed: true,
                ..origin
            },
        ];
        for current in changed {
            assert!(!current.pristine());
            assert!(current != origin);
        }
        let replacement = StartupOrigin {
            window: WindowId::from(2),
            ..origin
        };
        assert!(replacement.pristine());
        assert!(replacement != origin);
    }

    #[::core::prelude::v1::test]
    fn auto_record_debounce_and_stop_respect_one_pending_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let store = WorkspaceSnapshotStore::at(tmp.path().join("workspace.json")).unwrap();
        let now = Instant::now();
        let snap = fixture_snapshot(&tmp);
        let with_omitted = |omitted| WorkspaceSnapshot {
            omitted_tabs: omitted,
            ..snap.clone()
        };
        let base = store.save(None, snap.clone()).unwrap();
        let mut r = AutoRecorder::new(base, snap.clone(), now, RecorderAuthority::Session).unwrap();
        assert!(!r.due(now + CHECKPOINT_DELAY));
        r.observe(with_omitted(1), now);
        r.observe(with_omitted(2), now + Duration::from_millis(400));
        assert!(!r.due(now + CHECKPOINT_DELAY));
        let later = now + Duration::from_millis(900);
        assert!(r.due(later));
        let (send, recv) = mpsc::sync_channel(1);
        r.pending = Some(PendingCheckpoint {
            ticket: SnapshotTicket {
                id: 1,
                kind: WriteKind::Checkpoint,
                expected: r.expected.clone(),
                capture: with_omitted(2),
            },
            receiver: recv,
        });
        r.observe(with_omitted(3), later);
        assert!(!r.due(later + CHECKPOINT_DELAY));
        let saved = store.save(Some(&r.expected), with_omitted(2)).unwrap();
        send.send(RecordingOutcome::Recorded(Box::new(saved.clone())))
            .unwrap();
        let pending = r.pending.take().unwrap();
        r.receive(
            pending.receiver.try_recv().unwrap(),
            &pending.ticket.capture,
        );
        assert_eq!(r.expected, saved);
        assert!(r.due(later + CHECKPOINT_DELAY));
        r.stopping = true;
        assert!(!r.due(later + CHECKPOINT_DELAY));
        assert_eq!(
            store.load().unwrap().unwrap().current,
            Some(with_omitted(2))
        );
    }

    #[::core::prelude::v1::test]
    fn exact_parked_baseline_blank_pause_retirement_and_unknown_are_inert() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            WorkspaceSnapshotStore::at(tmp.path().canonicalize().unwrap().join("workspace.json"))
                .unwrap();
        let snap = fixture_snapshot(&tmp);
        let baseline = store
            .save(
                None,
                WorkspaceSnapshot {
                    capture: Capture::CleanExit,
                    ..snap.clone()
                },
            )
            .unwrap();
        let mut policy = WorkspacePolicyStore::at(
            tmp.path()
                .canonicalize()
                .unwrap()
                .join("workspace-policy.json"),
        )
        .unwrap();
        policy
            .save(
                session_core::profiles::workspace_snapshot::startup_policy::WorkspacePolicy {
                    restore_parked_on_launch: true,
                    record_layouts: true,
                },
            )
            .unwrap();
        let retired = Rc::new(Cell::new(false));
        let now = Instant::now();
        let mut r = AutoRecorder::new(
            baseline.clone(),
            snap.clone(),
            now,
            RecorderAuthority::Policy {
                authority: policy.recording_authority().unwrap().unwrap(),
                revision: policy.revision().unwrap().to_owned(),
                retired: retired.clone(),
            },
        )
        .unwrap();
        assert!(
            !r.due(now + CHECKPOINT_DELAY),
            "clean marker alone must not rewrite startup"
        );
        let blank = WorkspaceSnapshot {
            tabs: vec![],
            active_tab: None,
            omitted_tabs: 2,
            ..snap.clone()
        };
        r.observe(blank.clone(), now);
        assert!(!r.due(now + CHECKPOINT_DELAY));
        assert!(
            AutoRecorder::new(baseline.clone(), blank, now, RecorderAuthority::Session).is_none()
        );
        let changed = WorkspaceSnapshot {
            omitted_tabs: 1,
            ..snap.clone()
        };
        r.observe(changed.clone(), now);
        assert!(r.due(now + CHECKPOINT_DELAY));
        retired.set(true);
        assert!(!r.due(now + CHECKPOINT_DELAY));
        r.receive(RecordingOutcome::Unknown, &changed);
        assert_eq!(r.fault, Some(M::RecorderUnknown));
        assert_eq!(r.expected, baseline);
        assert!(!r.due(now + CHECKPOINT_DELAY));
        assert_eq!(store.load().unwrap(), Some(baseline));
    }
}
