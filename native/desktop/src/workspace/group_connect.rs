//! One reviewed SSH group launch at a time. Only real active-tab layout
//! admits a transport; receipt and cancellation use a separate worker ledger.
use super::*;
use crate::{
    localization::{UiMessage as M, tr},
    workspace_profiles::batch_connect::{Observation, RowState, Run},
};
use session_core::{
    PaneStatus,
    batch_launch::{BatchLaunch, Decision},
    profiles::{
        Group, GroupConnectPlan, GroupId, MAX_BATCH_NEW, ProfileAuth, ProfileId, SavedProfile,
    },
};
use std::{collections::BTreeSet, rc::Rc};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Handle {
    tab: TabId,
    owner: EntityId,
}

#[derive(Clone, Copy)]
struct Admission {
    handle: Handle,
    files_context: u64,
    close_epoch: u64,
}

#[derive(Default)]
pub(super) struct BatchUi {
    preview: Option<Preview>,
    run: Option<BatchRun>,
    notice: Option<String>,
}

const REVIEW_PAGE: usize = 25;

struct Preview {
    ticket: Rc<()>,
    plan: GroupConnectPlan,
    selected: BTreeSet<ProfileId>,
    open: BTreeSet<ProfileId>,
    allowed: Option<BTreeSet<ProfileId>>,
    page: usize,
    reviewed: BTreeSet<ProfileId>,
    files_context: u64,
    close_epoch: u64,
    retry: Option<Rc<()>>,
}

fn initial_group_selection(
    plan: &GroupConnectPlan,
    open: &BTreeSet<ProfileId>,
    only: Option<&BTreeSet<ProfileId>>,
) -> BTreeSet<ProfileId> {
    plan.members
        .iter()
        .filter(|(row, _)| {
            !open.contains(&row.id)
                && row.profile.advanced_options().is_none()
                && only.is_none_or(|ids| ids.contains(&row.id))
        })
        .take(MAX_BATCH_NEW)
        .map(|(row, _)| row.id.clone())
        .collect()
}
impl Preview {
    fn candidates(&self) -> impl Iterator<Item = &(SavedProfile, GroupId)> {
        self.plan.members.iter().filter(|(row, _)| {
            self.allowed
                .as_ref()
                .is_none_or(|ids| ids.contains(&row.id))
        })
    }
    fn page_count(&self) -> usize {
        self.candidates().count().div_ceil(REVIEW_PAGE).max(1)
    }
    fn page_members(&self) -> impl Iterator<Item = &(SavedProfile, GroupId)> {
        self.candidates()
            .skip(self.page.saturating_mul(REVIEW_PAGE))
            .take(REVIEW_PAGE)
    }
    fn visit_page(&mut self) {
        let visible: Vec<_> = self.page_members().map(|(row, _)| row.id.clone()).collect();
        self.reviewed.extend(visible);
    }
    fn ready(&self) -> bool {
        !self.selected.is_empty()
            && self.selected.is_subset(&self.reviewed)
            && !self.plan.members.iter().any(|(row, _)| {
                self.selected.contains(&row.id) && row.profile.advanced_options().is_some()
            })
    }
}

struct BatchRun {
    ticket: Rc<()>,
    plan: GroupConnectPlan,
    model: Run<Handle>,
    admission: Option<Admission>,
}

impl BatchUi {
    pub(super) fn has_active_attempt(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.model.rows.iter().any(|r| r.state.active()))
    }

    pub(super) fn preview_open(&self) -> bool {
        self.preview.is_some()
    }
}

impl Workspace {
    fn group_surface_clear(&self) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        #[cfg(windows)]
        if self.external_copy_busy {
            return false;
        }
        self.quick_search.is_none()
            && !self.restore_lane.busy()
            && self.multi_exec.is_none()
            && !self.show_files
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.close_notice.is_none()
            && self.allows_open_connection()
            && self.profiles.selection_idle()
    }

    fn open_profile_ids(&self, cx: &App) -> BTreeSet<ProfileId> {
        self.tabs
            .iter()
            .flat_map(|tab| &tab.panes)
            .filter_map(|pane| {
                let pane = pane.read(cx);
                let status = pane.batch_status();
                if status.can_disconnect() || status == &PaneStatus::Disconnecting {
                    pane.saved_origin().map(|row| row.id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn reviewed_open_ids(&self, plan: &GroupConnectPlan, cx: &App) -> BTreeSet<ProfileId> {
        let open = self.open_profile_ids(cx);
        plan.members
            .iter()
            .filter_map(|(row, _)| open.contains(&row.id).then_some(row.id.clone()))
            .collect()
    }

    fn new_group_preview(
        &self,
        plan: GroupConnectPlan,
        only: Option<&BTreeSet<ProfileId>>,
        retry: Option<Rc<()>>,
        cx: &App,
    ) -> Preview {
        let open = self.reviewed_open_ids(&plan, cx);
        let selected = initial_group_selection(&plan, &open, only);
        let mut preview = Preview {
            ticket: Rc::new(()),
            plan,
            selected,
            open,
            allowed: only.cloned(),
            page: 0,
            reviewed: BTreeSet::new(),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
            retry,
        };
        preview.visit_page();
        preview
    }

    pub(crate) fn can_begin_group_connect(&self) -> bool {
        self.profiles_visible() && self.group_surface_clear() && self.group_connect.run.is_none()
    }

    pub(crate) fn begin_group_connect(
        &mut self,
        expected: &Group,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_begin_group_connect() {
            return;
        }
        match self
            .profiles
            .group_connect_plan(&expected.id, true)
            .and_then(|plan| {
                if plan.ancestors.last() != Some(expected) {
                    return Err(std::io::Error::other("分组已经变化，请重新选择。"));
                }
                self.profiles.verify_group_connect_plan(&plan)?;
                Ok(plan)
            }) {
            Ok(plan) => {
                self.invalidate_owner_transition(window);
                self.profiles.invalidate_organizer_drag();
                self.group_connect.preview = Some(self.new_group_preview(plan, None, None, cx));
                self.group_connect.notice = None;
            }
            Err(error) => self.group_connect.notice = Some(error.to_string()),
        }
        cx.notify();
    }

    fn preview_matches(&self, ticket: &Rc<()>) -> bool {
        self.group_connect.preview.as_ref().is_some_and(|preview| {
            Rc::ptr_eq(&preview.ticket, ticket)
                && preview.files_context == self.files_context
                && preview.close_epoch == self.close_epoch
        }) && self.group_surface_clear()
    }

    fn toggle_group_descendants(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if !self.preview_matches(ticket) {
            return;
        }
        let preview = self.group_connect.preview.as_ref().expect("ticket");
        if preview.retry.is_some() {
            return;
        }
        let expected = preview.plan.ancestors.clone();
        match self
            .profiles
            .group_connect_plan(&preview.plan.root, !preview.plan.include_descendants)
            .and_then(|plan| {
                if plan.ancestors != expected {
                    return Err(std::io::Error::other("分组已经变化，请重新审核。"));
                }
                self.profiles.verify_group_connect_plan(&plan)?;
                Ok(plan)
            }) {
            Ok(plan) => {
                self.group_connect.preview = Some(self.new_group_preview(plan, None, None, cx));
                self.group_connect.notice = None;
            }
            Err(error) => self.group_connect.notice = Some(error.to_string()),
        }
        cx.notify();
    }

    fn change_review_page(
        &mut self,
        ticket: &Rc<()>,
        expected: usize,
        next: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.preview_matches(ticket) {
            return;
        }
        let preview = self.group_connect.preview.as_mut().expect("ticket");
        if preview.page != expected || next >= preview.page_count() || expected.abs_diff(next) != 1
        {
            return;
        }
        preview.page = next;
        preview.visit_page();
        cx.notify();
    }

    fn toggle_group_member(
        &mut self,
        ticket: &Rc<()>,
        page: usize,
        id: &ProfileId,
        cx: &mut Context<Self>,
    ) {
        if !self.preview_matches(ticket) {
            return;
        }
        let preview = self.group_connect.preview.as_mut().expect("ticket");
        if preview.page != page
            || preview.open.contains(id)
            || !preview.page_members().any(|(r, _)| &r.id == id)
        {
            return;
        }
        if preview.retry.is_some() {
            // The re-review contains only the previous failed IDs.
            let allowed = self.group_connect.run.as_ref().is_some_and(|run| {
                run.model
                    .rows
                    .iter()
                    .any(|r| &r.saved.id == id && matches!(r.state, RowState::Failed(_)))
            });
            if !allowed {
                return;
            }
        }
        if !preview.selected.remove(id) {
            if preview
                .page_members()
                .any(|(row, _)| &row.id == id && row.profile.advanced_options().is_some())
            {
                self.group_connect.notice = Some(tr(cx, M::AdvancedSshMultiPaneUnsupported).into());
            } else if preview.selected.len() < MAX_BATCH_NEW {
                preview.selected.insert(id.clone());
            } else {
                self.group_connect.notice = Some("单次最多审核 20 个新连接。".into());
            }
        }
        cx.notify();
    }

    fn cancel_group_preview(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self
            .group_connect
            .preview
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.invalidate_owner_transition(window);
            self.group_connect.preview = None;
            self.group_connect.notice = None;
            cx.notify();
        }
    }

    fn confirm_group_preview(
        &mut self,
        ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.preview_matches(ticket) {
            return;
        }
        let preview = self.group_connect.preview.as_ref().expect("ticket");
        let prior_matches = match (&preview.retry, &self.group_connect.run) {
            (None, None) => true,
            (Some(t), Some(run)) => Rc::ptr_eq(t, &run.ticket) && run.model.done(),
            _ => false,
        };
        if !prior_matches || !preview.ready() {
            return;
        }
        let open = self.reviewed_open_ids(&preview.plan, cx);
        if open != preview.open {
            self.group_connect.notice = Some("已打开连接发生变化，请取消并重新审核。".into());
            cx.notify();
            return;
        }
        let selected: Vec<_> = preview.selected.iter().cloned().collect();
        match self
            .profiles
            .verify_group_connect_plan(&preview.plan)
            .and_then(|_| preview.plan.selected(&selected, &open))
        {
            Ok(rows) => {
                self.invalidate_owner_transition(window);
                let preview = self.group_connect.preview.take().expect("ticket");
                self.group_connect.run = Some(BatchRun {
                    ticket: Rc::new(()),
                    plan: preview.plan,
                    model: Run::new(rows),
                    admission: None,
                });
                self.group_connect.notice = None;
                self.poll_group_connect(window, cx);
            }
            Err(error) => self.group_connect.notice = Some(error.to_string()),
        }
        cx.notify();
    }

    fn batch_pane(&self, handle: Handle) -> Option<Entity<SshView>> {
        self.tabs
            .iter()
            .find(|tab| tab.id == handle.tab)?
            .panes
            .iter()
            .find(|pane| pane.entity_id() == handle.owner)
            .cloned()
    }

    fn open_batch_row(
        &mut self,
        saved: &SavedProfile,
        gate: &BatchLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Handle, String> {
        let target = saved.profile.target().map_err(|err| err.to_string())?;
        let label = saved.profile.label.clone();
        let ordinal = self.ordinals.entry(label.clone()).or_default();
        *ordinal += 1;
        let title = format!("{label} · 终端 {ordinal}");
        let tab = TabId(self.next_tab);
        let pane = cx.new(|cx| {
            let mut view = SshView::new(target, "", true, Default::default(), window, cx);
            view.bind_saved_origin(saved.clone());
            assert!(
                view.bind_batch(gate.clone()),
                "fresh SSH pane must accept batch gate"
            );
            view
        });
        let handle = Handle {
            tab,
            owner: pane.entity_id(),
        };
        self.add(
            title,
            TerminalTab::One(pane),
            saved.profile.initial_dir.clone(),
            window,
            cx,
        );
        Ok(handle)
    }

    pub(super) fn poll_group_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut run) = self.group_connect.run.take() else {
            return;
        };
        let mut changed = false;
        for row in &mut run.model.rows {
            if !row.state.active() {
                continue;
            }
            let before = row.state.clone();
            let (observation, error) = match row.handle.and_then(|h| self.batch_pane(h)) {
                None => {
                    row.gate.cancel_pending();
                    (Observation::Missing, None)
                }
                Some(pane) => {
                    let pane = pane.read(cx);
                    if !pane.matches_batch(&row.gate) {
                        (Observation::Detached, Some("已手动重连，原尝试结束。"))
                    } else {
                        match pane.batch_status() {
                            PaneStatus::WaitingForLayout => (Observation::Layout, None),
                            PaneStatus::Connecting => (Observation::Connecting, None),
                            PaneStatus::Connected => {
                                // A watch state cannot be the receipt.
                                (
                                    Observation::Failed,
                                    Some("缺少实际 shell 确认，请查看终端。"),
                                )
                            }
                            PaneStatus::PassphraseRequired
                            | PaneStatus::PassphraseRejected
                            | PaneStatus::PasswordRequired
                            | PaneStatus::PasswordRejected
                            | PaneStatus::ProxyCredentialRequired
                            | PaneStatus::ProxyCredentialRejected => {
                                (Observation::WaitingUser, None)
                            }
                            PaneStatus::Disconnecting => (Observation::Stopping, None),
                            PaneStatus::Failed(_) => {
                                (Observation::Failed, Some("连接失败，请查看原终端。"))
                            }
                            PaneStatus::Closed(_) => (Observation::Closed, None),
                        }
                    }
                }
            };
            row.observe(observation, error);
            changed |= row.state != before;
        }
        // Do not steal focus from another tab, input form or connected terminal.
        // Only a still-current connecting pane can grant a next automatic admission.
        let has_queued = run.model.rows.iter().any(|r| r.state == RowState::Queued);
        if has_queued && !run.model.cancelled && !run.model.paused {
            let may_admit = self.group_connect.preview.is_none()
                && !cx.has_active_drag()
                && self.group_surface_clear()
                && run.admission.is_none_or(|admission| {
                    run.model.rows.iter().any(|row| {
                        row.handle == Some(admission.handle)
                            && row.gate.snapshot().decision == Decision::Pending
                    }) && self.active_tab == Some(admission.handle.tab)
                        && self
                            .active_pane()
                            .is_some_and(|p| p.entity_id() == admission.handle.owner)
                        && self.files_context == admission.files_context
                        && self.close_epoch == admission.close_epoch
                        && self.batch_pane(admission.handle).is_some_and(|p| {
                            let pane = p.read(cx);
                            pane.owns_keyboard_focus(window, cx)
                                && matches!(
                                    pane.batch_status(),
                                    PaneStatus::WaitingForLayout | PaneStatus::Connecting
                                )
                        })
                });
            if !may_admit {
                run.model.paused = true;
                changed = true;
            }
        }
        if let Some(index) = run.model.next() {
            let saved = run.model.rows[index].saved.clone();
            let gate = run.model.rows[index].gate.clone();
            if self.profiles.verify_group_connect_plan(&run.plan).is_err()
                || self.open_profile_ids(cx).contains(&saved.id)
            {
                run.model
                    .stop_queued("分组、成员或已打开连接已变化；请重新审核。");
            } else {
                match self.open_batch_row(&saved, &gate, window, cx) {
                    Ok(handle) => {
                        run.model.rows[index].handle = Some(handle);
                        run.model.rows[index].state = RowState::AwaitLayout;
                        run.admission = Some(Admission {
                            handle,
                            files_context: self.files_context,
                            close_epoch: self.close_epoch,
                        });
                    }
                    Err(error) => {
                        run.model.rows[index].state = RowState::Failed(error);
                        run.model.paused = true;
                    }
                }
            }
            changed = true;
        }
        self.group_connect.run = Some(run);
        if changed {
            cx.notify();
        }
    }

    fn resume_group_connect(
        &mut self,
        ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.group_connect.preview.is_some() || !self.group_surface_clear() {
            return;
        }
        let Some(run) = self
            .group_connect
            .run
            .as_mut()
            .filter(|r| Rc::ptr_eq(&r.ticket, ticket) && !r.model.cancelled && !r.model.done())
        else {
            return;
        };
        run.model.paused = false;
        // Explicit permission applies now, not an arbitrary later tab after
        // an outstanding layout/worker slot eventually becomes available.
        if run.model.next().is_none() {
            run.model.paused = true;
            cx.notify();
            return;
        }
        run.admission = None;
        self.poll_group_connect(window, cx);
        cx.notify();
    }

    fn cancel_group_connect(
        &mut self,
        ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut run) = self.group_connect.run.take() else {
            return;
        };
        if Rc::ptr_eq(&run.ticket, ticket) && !run.model.done() {
            run.model.cancel();
            for row in &run.model.rows {
                if row.gate.snapshot().decision == Decision::Cancel
                    && let Some(pane) = row.handle.and_then(|h| self.batch_pane(h))
                {
                    pane.update(cx, |pane, cx| pane.cancel_batch(&row.gate, window, cx));
                }
            }
        }
        self.group_connect.run = Some(run);
        cx.notify();
    }

    pub(super) fn pause_group_on_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The existing close confirmation may be cancelled by the user.
        // Pause new launches; actual pane retirement/drop cancels unready attempts.
        if self.group_connect.preview.is_some() {
            self.invalidate_owner_transition(window);
        }
        self.group_connect.preview = None;
        if let Some(run) = &mut self.group_connect.run {
            run.model.paused = true;
        }
        cx.notify();
    }

    fn focus_group_row(
        &mut self,
        ticket: &Rc<()>,
        expected: &ProfileId,
        handle: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing.is_some() {
            return;
        }
        let Some(run) = self
            .group_connect
            .run
            .as_mut()
            .filter(|r| Rc::ptr_eq(&r.ticket, ticket))
        else {
            return;
        };
        if !run
            .model
            .rows
            .iter()
            .any(|r| &r.saved.id == expected && r.handle == Some(handle))
        {
            return;
        }
        run.model.paused = true;
        let Some(tab) = self.tabs.iter_mut().find(|tab| {
            tab.id == handle.tab && tab.panes.iter().any(|p| p.entity_id() == handle.owner)
        }) else {
            return;
        };
        window.invalidate_interaction_scope();
        tab.active = handle.owner;
        self.group_connect.preview = None;
        self.shown_editor = None;
        self.advance_files_context();
        self.switch(handle.tab, window, cx);
        cx.notify();
    }

    fn dismiss_group_run(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self.group_connect.preview.is_none()
            && self
                .group_connect
                .run
                .as_ref()
                .is_some_and(|r| Rc::ptr_eq(&r.ticket, ticket) && r.model.done())
        {
            self.invalidate_owner_transition(window);
            self.group_connect.run = None;
            self.group_connect.notice = None;
            cx.notify();
        }
    }

    fn retry_group_run(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self.group_connect.preview.is_some() || !self.group_surface_clear() {
            return;
        }
        let Some(run) = self
            .group_connect
            .run
            .as_ref()
            .filter(|r| Rc::ptr_eq(&r.ticket, ticket) && r.model.done())
        else {
            return;
        };
        let failed: BTreeSet<_> = run
            .model
            .rows
            .iter()
            .filter(|r| matches!(r.state, RowState::Failed(_)))
            .map(|r| r.saved.id.clone())
            .collect();
        if failed.is_empty() {
            return;
        }
        match self
            .profiles
            .group_connect_plan(&run.plan.root, run.plan.include_descendants)
            .and_then(|plan| {
                self.profiles.verify_group_connect_plan(&plan)?;
                Ok(plan)
            }) {
            Ok(plan) => {
                let previous = run.ticket.clone();
                self.invalidate_owner_transition(window);
                self.group_connect.preview =
                    Some(self.new_group_preview(plan, Some(&failed), Some(previous), cx));
                self.group_connect.notice =
                    Some("重新审核失败项；不重试成功、取消或已打开的连接。".into());
            }
            Err(error) => self.group_connect.notice = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(super) fn render_group_connect_preview(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let preview = self.group_connect.preview.as_ref()?;
        let include = preview.ticket.clone();
        let confirm = include.clone();
        let cancel = include.clone();
        let title = preview
            .plan
            .ancestors
            .iter()
            .map(|g| g.name.as_str())
            .collect::<Vec<_>>()
            .join(" / ");
        let page = preview.page;
        let prev_ticket = preview.ticket.clone();
        let next_ticket = preview.ticket.clone();
        let pages = preview.page_count();
        Some(
            div()
                .id("batch-preview")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .child(div().text_sm().child(format!("审核批量 SSH · {title}")))
                .child(div().text_xs().child(format!(
                    "已选 {} / 20 · 已打开 {} 跳过",
                    preview.selected.len(),
                    preview.open.len()
                )))
                .child(
                    Button::new("batch-preview-desc")
                        .label(if preview.plan.include_descendants {
                            "包含子组"
                        } else {
                            "仅当前组"
                        })
                        .xsmall()
                        .selected(preview.plan.include_descendants)
                        .disabled(preview.retry.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_group_descendants(&include, cx)
                        })),
                )
                .children(
                    self.group_connect
                        .notice
                        .iter()
                        .cloned()
                        .map(|n| div().text_xs().child(n)),
                )
                .children(preview.page_members().map(|(row, group)| {
                    let selected = preview.selected.contains(&row.id);
                    let open = preview.open.contains(&row.id);
                    let unsupported = row.profile.advanced_options().is_some();
                    let ticket = preview.ticket.clone();
                    let id = row.id.clone();
                    let group_name = preview
                        .plan
                        .groups
                        .iter()
                        .find(|g| &g.id == group)
                        .map(|g| g.name.as_str())
                        .unwrap_or("");
                    div()
                        .flex()
                        .flex_col()
                        .p_1()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            Button::new(SharedString::from(format!(
                                "batch-select-{}",
                                row.id.as_str()
                            )))
                            .xsmall()
                            .selected(selected)
                            .disabled(open || (unsupported && !selected))
                            .label(format!(
                                "{}{}",
                                if open {
                                    "已开 · "
                                } else if selected {
                                    "已选 · "
                                } else {
                                    ""
                                },
                                row.profile.label
                            ))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.toggle_group_member(&ticket, page, &id, cx)
                                },
                            )),
                        )
                        .when(unsupported, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .child(tr(cx, M::AdvancedSshMultiPaneUnsupported)),
                            )
                        })
                        .child(div().text_xs().truncate().child(format!(
                            "{group_name} · {}@{}",
                            row.profile.user, row.profile.address
                        )))
                        .child(div().text_xs().truncate().child(format!(
                            "{} · {}",
                            match row.profile.auth {
                                ProfileAuth::PrivateKey => "私钥",
                                ProfileAuth::Password => "单次密码",
                            },
                            row.profile.host_key
                        )))
                }))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new("batch-preview-prev")
                                .xsmall()
                                .label("上一页")
                                .disabled(page == 0)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.change_review_page(
                                        &prev_ticket,
                                        page,
                                        page.saturating_sub(1),
                                        cx,
                                    )
                                })),
                        )
                        .child(div().text_xs().child(format!("{} / {}", page + 1, pages)))
                        .child(
                            Button::new("batch-preview-next")
                                .xsmall()
                                .label("下一页")
                                .disabled(page + 1 >= pages)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.change_review_page(&next_ticket, page, page + 1, cx)
                                })),
                        ),
                )
                .when(!preview.selected.is_empty() && !preview.ready(), |panel| {
                    panel.child(
                        div()
                            .text_xs()
                            .child("请翻阅所有已选连接所在的页后再确认。"),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("batch-preview-confirm")
                                .small()
                                .primary()
                                .label("确认连接")
                                .disabled(
                                    !preview.ready() || !self.preview_matches(&preview.ticket),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_group_preview(&confirm, window, cx)
                                })),
                        )
                        .child(
                            Button::new("batch-preview-cancel")
                                .small()
                                .ghost()
                                .label("返回")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.cancel_group_preview(&cancel, window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_group_connect_run(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let Some(run) = self.group_connect.run.as_ref() else {
            return self
                .group_connect
                .notice
                .clone()
                .map(|notice| div().p_1().text_xs().child(notice).into_any_element());
        };
        let done = run.model.done();
        let success = run
            .model
            .rows
            .iter()
            .filter(|r| r.state == RowState::Success)
            .count();
        let failed = run
            .model
            .rows
            .iter()
            .any(|r| matches!(r.state, RowState::Failed(_)));
        let resume = run.ticket.clone();
        let cancel = resume.clone();
        let dismiss = resume.clone();
        let retry = resume.clone();
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(cx.theme().border)
                .p_2()
                .gap_1()
                .child(div().text_sm().child(format!(
                    "批量 SSH · {success}/{} 已确认",
                    run.model.rows.len()
                )))
                .when(run.model.paused && !done, |panel| {
                    panel.child(
                        div()
                            .text_xs()
                            .child("派发已暂停。核对原窗格或继续剩余连接。"),
                    )
                })
                .child(
                    div()
                        .id("batch-run-receipts")
                        .max_h(px(128.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .children(run.model.rows.iter().map(|row| {
                            let ticket = run.ticket.clone();
                            let expected = row.saved.id.clone();
                            let handle = row.handle;
                            let status = match &row.state {
                                RowState::Queued => "待派发",
                                RowState::AwaitLayout => "等待原终端布局",
                                RowState::Connecting => "连接中",
                                RowState::WaitingUser => "等待一次性凭据",
                                RowState::Cancelling => "正在收尾",
                                RowState::Success => "已确认 shell",
                                RowState::Failed(reason) => reason.as_str(),
                                RowState::Cancelled => "已取消（可能曾发送请求）",
                            };
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_xs()
                                        .truncate()
                                        .child(format!("{} · {status}", row.saved.profile.label)),
                                )
                                .when_some(handle, |r, handle| {
                                    r.child(
                                        Button::new(SharedString::from(format!(
                                            "batch-focus-{}",
                                            row.saved.id.as_str()
                                        )))
                                        .xsmall()
                                        .ghost()
                                        .label("定位")
                                        .disabled(self.batch_pane(handle).is_none())
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.focus_group_row(
                                                    &ticket, &expected, handle, window, cx,
                                                )
                                            }),
                                        ),
                                    )
                                })
                        })),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(!done, |panel| {
                            panel
                                .child(
                                    Button::new("batch-resume")
                                        .xsmall()
                                        .label("继续剩余")
                                        .disabled(run.model.cancelled || !run.model.paused)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.resume_group_connect(&resume, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("batch-cancel")
                                        .xsmall()
                                        .ghost()
                                        .label("取消未完成")
                                        .disabled(run.model.cancelled)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.cancel_group_connect(&cancel, window, cx)
                                        })),
                                )
                        })
                        .when(done, |panel| {
                            panel
                                .child(
                                    Button::new("batch-retry")
                                        .xsmall()
                                        .label("重审失败项…")
                                        .disabled(!failed || self.group_connect.preview.is_some())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.retry_group_run(&retry, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("batch-dismiss")
                                        .xsmall()
                                        .ghost()
                                        .label("关闭结果")
                                        .disabled(self.group_connect.preview.is_some())
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.dismiss_group_run(&dismiss, window, cx)
                                        })),
                                )
                        }),
                )
                .children(
                    self.group_connect
                        .notice
                        .iter()
                        .cloned()
                        .map(|n| div().text_xs().child(n)),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Preview, REVIEW_PAGE, initial_group_selection};
    use session_core::{
        Fingerprint,
        profiles::{Profile, ProfileAuth, ProfileStore},
    };
    use std::{collections::BTreeSet, rc::Rc};

    #[test]
    fn every_selected_page_must_be_reviewed_and_retry_scope_is_finite() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
        let root = store.save_group(None, None, "root", "#123456").unwrap();
        let path = store.group_path(&root).unwrap();
        for i in 0..REVIEW_PAGE + 3 {
            store
                .insert_in_group(
                    Profile {
                        label: format!("entry{i}"),
                        address: "fixture.invalid:22".into(),
                        user: "tester".into(),
                        auth: ProfileAuth::Password,
                        identity: None,
                        host_key: Fingerprint::Sha256([2; 32]).to_string(),
                        proxy: None,
                        jump_profile_id: None,
                        vault_password_ref: None,
                        advanced: None,
                        initial_dir: None,
                    },
                    Some(&path),
                )
                .unwrap();
        }
        let plan = store.group_connect_plan(&root, true).unwrap();
        let all: Vec<_> = plan.members.iter().map(|(r, _)| r.id.clone()).collect();
        assert!(plan.selected(&all[..21], &BTreeSet::new()).is_err());
        let selected = BTreeSet::from([all[0].clone(), all[REVIEW_PAGE + 1].clone()]);
        let mut preview = Preview {
            ticket: Rc::new(()),
            plan,
            selected: selected.clone(),
            open: BTreeSet::new(),
            allowed: None,
            page: 0,
            reviewed: BTreeSet::new(),
            files_context: 0,
            close_epoch: 0,
            retry: None,
        };
        assert_eq!(preview.page_count(), 2);
        preview.visit_page();
        assert!(!preview.ready());
        preview.page = 1;
        preview.visit_page();
        assert!(preview.ready());
        preview.allowed = Some(selected);
        preview.page = 0;
        preview.reviewed.clear();
        assert_eq!(preview.page_count(), 1);
        assert_eq!(preview.page_members().count(), 2);
        preview.visit_page();
        assert!(preview.ready());
        // An advanced row stays visible in the same reviewed inventory but
        // cannot silently become a default batch selection or launch.
        let advanced_id = all[0].clone();
        let old = store.get_by_id(&advanced_id).unwrap().clone();
        let mut advanced = old.profile.clone();
        advanced.advanced = Some(Box::new(
            session_core::ssh_advanced::AdvancedOptions::new(
                30_000,
                45_000,
                20_000,
                session_core::terminal_encoding::TerminalEncoding::Gbk,
            )
            .unwrap(),
        ));
        store.save_with_advanced_options(&old, advanced).unwrap();
        let plan = store.group_connect_plan(&root, true).unwrap();
        assert!(plan.members.iter().any(|(r, _)| r.id == advanced_id));
        let default = initial_group_selection(&plan, &BTreeSet::new(), None);
        assert_eq!(default.len(), 20);
        assert!(!default.contains(&advanced_id));
        preview.plan = plan;
        preview.allowed = None;
        preview.selected = BTreeSet::from([advanced_id.clone()]);
        preview.reviewed = BTreeSet::from([advanced_id]);
        assert!(!preview.ready());
    }
}
