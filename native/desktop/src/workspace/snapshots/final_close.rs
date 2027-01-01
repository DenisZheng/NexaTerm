//! Actual final snapshot close barrier; no terminal input or process action.
use super::*;
use crate::workspace::snapshot_close_ledger::{
    Action, CloseSnapshotLedger, Failure, Freeze, Outcome, Prior,
};

#[derive(Clone, Eq, PartialEq)]
pub(in crate::workspace) struct EditorStamp {
    owner: EntityId,
    document: EntityId,
    buffer: SharedString,
    dirty: bool,
}

pub(in crate::workspace) enum WindowConsent {
    Clean,
    Discard(Box<CloseScope>),
}

impl WindowConsent {
    fn permits(&self, current: &CloseScope) -> bool {
        match self {
            Self::Clean => current.documents.iter().all(|doc| !doc.dirty),
            Self::Discard(acknowledged) => acknowledged.as_ref() == current,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct PaneStamp {
    owner: EntityId,
    generation: u64,
    slot: usize,
    saved: Option<session_core::profiles::SavedProfile>,
}

#[derive(Clone, Eq, PartialEq)]
struct TabStamp {
    id: TabId,
    view: EntityId,
    active: EntityId,
    layout: Layout,
    panes: Vec<PaneStamp>,
}

#[derive(Clone, Eq, PartialEq)]
pub(in crate::workspace) struct CloseScope {
    window: WindowId,
    epoch: u64,
    files_context: u64,
    active_tab: Option<TabId>,
    show_files: bool,
    tabs: Vec<TabStamp>,
    documents: Vec<EditorStamp>,
}
type CloseFreeze = Freeze<CloseScope, WorkspaceSnapshot>;
type Ledger = CloseSnapshotLedger<CloseScope, LoadedWorkspace, WorkspaceSnapshot>;

#[derive(Clone, Copy, Eq, PartialEq)]
enum PanelState {
    Waiting,
    Decision(Failure),
    ReturnRequired,
}

pub(in crate::workspace) struct FinalClose {
    token: Rc<()>,
    focus: FocusHandle,
    previous_focus: Option<FocusHandle>,
    frozen: CloseFreeze,
    consent: WindowConsent,
    ledger: Ledger,
    recorder: AutoRecorder,
    pending: Option<PendingCheckpoint>,
    state: PanelState,
}

fn prior_fault(notice: M) -> Failure {
    match notice {
        M::RecorderPolicyRejected | M::RecorderSnapshotRejected => Failure::CheckpointRejected,
        M::RecorderCaptureFailed => Failure::PriorCaptureUnconfirmed,
        _ => Failure::CheckpointUnknown,
    }
}

fn recorder_fault(failure: Failure) -> M {
    match failure {
        Failure::CheckpointRejected | Failure::FinalRejected => M::RecorderSnapshotRejected,
        Failure::PriorCaptureUnconfirmed => M::RecorderCaptureFailed,
        _ => M::RecorderUnknown,
    }
}

fn result_for_ledger(result: RecordingOutcome) -> Outcome<LoadedWorkspace, WorkspaceSnapshot> {
    match result {
        RecordingOutcome::Recorded(saved) => match saved.current.clone() {
            Some(current) => Outcome::Confirmed {
                document: *saved,
                current,
            },
            None => Outcome::Unknown,
        },
        RecordingOutcome::NotAdmitted(_) => Outcome::RejectedBeforeWrite,
        RecordingOutcome::Unknown => Outcome::Unknown,
    }
}

fn decision_message(failure: Failure) -> M {
    match failure {
        Failure::CheckpointRejected => M::FinalCloseCheckpointRejected,
        Failure::CheckpointUnknown => M::FinalCloseCheckpointUnknown,
        Failure::PriorCaptureUnconfirmed => M::FinalCloseCaptureUnconfirmed,
        Failure::FinalRejected => M::FinalCloseRejected,
        Failure::FinalUnknown => M::FinalCloseUnknown,
        Failure::ReadbackUnconfirmed => M::FinalCloseReadback,
    }
}

impl Workspace {
    fn close_editor_stamps(&self, cx: &App) -> Vec<EditorStamp> {
        self.close_owners(Close::Window)
            .into_iter()
            .filter_map(|owner| {
                self.documents.get(&owner).map(|doc| EditorStamp {
                    owner,
                    document: doc.entity_id(),
                    buffer: doc.read(cx).buffer(cx),
                    dirty: doc.read(cx).dirty(cx),
                })
            })
            .collect()
    }

    /// Existing dirty/transfer confirmation freezes exact document identities
    /// and buffers before cancellation/drain begins, not after a late edit.
    pub(in crate::workspace) fn discard_window_consent(
        &self,
        window: &Window,
        cx: &App,
    ) -> io::Result<WindowConsent> {
        Ok(WindowConsent::Discard(Box::new(
            self.actual_close_scope(window, cx)?,
        )))
    }

    pub(in crate::workspace) fn window_consent_live(
        &self,
        consent: &WindowConsent,
        window: &Window,
        cx: &App,
    ) -> bool {
        match consent {
            WindowConsent::Clean => self.close_editor_stamps(cx).iter().all(|doc| !doc.dirty),
            WindowConsent::Discard(_) => self
                .actual_close_scope(window, cx)
                .is_ok_and(|scope| consent.permits(&scope)),
        }
    }

    fn actual_close_scope(&self, window: &Window, cx: &App) -> io::Result<CloseScope> {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| {
                let view = match &tab.view {
                    TerminalTab::One(view) => view.entity_id(),
                    TerminalTab::Split(view) => view.entity_id(),
                    TerminalTab::Quad(view) => view.entity_id(),
                };
                let layout = tab.snapshot_layout(cx)?;
                let panes = tab
                    .panes
                    .iter()
                    .enumerate()
                    .map(|(index, pane)| PaneStamp {
                        owner: pane.entity_id(),
                        generation: pane.read(cx).quick_search_generation(),
                        slot: tab.pane_slot(index),
                        saved: pane.read(cx).saved_origin().cloned(),
                    })
                    .collect();
                Ok(TabStamp {
                    id: tab.id,
                    view,
                    active: tab.active,
                    layout,
                    panes,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        Ok(CloseScope {
            window: window.window_handle().window_id(),
            epoch: self.close_epoch,
            files_context: self.files_context,
            active_tab: self.active_tab,
            show_files: self.show_files,
            tabs,
            documents: self.close_editor_stamps(cx),
        })
    }

    fn freeze_final_close(&self, window: &Window, cx: &App) -> io::Result<CloseFreeze> {
        let mut snapshot = self.capture_workspace(cx)?;
        snapshot.capture = Capture::CleanExit;
        Ok(Freeze {
            scope: self.actual_close_scope(window, cx)?,
            // No capture failure converts to Skip.
            capture: (!snapshot.tabs.is_empty()).then_some(snapshot),
        })
    }

    fn actual_window_close_clear(
        &self,
        consent: &WindowConsent,
        window: &Window,
        cx: &App,
    ) -> bool {
        let (block, _, uploads) = self.close_state(Close::Window, cx);
        block.is_none() && !uploads && self.window_consent_live(consent, window, cx)
    }

    /// Recheck actual selected saved metadata at final submission/exit. A
    /// stale stored route must not silently become a fresh CleanExit capture.
    fn final_profiles_live(&self, frozen: &CloseFreeze, cx: &App) -> bool {
        if frozen.capture.is_none() {
            return true;
        }
        let selected = self
            .tabs
            .iter()
            .filter(|tab| tab.snapshot_eligible(cx))
            .flat_map(|tab| &tab.panes)
            .filter_map(|pane| pane.read(cx).saved_origin().cloned())
            .collect::<Vec<_>>();
        self.profiles
            .snapshot_profile_store()
            .and_then(|store| store.verify_records(&selected))
            .is_ok()
    }

    /// Common final entry for both existing window-close paths. true means
    /// original guards confirmed and no recording owner/accepted work remains;
    /// false keeps the window open for the actual final barrier or old guards.
    pub(in crate::workspace) fn begin_window_snapshot_close(
        &mut self,
        consent: WindowConsent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.snapshot_final_close.is_some() {
            return false;
        }
        if !self.window_close_preflight(window, cx)
            || !self.actual_window_close_clear(&consent, window, cx)
        {
            self.close_notice = self.close_state(Close::Window, cx).0.map(|_| Close::Window);
            cx.notify();
            return false;
        }
        let Some(mut recorder) = self.snapshot_recorder.take() else {
            return true;
        };
        let final_enabled = !recorder.stopping && !recorder.retired() && recorder.fault.is_none();
        if !final_enabled && recorder.pending.is_none() && recorder.fault.is_none() {
            return true;
        }
        let frozen = self.freeze_final_close(window, cx);
        let id = self.next_snapshot_write_id();
        let (Ok(frozen), Some(id)) = (frozen, id) else {
            // Preserve the accepted recorder receipt, if any, and stop new
            // dispatch. Explicit acknowledgement/reload before another attempt.
            recorder.stopping = true;
            recorder.fault.get_or_insert(M::RecorderCaptureFailed);
            self.snapshot_recorder = Some(recorder);
            self.snapshot_notice = Some(tr(cx, M::RecorderCaptureFailed).into());
            cx.notify();
            return false;
        };
        let fault = recorder.fault.map(prior_fault);
        let prior = match (recorder.pending.as_ref(), fault) {
            (Some(pending), Some(fault)) => Prior::AcceptedWithFault(pending.ticket.clone(), fault),
            (Some(pending), None) => Prior::Accepted(pending.ticket.clone()),
            (None, Some(fault)) => Prior::Unconfirmed(fault),
            (None, None) => Prior::Idle,
        };
        let Some(ledger) = Ledger::new(
            frozen.clone(),
            recorder.expected.clone(),
            id,
            final_enabled,
            prior,
        ) else {
            recorder.stopping = true;
            recorder.fault.get_or_insert(M::RecorderUnknown);
            self.snapshot_recorder = Some(recorder);
            self.snapshot_notice = Some(tr(cx, M::RecorderUnknown).into());
            cx.notify();
            return false;
        };

        // Exclusive close owner. Background workers continue to be polled,
        // but no normal terminal/Files/editor/layout controls are rendered.
        let previous_focus = window.focused(cx);
        let focus = cx.focus_handle();
        self.closing = Some(Close::Window);
        self.closing_wait = true;
        self.close_notice = None;
        recorder.stopping = true;
        let pending = recorder.pending.take();
        self.snapshot_final_close = Some(FinalClose {
            token: Rc::new(()),
            focus: focus.clone(),
            previous_focus,
            frozen,
            consent,
            ledger,
            recorder,
            pending,
            state: PanelState::Waiting,
        });
        focus.focus(window, cx);
        cx.notify();
        false
    }

    fn current_final_review(
        &self,
        closing: &FinalClose,
        window: &mut Window,
        cx: &mut App,
    ) -> (CloseFreeze, bool) {
        let guards = self.closing == Some(Close::Window)
            && self.closing_wait
            && self.close_notice.is_none()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && !self.pane_modal.active()
            && self.actual_window_close_clear(&closing.consent, window, cx);
        match self.freeze_final_close(window, cx) {
            Ok(frozen) => (frozen, guards),
            Err(_) => (closing.frozen.clone(), false),
        }
    }

    /// Re-run every old window preflight and guard immediately before consuming
    /// exit. No epoch mutation, no asynchronous continuation between a
    /// successful ledger exit and the actual remove_window call.
    fn recheck_final_review(
        &mut self,
        closing: &FinalClose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (CloseFreeze, bool) {
        let preflight = self.window_close_preflight(window, cx);
        let (current, guards) = self.current_final_review(closing, window, cx);
        let profiles = self.final_profiles_live(&current, cx);
        (current, guards && preflight && profiles)
    }

    /// Deactivation may be shorter than a 100 ms poll interval; latch review
    /// loss at the actual event so focus ABA cannot revive close consent.
    pub(in crate::workspace) fn retire_final_snapshot_close_review(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        if let Some(closing) = self.snapshot_final_close.as_mut() {
            let action = closing.ledger.advance(&closing.frozen, false);
            if matches!(action, Action::ReturnRequired) {
                closing.state = PanelState::ReturnRequired;
            }
            cx.notify();
        }
    }

    pub(in crate::workspace) fn poll_final_snapshot_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut closing) = self.snapshot_final_close.take() else {
            return;
        };
        if let Some(pending) = closing.pending.as_ref() {
            let receipt = match pending.receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(RecordingOutcome::Unknown),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = receipt {
                let pending = closing.pending.take().expect("accepted snapshot write");
                // The exact receiver belongs to this ticket. An impossible
                // mismatch cannot authorize a different accepted write's
                // terminal outcome; the ledger remains fail-closed waiting.
                closing
                    .ledger
                    .receive(&pending.ticket, result_for_ledger(result));
            }
        }
        let (current, guards) = self.current_final_review(&closing, window, cx);
        let action = closing.ledger.advance(&current, guards);
        let previous = closing.state;
        closing.state = match action {
            Action::AwaitReceipt => PanelState::Waiting,
            Action::SubmitFinal(ticket) => {
                if !self.final_profiles_live(&current, cx) {
                    closing
                        .ledger
                        .receive(&ticket, Outcome::RejectedBeforeWrite);
                    // Profile changed: historical state must not authorize
                    // leaving under the old consent.
                    closing.ledger.advance(&current, false);
                    PanelState::ReturnRequired
                } else {
                    match self.spawn_snapshot_write(&closing.recorder.authority, ticket.clone(), cx)
                    {
                        Ok(pending) => {
                            closing.pending = Some(pending);
                            PanelState::Waiting
                        }
                        Err(result) => {
                            closing.ledger.receive(&ticket, result_for_ledger(result));
                            match closing.ledger.advance(&current, guards) {
                                Action::DecideUnconfirmed(fault) => PanelState::Decision(fault),
                                _ => PanelState::ReturnRequired,
                            }
                        }
                    }
                }
            }
            Action::VerifyConfirmed | Action::VerifySkipped => {
                let (current, guards) = self.recheck_final_review(&closing, window, cx);
                // Bounded ordinary local metadata read, not a wait for the
                // writer or sync write. Actual baseline must match exactly.
                let fresh = if guards {
                    self.profiles
                        .snapshot_profile_store()
                        .and_then(|s| s.workspace_snapshot_store())
                        .and_then(|s| s.load())
                        .ok()
                        .flatten()
                } else {
                    None
                };
                if closing
                    .ledger
                    .verify_exit(&current, guards, fresh.as_ref())
                    .is_some()
                {
                    window.remove_window();
                    return;
                }
                match closing.ledger.advance(&current, guards) {
                    Action::DecideUnconfirmed(fault) => PanelState::Decision(fault),
                    _ => PanelState::ReturnRequired,
                }
            }
            Action::DecideUnconfirmed(fault) => PanelState::Decision(fault),
            Action::ReturnRequired | Action::Finished => PanelState::ReturnRequired,
        };
        if previous != closing.state {
            cx.notify();
        }
        self.snapshot_final_close = Some(closing);
    }

    fn finish_final_snapshot_decision(
        &mut self,
        token: &Rc<()>,
        reviewed: PanelState,
        leave: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut closing) = self.snapshot_final_close.take() else {
            return;
        };
        if !Rc::ptr_eq(&closing.token, token)
            || closing.state != reviewed
            || closing.frozen.scope.window != window.window_handle().window_id()
            || closing.pending.is_some()
            || closing.ledger.pending().is_some()
            || !window.is_window_active()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || matches!(reviewed, PanelState::Waiting)
        {
            self.snapshot_final_close = Some(closing);
            return;
        }
        if leave {
            if matches!(reviewed, PanelState::Decision(_)) {
                let (current, guards) = self.recheck_final_review(&closing, window, cx);
                if closing.ledger.leave_unconfirmed(&current, guards).is_some() {
                    window.remove_window();
                    return;
                }
                closing.state = PanelState::ReturnRequired;
            }
            self.snapshot_final_close = Some(closing);
            cx.notify();
            return;
        }
        let Some(returned) = closing.ledger.return_to_workspace() else {
            self.snapshot_final_close = Some(closing);
            return;
        };
        self.closing = None;
        self.closing_wait = false;
        self.close_notice = self.close_state(Close::Window, cx).0.map(|_| Close::Window);
        // Preserve unresolved receipt in stopped recorder. No new background
        // writes until explicit acknowledge/reload and another reviewed Save.
        closing.recorder.expected = returned.last_confirmed;
        closing.recorder.stopping = true;
        if let Some(fault) = returned.unresolved {
            closing.recorder.fault = Some(recorder_fault(fault));
            self.snapshot_recorder = Some(closing.recorder);
        }
        self.snapshot_notice = Some(
            tr(
                cx,
                if returned.final_receipt_confirmed {
                    M::FinalCloseReturnedAfterReceipt
                } else {
                    M::FinalCloseReturned
                },
            )
            .into(),
        );
        if self
            .freeze_final_close(window, cx)
            .is_ok_and(|current| current == closing.frozen)
            && let Some(focus) = closing.previous_focus
        {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(in crate::workspace) fn render_final_snapshot_close(&self, cx: &Context<Self>) -> Div {
        let closing = self
            .snapshot_final_close
            .as_ref()
            .expect("exclusive final close");
        let reviewed = closing.state;
        let token = closing.token.clone();
        let return_token = token.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .track_focus(&closing.focus)
            .child(div().text_lg().child(tr(cx, M::FinalCloseTitle)))
            .child(tr(
                cx,
                match reviewed {
                    PanelState::Waiting => M::FinalCloseWaiting,
                    PanelState::Decision(fault) => decision_message(fault),
                    PanelState::ReturnRequired => M::FinalCloseReviewChanged,
                },
            ))
            .when(!matches!(reviewed, PanelState::Waiting), |panel| {
                panel.child(
                    Button::new("final-snapshot-return")
                        .small()
                        .label(tr(cx, M::FinalCloseReturn))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.finish_final_snapshot_decision(
                                &return_token,
                                reviewed,
                                false,
                                window,
                                cx,
                            )
                        })),
                )
            })
            .when(matches!(reviewed, PanelState::Decision(_)), |panel| {
                panel.child(
                    Button::new("final-snapshot-leave-unconfirmed")
                        .small()
                        .label(tr(cx, M::FinalCloseLeaveUnconfirmed))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.finish_final_snapshot_decision(&token, reviewed, true, window, cx)
                        })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn window_dirty_consent_checks_actual_editor_owner_entity_and_buffer() {
        let stamp = EditorStamp {
            owner: EntityId::from(1),
            document: EntityId::from(2),
            buffer: "draft".into(),
            dirty: true,
        };
        let scope = CloseScope {
            window: WindowId::from(1),
            epoch: 2,
            files_context: 3,
            active_tab: None,
            show_files: false,
            tabs: vec![],
            documents: vec![stamp.clone()],
        };
        assert!(!WindowConsent::Clean.permits(&scope));
        let consent = WindowConsent::Discard(Box::new(scope.clone()));
        assert!(consent.permits(&scope));
        for changed in [
            EditorStamp {
                owner: EntityId::from(3),
                ..stamp.clone()
            },
            EditorStamp {
                document: EntityId::from(4),
                ..stamp.clone()
            },
            EditorStamp {
                buffer: "late IME".into(),
                ..stamp.clone()
            },
            EditorStamp {
                dirty: false,
                ..stamp
            },
        ] {
            assert!(!consent.permits(&CloseScope {
                documents: vec![changed],
                ..scope.clone()
            }));
        }
        assert!(!consent.permits(&CloseScope {
            documents: vec![],
            ..scope.clone()
        }));
        assert!(!consent.permits(&CloseScope { epoch: 99, ..scope }));
    }

    #[::core::prelude::v1::test]
    fn actual_receipt_mapping_never_promotes_unknown_or_known_no_write() {
        assert!(matches!(
            result_for_ledger(RecordingOutcome::Unknown),
            Outcome::Unknown
        ));
        assert!(matches!(
            result_for_ledger(RecordingOutcome::NotAdmitted(
                RecordingRejection::PolicyChangedOrUnreadable
            )),
            Outcome::RejectedBeforeWrite
        ));
    }

    // No GPUI window is created here. The fixture uses the production
    // recorder, exact disk CAS, actual receipt mapper, close ledger, and
    // startup review/parked PaneSession. Child termination tests the real
    // process boundary before any uncommitted B job is dispatched.
    const FIXTURE_PREFIX: &str = "nexaterm-close-fixture-";
    const FIXTURE_ROOT: &str = "NEXATERM_CLOSE_FIXTURE_ROOT";
    const FIXTURE_TOKEN: &str = "NEXATERM_CLOSE_FIXTURE_TOKEN";

    fn fixture_snapshot(
        profiles: &session_core::profiles::ProfileStore,
        label: &str,
    ) -> WorkspaceSnapshot {
        let rows = profiles.search_records(label);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].profile.label, label);
        WorkspaceSnapshot {
            capture: Capture::Checkpoint,
            tabs: vec![StoredTab {
                layout: Layout::Single,
                panes: vec![StoredPane::from_saved(rows[0], 0, None).unwrap()],
                active_slot: 0,
            }],
            active_tab: Some(0),
            omitted_tabs: 0,
            files_visible: false,
        }
    }

    #[::core::prelude::v1::test]
    #[ignore = "child only; launched by the isolated crash fixture"]
    fn snapshot_crash_prepared_child() {
        use session_core::profiles::ProfileStore;
        use std::{fs, path::PathBuf, time::Duration};
        let root_arg = std::env::var_os(FIXTURE_ROOT);
        let token_arg = std::env::var(FIXTURE_TOKEN);
        if root_arg.is_none() && token_arg.is_err() {
            // A blanket --ignored invocation is not the child protocol.
            return;
        }
        let root = PathBuf::from(root_arg.expect("fixture-only child root"));
        let token = token_arg.expect("fixture-only child token");
        let temp = std::env::temp_dir().canonicalize().unwrap();
        assert_eq!(root.canonicalize().unwrap(), root);
        assert_eq!(root.parent(), Some(temp.as_path()));
        assert!(token.starts_with(FIXTURE_PREFIX));
        assert_eq!(
            root.file_name().and_then(|n| n.to_str()),
            Some(token.as_str())
        );
        assert_eq!(
            fs::read_to_string(root.join("fixture-token")).unwrap(),
            token
        );

        let profiles = ProfileStore::at(root.join("profiles.json")).unwrap();
        let store = profiles.workspace_snapshot_store().unwrap();
        let confirmed = store.load().unwrap().unwrap();
        let old = fixture_snapshot(&profiles, "fixture-alpha");
        let proposal = fixture_snapshot(&profiles, "fixture-beta");
        assert_eq!(confirmed.current.as_ref(), Some(&old));
        assert_ne!(old, proposal);
        let policy = profiles.workspace_policy_store().unwrap();
        let authority = policy.recording_authority().unwrap().unwrap();
        let _unsubmitted = authority.prepare(&confirmed, proposal).unwrap();
        // Preparation alone must not change the file. Mark readiness only
        // after the real production job has been prepared, then never
        // execute it. The parent forcibly terminates this process.
        assert_eq!(store.load().unwrap(), Some(confirmed));
        use std::io::Write;
        let mut ready = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join("fixture-prepared"))
            .unwrap();
        ready.write_all(token.as_bytes()).unwrap();
        ready.sync_all().unwrap();
        drop(ready);
        // Bounded orphan prevention if the parent itself is interrupted.
        std::thread::sleep(Duration::from_secs(30));
        panic!("parent did not terminate the prepared fixture");
    }

    fn verify_parked_startup(
        root: &std::path::Path,
        confirmed: &LoadedWorkspace,
        endpoint: &std::net::TcpListener,
    ) {
        use session_core::{PaneSession, PaneStatus, profiles::ProfileStore};
        use terminal_runtime::Viewport;
        let profiles = ProfileStore::at(root.join("profiles.json")).unwrap();
        let StartupPlan::Ready(prepared) = profiles.prepare_startup_restore().unwrap() else {
            panic!("fully saved synthetic layout must have an inert startup plan");
        };
        let (approved, mut targets, loaded, _) = prepared.verify(&profiles).unwrap().into_parts();
        assert_eq!(&loaded, confirmed);
        assert_eq!(approved.tabs.len(), 1);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].len(), 1);
        let target = targets.pop().unwrap().pop().unwrap();
        assert_eq!(target.address, endpoint.local_addr().unwrap().to_string());
        let mut pane = PaneSession::new_parked_ssh(target);
        assert!(pane.is_restore_controlled());
        for _ in 0..3 {
            pane.poll(Some(Viewport::new(80, 24)));
            assert_eq!(pane.generation(), 0);
            assert_eq!(pane.status(), &PaneStatus::Closed(None));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            endpoint.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[::core::prelude::v1::test]
    fn snapshot_crash_before_submit_preserves_a_then_normal_close_drains_b_and_verifies_disk() {
        use session_core::profiles::workspace_snapshot::startup_policy::WorkspacePolicy;
        use session_core::profiles::{Profile, ProfileAuth, ProfileStore};
        use std::{
            fs,
            net::TcpListener,
            process::{Child, Command, Stdio},
            sync::mpsc,
            thread,
            time::Duration,
        };

        // This fixture owns both synthetic numeric loopback endpoints; no
        // service or real profile/credential is used.
        let alpha = TcpListener::bind("127.0.0.1:0").unwrap();
        let beta = TcpListener::bind("127.0.0.1:0").unwrap();
        alpha.set_nonblocking(true).unwrap();
        beta.set_nonblocking(true).unwrap();
        let tmp = tempfile::Builder::new()
            .prefix(FIXTURE_PREFIX)
            .tempdir()
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let token = root.file_name().unwrap().to_str().unwrap();
        fs::write(root.join("fixture-token"), token).unwrap();
        let mut profiles = ProfileStore::at(root.join("profiles.json")).unwrap();
        for (label, endpoint) in [("fixture-alpha", &alpha), ("fixture-beta", &beta)] {
            profiles
                .insert_with_id(Profile {
                    label: label.into(),
                    address: endpoint.local_addr().unwrap().to_string(),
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
        }
        let store = profiles.workspace_snapshot_store().unwrap();
        let a = fixture_snapshot(&profiles, "fixture-alpha");
        let b = fixture_snapshot(&profiles, "fixture-beta");
        let baseline = store.save(None, a.clone()).unwrap();
        let mut policy = profiles.workspace_policy_store().unwrap();
        policy
            .save(WorkspacePolicy {
                restore_parked_on_launch: true,
                record_layouts: true,
            })
            .unwrap();
        let original = fs::read(root.join("workspace.json")).unwrap();

        struct ChildGuard(Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if self.0.try_wait().ok().flatten().is_none() {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        // Harness test names omit the crate name prefix from module_path!.
        let module = module_path!().split_once("::").unwrap().1;
        let child_test = format!("{module}::snapshot_crash_prepared_child");
        let mut child = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .arg("--ignored")
                .arg("--exact")
                .arg(child_test)
                .env(FIXTURE_ROOT, &root)
                .env(FIXTURE_TOKEN, token)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if fs::read_to_string(root.join("fixture-prepared"))
                .ok()
                .as_deref()
                == Some(token)
            {
                break;
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "fixture child exited before B prepare"
            );
            assert!(Instant::now() < deadline, "fixture child did not prepare B");
            thread::sleep(Duration::from_millis(10));
        }
        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());
        assert_eq!(fs::read(root.join("workspace.json")).unwrap(), original);
        assert_eq!(store.load().unwrap(), Some(baseline.clone()));
        verify_parked_startup(&root, &baseline, &alpha);

        let authority = policy.recording_authority().unwrap().unwrap();
        let mut blank = a.clone();
        blank.tabs.clear();
        blank.active_tab = None;
        blank.omitted_tabs = 2;
        assert!(authority.prepare(&baseline, blank).is_err());
        assert_eq!(fs::read(root.join("workspace.json")).unwrap(), original);

        // Real asynchronous actor control: the accepted desktop ticket is
        // pending while this worker waits to enter the production CAS. Once
        // it publishes B, hold its actual receipt separately; close must
        // still wait even if the new file already exists.
        let checkpoint = SnapshotTicket {
            id: 20,
            kind: WriteKind::Checkpoint,
            expected: baseline.clone(),
            capture: b.clone(),
        };
        let job = authority
            .prepare(&checkpoint.expected, checkpoint.capture.clone())
            .unwrap();
        let (start_tx, start_rx) = mpsc::sync_channel(1);
        let (published_tx, published_rx) = mpsc::sync_channel(1);
        let (deliver_tx, deliver_rx) = mpsc::sync_channel(1);
        let (send, receiver) = mpsc::sync_channel(1);
        let actor = thread::spawn(move || {
            start_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let result = job.execute();
            published_tx.send(()).unwrap();
            deliver_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            send.send(result).unwrap();
        });
        let pending = PendingCheckpoint {
            ticket: checkpoint.clone(),
            receiver,
        };
        let mut clean = b.clone();
        clean.capture = Capture::CleanExit;
        let frozen = Freeze {
            scope: 41u64,
            capture: Some(clean.clone()),
        };
        let mut ledger = CloseSnapshotLedger::new(
            frozen.clone(),
            baseline.clone(),
            21,
            true,
            Prior::Accepted(checkpoint.clone()),
        )
        .unwrap();
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(ledger.return_to_workspace().is_none());
        assert!(ledger.verify_exit(&frozen, true, Some(&baseline)).is_none());
        assert!(matches!(
            pending.receiver.try_recv(),
            Err(TryRecvError::Empty)
        ));
        assert_eq!(store.load().unwrap(), Some(baseline.clone()));
        start_tx.send(()).unwrap();
        published_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let checkpoint_disk = store.load().unwrap().unwrap();
        assert_eq!(checkpoint_disk.current.as_ref(), Some(&b));
        assert_eq!(checkpoint_disk.previous.as_ref(), Some(&a));
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(
            ledger
                .verify_exit(&frozen, true, Some(&checkpoint_disk))
                .is_none()
        );

        deliver_tx.send(()).unwrap();
        let receipt = pending
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        actor.join().unwrap();
        assert_eq!(receipt.confirmed_for(&b), Some(&checkpoint_disk));
        assert!(ledger.receive(&pending.ticket, result_for_ledger(receipt)));
        let Action::SubmitFinal(final_ticket) = ledger.advance(&frozen, true) else {
            panic!("exact terminal checkpoint receipt must enable one final submission");
        };
        assert_eq!(final_ticket.expected, checkpoint_disk);
        assert_eq!(final_ticket.capture, clean);
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);

        let final_job = authority
            .prepare(&final_ticket.expected, final_ticket.capture.clone())
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let actor = thread::spawn(move || tx.send(final_job.execute()).unwrap());
        let outcome = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        actor.join().unwrap();
        let final_disk = store.load().unwrap().unwrap();
        assert_eq!(outcome.confirmed_for(&clean), Some(&final_disk));
        assert_eq!(final_disk.current.as_ref(), Some(&clean));
        assert_eq!(final_disk.previous.as_ref(), Some(&a));
        assert!(ledger.receive(&final_ticket, result_for_ledger(outcome)));
        assert_eq!(ledger.advance(&frozen, true), Action::VerifyConfirmed);
        assert_eq!(
            ledger.verify_exit(&frozen, true, Some(&final_disk)),
            Some(crate::workspace::snapshot_close_ledger::Exit::Confirmed)
        );
        assert_eq!(ledger.advance(&frozen, true), Action::Finished);
        verify_parked_startup(&root, &final_disk, &beta);
        assert_eq!(
            alpha.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            beta.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
