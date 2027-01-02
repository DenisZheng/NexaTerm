//! Explicit one-shot inventory of the current remote user's crontab. The
//! decoded metadata and actual line are untrusted, optional display only.
use super::*;
use crate::localization::{self as i18n, OpsText, UiMessage as M, tr};
use gpui_kit::component::WindowExt;
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    network_diagnostic::display_output,
    profiles::SavedProfile,
    remote_exec::Admission,
    scheduled_inventory::{self, Listing, ManagedTask, Outcome, Receipt, Task},
};
use std::{rc::Rc, time::Instant};

const MAX_RECEIPTS: usize = 6;
const PAGE_SIZE: usize = 8;
const FIELD_PREVIEW: usize = 512;
const COMMAND_PREVIEW: usize = 2048;
const ERROR_PREVIEW: usize = 4096;
const PROFILE_CHECK: Duration = Duration::from_secs(1);

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    tab: TabId,
    pane: EntityId,
    generation: u64,
    view: EntityId,
    members: Vec<(EntityId, usize)>,
    files_context: u64,
    close_epoch: u64,
    saved: Option<SavedProfile>,
    label: String,
}
#[derive(Clone)]
struct Review {
    nonce: Rc<()>,
    owner: Owner,
    command: &'static str,
}
impl Review {
    fn new(owner: Owner) -> Self {
        Self {
            nonce: Rc::new(()),
            owner,
            command: scheduled_inventory::READ_COMMAND,
        }
    }
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.nonce, &other.nonce)
            && self.owner == other.owner
            && self.command == other.command
    }
    fn matches(&self, owner: &Owner) -> bool {
        self.owner == *owner
            && self.command == scheduled_inventory::READ_COMMAND
            && owner
                .saved
                .as_ref()
                .is_none_or(|s| s.profile.jump_profile_id.is_none())
    }
}
struct Panel {
    ticket: Rc<()>,
    owner: Owner,
    scope: FocusHandle,
    review: Option<Review>,
    notice: Option<&'static str>,
    next_profile_check: Instant,
    _leave: Subscription,
}
struct HistoryPanel {
    ticket: Rc<()>,
    scope: FocusHandle,
    _leave: Subscription,
}
struct Running {
    id: u64,
    ticket: Rc<()>,
    owner: Owner,
    task: Task,
    cancelled: bool,
}
impl Running {
    fn cancel(&mut self) {
        if !self.cancelled {
            self.task.cancel();
            self.cancelled = true;
        }
    }
}

struct Row {
    id: u64,
    owner: Owner,
    status: String,
    elapsed_ms: u128,
    listing: Option<Listing>,
    stderr: String,
    page: usize,
}
impl Row {
    fn pages(&self) -> usize {
        self.listing
            .as_ref()
            .map_or(1, |l| l.managed.len().div_ceil(PAGE_SIZE).max(1))
    }
}
#[cfg(test)]
fn preview(text: &str, limit: usize) -> String {
    preview_for(text, limit, Locale::SimplifiedChinese)
}
fn preview_for(text: &str, limit: usize, locale: Locale) -> String {
    let end = text.floor_char_boundary(text.len().min(limit));
    let mut shown = display_output(&text.as_bytes()[..end]);
    if end < text.len() {
        shown.push_str(match locale {
            Locale::English => " [text preview truncated]",
            Locale::SimplifiedChinese => " [文本预览截断]",
        });
    }
    shown
}
fn safe_stderr(text: &str, locale: Locale) -> String {
    // Core has escaped stderr already. Only bound its text presentation.
    let end = text.floor_char_boundary(text.len().min(ERROR_PREVIEW));
    let mut s = text[..end].to_owned();
    if end < text.len() {
        s.push_str(match locale {
            Locale::English => " [stderr preview truncated]",
            Locale::SimplifiedChinese => " [stderr 预览截断]",
        });
    }
    s
}
#[cfg(test)]
fn row_from_receipt(id: u64, owner: Owner, receipt: Receipt) -> Row {
    row_from_receipt_for(id, owner, receipt, Locale::SimplifiedChinese)
}
fn row_from_receipt_for(id: u64, owner: Owner, receipt: Receipt, locale: Locale) -> Row {
    let mut row = Row {
        id,
        owner,
        elapsed_ms: receipt.observed_elapsed.as_millis(),
        status: String::new(),
        listing: None,
        stderr: String::new(),
        page: 0,
    };
    if row.owner.generation != receipt.generation {
        row.status = M::ScheduledMismatch.text(locale).into();
        return row;
    }
    match receipt.outcome {
        Outcome::Listed { listing, stderr } => {
            row.status = if listing.managed.is_empty() && listing.unmanaged_lines == 0 {
                M::ScheduledEmpty.text(locale).into()
            } else {
                OpsText::ScheduledCount {
                    managed: listing.managed.len(),
                    unmanaged: listing.unmanaged_lines,
                }
                .text(locale)
            };
            row.listing = Some(listing);
            row.stderr = safe_stderr(&stderr, locale);
        }
        Outcome::InvalidOutput { error, stderr } => {
            row.status = OpsText::ScheduledParseFailure {
                error: &format!("{error:?}"),
            }
            .text(locale);
            row.stderr = safe_stderr(&stderr, locale);
        }
        Outcome::CommandFailed {
            exit_status,
            stderr,
        } => {
            row.status = OpsText::ScheduledCommandFailure { exit: exit_status }.text(locale);
            row.stderr = safe_stderr(&stderr, locale);
        }
        Outcome::Rejected => row.status = M::ScheduledRejected.text(locale).into(),
        Outcome::Incomplete {
            reason,
            may_have_run,
        } => {
            let detail = if reason == session_core::remote_exec::IncompleteReason::OutputLimit {
                M::ScheduledOutputLimit.text(locale)
            } else {
                ""
            };
            row.status = OpsText::Incomplete {
                reason: &format!("{reason:?}"),
                may_have_run,
                detail,
                inventory: true,
            }
            .text(locale);
        }
    }
    row
}
#[cfg(test)]
fn declaration(task: &ManagedTask) -> (&'static str, &'static str) {
    declaration_for(task, Locale::SimplifiedChinese)
}
fn declaration_for(task: &ManagedTask, locale: Locale) -> (&'static str, &'static str) {
    (
        if task.declared_enabled {
            M::ScheduledDeclaredEnabled.text(locale)
        } else {
            M::ScheduledDeclaredDisabled.text(locale)
        },
        if task.prefix_consistent {
            M::ScheduledPrefixConsistent.text(locale)
        } else {
            M::ScheduledPrefixMismatch.text(locale)
        },
    )
}

#[derive(Clone)]
struct Reveal {
    presentation: Rc<()>,
    receipt: u64,
    owner: Owner,
    index: usize,
    task_id: String,
    page: usize,
}
impl PartialEq for Reveal {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.presentation, &other.presentation)
            && self.receipt == other.receipt
            && self.owner == other.owner
            && self.index == other.index
            && self.task_id == other.task_id
            && self.page == other.page
    }
}
impl Eq for Reveal {}
#[derive(Default)]
pub(super) struct ScheduledUi {
    panel: Option<Panel>,
    history: Option<HistoryPanel>,
    active: Option<Running>,
    rows: Vec<Row>,
    selected: Option<u64>,
    reveal: Option<Reveal>,
    next_id: u64,
}
impl ScheduledUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some() || self.history.is_some()
    }
    fn push(&mut self, row: Row) {
        let id = row.id;
        self.rows.push(row);
        if self.rows.len() > MAX_RECEIPTS {
            self.rows.remove(0);
        }
        if self
            .selected
            .is_none_or(|s| !self.rows.iter().any(|r| r.id == s))
        {
            self.selected = Some(id);
            self.reveal = None;
        }
    }
    fn reveal_valid(&self, r: &Reveal, presentation: &Rc<()>) -> bool {
        Rc::ptr_eq(&r.presentation, presentation)
            && self.selected == Some(r.receipt)
            && self
                .rows
                .iter()
                .find(|row| row.id == r.receipt && row.owner == r.owner && row.page == r.page)
                .and_then(|row| row.listing.as_ref())
                .and_then(|l| l.managed.get(r.index))
                .is_some_and(|task| task.id == r.task_id && r.index / PAGE_SIZE == r.page)
    }
    fn toggle_reveal(&mut self, r: Reveal, presentation: &Rc<()>) {
        if self.reveal_valid(&r, presentation) {
            if self.reveal.as_ref() == Some(&r) {
                self.reveal = None;
            } else {
                self.reveal = Some(r);
            }
        }
    }
}
impl Workspace {
    fn scheduled_surface_clear(&self, cx: &App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !(self.launcher_panel_open()
            || self.ai_ui.panel_open()
            || self.display_settings.panel_open()
            || self.vault_ui.panel_open()
            || self.closing.is_some()
            || self.close_notice.is_some()
            || self.monitor_panel.is_some()
            || self.snapshot_panel.is_some()
            || self.command_panel.is_some()
            || self.network_diagnostic.panel_open()
            || self.docker_inventory.panel_open()
            || self.forwarding.panel_open()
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
            || self.profiles.search_composing(cx))
    }
    fn scheduled_owner(&self, cx: &App) -> Option<Owner> {
        if !self.scheduled_surface_clear(cx) {
            return None;
        }
        let tab = self.active()?;
        let pane = self.active_pane()?;
        let ssh = pane.read(cx);
        if !ssh.quick_search_allowed() || !ssh.docker_inventory_route_supported() {
            return None;
        }
        let (generation, _, _) = ssh.multi_exec_endpoint()?;
        let single = self.active_single_command_target(cx)?;
        let view = match &tab.view {
            TerminalTab::One(v) => v.entity_id(),
            TerminalTab::Split(v) => v.entity_id(),
            TerminalTab::Quad(v) => v.entity_id(),
        };
        let saved = ssh.saved_origin().cloned();
        let label = format!(
            "{}{}",
            single.label(),
            saved.as_ref().map_or(String::new(), |s| {
                crate::workspace_profiles::profile_route_suffix(&s.profile)
            })
        );
        Some(Owner {
            tab: tab.id,
            pane: pane.entity_id(),
            generation,
            view,
            members: tab
                .panes
                .iter()
                .enumerate()
                .map(|(i, p)| (p.entity_id(), tab.pane_slot(i)))
                .collect(),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
            saved,
            label,
        })
    }
    fn scheduled_profile_current(&self, o: &Owner) -> bool {
        o.saved.as_ref().is_none_or(|s| {
            self.profiles
                .verify_profile_selection(std::slice::from_ref(s))
                .is_ok()
        })
    }
    pub(super) fn can_open_scheduled_inventory(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.scheduled_inventory.panel_open()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.scheduled_surface_clear(cx)
            && (self.scheduled_owner(cx).is_some()
                || self.scheduled_inventory.active.is_some()
                || !self.scheduled_inventory.rows.is_empty())
    }
    pub(super) fn open_scheduled_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_scheduled_inventory(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let leave_ticket = ticket.clone();
        let leave = cx.on_focus_out(&scope, window, move |this, _, _, cx| {
            if let Some(p) = this
                .scheduled_inventory
                .panel
                .as_mut()
                .filter(|p| Rc::ptr_eq(&p.ticket, &leave_ticket))
            {
                p.review = None;
                this.scheduled_inventory.reveal = None;
                cx.notify();
            } else if this
                .scheduled_inventory
                .history
                .as_ref()
                .is_some_and(|p| Rc::ptr_eq(&p.ticket, &leave_ticket))
            {
                this.scheduled_inventory.reveal = None;
                cx.notify();
            }
        });
        if let Some(owner) = self.scheduled_owner(cx) {
            self.scheduled_inventory.panel = Some(Panel {
                ticket: ticket.clone(),
                owner,
                scope: scope.clone(),
                review: None,
                notice: None,
                next_profile_check: Instant::now(),
                _leave: leave,
            });
        } else {
            self.scheduled_inventory.history = Some(HistoryPanel {
                ticket: ticket.clone(),
                scope: scope.clone(),
                _leave: leave,
            });
        }
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && weak.upgrade().is_some_and(|w| {
                    let ui = &w.read(cx).scheduled_inventory;
                    ui.panel
                        .as_ref()
                        .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                        || ui
                            .history
                            .as_ref()
                            .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                })
            {
                scope.focus(window, cx);
            }
        });
        cx.notify();
    }
    fn scheduled_live(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.scheduled_inventory.panel.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag()
                && p.scope.contains_focused(window, cx)
                && self.scheduled_owner(cx).as_ref() == Some(&p.owner)
        })
    }
    fn review_scheduled(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.scheduled_live(ticket, window, cx) || self.scheduled_inventory.active.is_some() {
            return;
        }
        let p = self.scheduled_inventory.panel.as_ref().unwrap();
        let review = self
            .scheduled_profile_current(&p.owner)
            .then(|| Review::new(p.owner.clone()));
        let p = self.scheduled_inventory.panel.as_mut().unwrap();
        p.notice = review.is_none().then_some(tr(cx, M::OpsSavedChanged));
        p.review = review;
        p.next_profile_check = Instant::now() + PROFILE_CHECK;
        cx.notify();
    }
    fn start_scheduled(
        &mut self,
        ticket: &Rc<()>,
        expected: &Review,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.scheduled_live(ticket, window, cx) || self.scheduled_inventory.active.is_some() {
            return;
        }
        let p = self.scheduled_inventory.panel.as_ref().unwrap();
        if !p.review.as_ref().is_some_and(|r| r.same(expected))
            || !expected.matches(&p.owner)
            || !self.scheduled_profile_current(&p.owner)
        {
            let p = self.scheduled_inventory.panel.as_mut().unwrap();
            p.review = None;
            p.notice = Some(tr(cx, M::OpsStaleReview));
            cx.notify();
            return;
        }
        let Some(id) = self.scheduled_inventory.next_id.checked_add(1) else {
            return;
        };
        let owner = p.owner.clone();
        let panel_ticket = p.ticket.clone();
        let result = self
            .active_pane()
            .unwrap()
            .read(cx)
            .request_scheduled_inventory(owner.generation);
        let p = self.scheduled_inventory.panel.as_mut().unwrap();
        p.review = None;
        match result {
            Ok(task) => {
                p.notice = Some(tr(cx, M::ScheduledSubmitted));
                self.scheduled_inventory.next_id = id;
                self.scheduled_inventory.active = Some(Running {
                    id,
                    ticket: panel_ticket,
                    owner,
                    task,
                    cancelled: false,
                });
            }
            Err(e) => {
                p.notice = Some(match e {
                    Admission::Busy => tr(cx, M::OpsBusyNoRetry),
                    _ => tr(cx, M::OpsConnectionInvalid),
                })
            }
        }
        cx.notify();
    }
    fn close_scheduled(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self
            .scheduled_inventory
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.invalidate_owner_transition(window);
            self.scheduled_inventory.panel = None;
            self.scheduled_inventory.reveal = None;
            if let Some(run) = self
                .scheduled_inventory
                .active
                .as_mut()
                .filter(|r| Rc::ptr_eq(&r.ticket, ticket))
            {
                run.cancel();
            }
            cx.notify();
        } else if self
            .scheduled_inventory
            .history
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.invalidate_owner_transition(window);
            self.scheduled_inventory.history = None;
            self.scheduled_inventory.reveal = None;
            cx.notify();
        }
    }
    pub(super) fn suspend_scheduled_inventory(&mut self, window: &Window, cx: &mut Context<Self>) {
        let ticket = self
            .scheduled_inventory
            .panel
            .as_ref()
            .map(|p| p.ticket.clone())
            .or_else(|| {
                self.scheduled_inventory
                    .history
                    .as_ref()
                    .map(|p| p.ticket.clone())
            });
        if let Some(ticket) = ticket {
            self.close_scheduled(&ticket, window, cx);
        }
        if let Some(run) = &mut self.scheduled_inventory.active {
            run.cancel();
        }
    }
    pub(super) fn poll_scheduled_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.scheduled_inventory.panel_open() && self.scheduled_inventory.active.is_none() {
            return;
        }
        let owner = self.scheduled_owner(cx);
        let invalid =
            !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag();
        if let Some(p) = self.scheduled_inventory.history.as_ref()
            && (invalid || !self.scheduled_surface_clear(cx))
        {
            let ticket = p.ticket.clone();
            self.close_scheduled(&ticket, window, cx);
        }
        if let Some(p) = self.scheduled_inventory.panel.as_ref() {
            let ticket = p.ticket.clone();
            if invalid || owner.as_ref() != Some(&p.owner) {
                self.close_scheduled(&ticket, window, cx);
            } else if p.review.is_some() {
                let check = Instant::now() >= p.next_profile_check;
                let profile_ok = !check || self.scheduled_profile_current(&p.owner);
                let focused = p.scope.contains_focused(window, cx);
                let p = self.scheduled_inventory.panel.as_mut().unwrap();
                if check {
                    p.next_profile_check = Instant::now() + PROFILE_CHECK;
                }
                if !profile_ok || !focused {
                    p.review = None;
                    self.scheduled_inventory.reveal = None;
                    cx.notify();
                }
            }
        }
        if self
            .scheduled_inventory
            .reveal
            .as_ref()
            .is_some_and(|r| !self.scheduled_presentation_live(&r.presentation, window, cx))
        {
            self.scheduled_inventory.reveal = None;
            cx.notify();
        }
        if let Some(run) = &mut self.scheduled_inventory.active
            && !run.cancelled
            && (invalid || owner.as_ref() != Some(&run.owner))
        {
            run.cancel();
            cx.notify();
        }
        if let Some(receipt) = self
            .scheduled_inventory
            .active
            .as_mut()
            .and_then(|r| r.task.poll())
        {
            let run = self.scheduled_inventory.active.take().unwrap();
            if let Some(p) = self
                .scheduled_inventory
                .panel
                .as_mut()
                .filter(|p| Rc::ptr_eq(&p.ticket, &run.ticket))
                && p.review.is_none()
            {
                p.notice = Some(tr(cx, M::ScheduledReceipt));
            }
            self.scheduled_inventory.push(row_from_receipt_for(
                run.id,
                run.owner,
                receipt,
                i18n::active(cx).effective,
            ));
            cx.notify();
        }
    }
    fn change_scheduled_page(
        &mut self,
        id: u64,
        owner: &Owner,
        expected: usize,
        next: bool,
        cx: &mut Context<Self>,
    ) {
        if self.scheduled_inventory.selected != Some(id) {
            return;
        }
        let Some(row) = self
            .scheduled_inventory
            .rows
            .iter_mut()
            .find(|r| r.id == id && r.owner == *owner && r.page == expected)
        else {
            return;
        };
        row.page = if next {
            row.page.saturating_add(1).min(row.pages() - 1)
        } else {
            row.page.saturating_sub(1)
        };
        self.scheduled_inventory.reveal = None;
        cx.notify();
    }
    fn scheduled_presentation_live(
        &self,
        token: &Rc<()>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return false;
        }
        if let Some(p) = &self.scheduled_inventory.panel {
            Rc::ptr_eq(&p.ticket, token)
                && p.scope.contains_focused(window, cx)
                && self.scheduled_owner(cx).as_ref() == Some(&p.owner)
        } else {
            self.scheduled_inventory.history.as_ref().is_some_and(|p| {
                Rc::ptr_eq(&p.ticket, token)
                    && p.scope.contains_focused(window, cx)
                    && self.scheduled_surface_clear(cx)
            })
        }
    }
    fn render_scheduled_records(&self, cx: &Context<Self>, presentation: &Rc<()>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(self.scheduled_inventory.active.as_ref().map(|r| {
                let id = r.id;
                let owner = r.owner.clone();
                let ticket = r.ticket.clone();
                div()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().child(format!(
                        "{} #{id} · {}",
                        tr(cx, M::OpsTask),
                        r.owner.label
                    )))
                    .child(
                        Button::new("scheduled-inventory-cancel")
                            .small()
                            .ghost()
                            .label(if r.cancelled {
                                tr(cx, M::OpsRevoking)
                            } else {
                                tr(cx, M::ScheduledCancelQuery)
                            })
                            .disabled(r.cancelled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(r) =
                                    this.scheduled_inventory.active.as_mut().filter(|r| {
                                        r.id == id
                                            && r.owner == owner
                                            && Rc::ptr_eq(&r.ticket, &ticket)
                                    })
                                {
                                    r.cancel();
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .child(div().text_xs().child(tr(cx, M::ScheduledRecent)))
            .children(self.scheduled_inventory.rows.iter().rev().map(|r| {
                let id = r.id;
                let owner = r.owner.clone();
                Button::new(("scheduled-inventory-receipt", id))
                    .small()
                    .selected(self.scheduled_inventory.selected == Some(id))
                    .label(format!("{} #{id}", tr(cx, M::OpsQuery)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this
                            .scheduled_inventory
                            .rows
                            .iter()
                            .any(|r| r.id == id && r.owner == owner)
                        {
                            this.scheduled_inventory.selected = Some(id);
                            this.scheduled_inventory.reveal = None;
                            cx.notify();
                        }
                    }))
            }))
            .children(
                self.scheduled_inventory
                    .selected
                    .and_then(|id| self.scheduled_inventory.rows.iter().find(|r| r.id == id))
                    .map(|r| {
                        let id = r.id;
                        let page = r.page;
                        let pages = r.pages();
                        let previous = r.owner.clone();
                        let next = r.owner.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_1()
                            .child(div().text_xs().child(format!(
                                "{} #{id} · {}",
                                tr(cx, M::OpsReceipt),
                                r.owner.label
                            )))
                            .child(div().text_xs().child(format!(
                                "{} · {} {} ms",
                                r.status,
                                tr(cx, M::OpsLocalObserved),
                                r.elapsed_ms
                            )))
                            .children((!r.stderr.is_empty()).then(|| {
                                div().text_xs().child(format!(
                                    "{}:\n{}",
                                    tr(cx, M::OpsStderrPlain),
                                    r.stderr
                                ))
                            }))
                            .children(r.listing.as_ref().map(|l| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_xs().child(format!(
                                        "{} {}/{} · {} {}",
                                        tr(cx, M::OpsPage),
                                        page + 1,
                                        pages,
                                        tr(cx, M::OpsManaged),
                                        l.managed.len()
                                    )))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child(
                                                Button::new("scheduled-inventory-prev")
                                                    .small()
                                                    .label(tr(cx, M::PreviousPage))
                                                    .disabled(page == 0)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.change_scheduled_page(
                                                                id, &previous, page, false, cx,
                                                            )
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("scheduled-inventory-next")
                                                    .small()
                                                    .label(tr(cx, M::NextPage))
                                                    .disabled(page + 1 >= pages)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.change_scheduled_page(
                                                                id, &next, page, true, cx,
                                                            )
                                                        },
                                                    )),
                                            ),
                                    )
                                    .children(
                                        l.managed
                                            .iter()
                                            .enumerate()
                                            .skip(page * PAGE_SIZE)
                                            .take(PAGE_SIZE)
                                            .map(|(index, task)| {
                                                let (declared, prefix) = declaration_for(
                                                    task,
                                                    i18n::active(cx).effective,
                                                );
                                                let reveal = Reveal {
                                                    presentation: presentation.clone(),
                                                    receipt: id,
                                                    owner: r.owner.clone(),
                                                    index,
                                                    task_id: task.id.clone(),
                                                    page,
                                                };
                                                let shown =
                                                    self.scheduled_inventory.reveal.as_ref()
                                                        == Some(&reveal);
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .border_b_1()
                                                    .border_color(cx.theme().border)
                                                    .p_1()
                                                    .gap_1()
                                                    .child(div().text_xs().child(format!(
                                                        "{}: {} · ID {}",
                                                        tr(cx, M::Name),
                                                        preview_for(
                                                            &task.name,
                                                            FIELD_PREVIEW,
                                                            i18n::active(cx).effective
                                                        ),
                                                        preview_for(
                                                            &task.id,
                                                            FIELD_PREVIEW,
                                                            i18n::active(cx).effective
                                                        )
                                                    )))
                                                    .child(div().text_xs().child(format!(
                                                        "{}: {}\n{}\n{}",
                                                        tr(cx, M::OpsSchedule),
                                                        preview_for(
                                                            &task.cron,
                                                            FIELD_PREVIEW,
                                                            i18n::active(cx).effective
                                                        ),
                                                        declared,
                                                        prefix
                                                    )))
                                                    .child(div().text_xs().child(format!(
                                                        "{}: {}",
                                                        tr(cx, M::OpsUpdatedDeclared),
                                                        preview_for(
                                                            &task.updated_at,
                                                            FIELD_PREVIEW,
                                                            i18n::active(cx).effective
                                                        )
                                                    )))
                                                    .child(
                                                        Button::new((
                                                            "scheduled-inventory-show",
                                                            index,
                                                        ))
                                                        .small()
                                                        .ghost()
                                                        .label(if shown {
                                                            tr(cx, M::ScheduledHideCommand)
                                                        } else {
                                                            tr(cx, M::ScheduledShowCommand)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                if this.scheduled_presentation_live(
                                                                    &reveal.presentation,
                                                                    window,
                                                                    cx,
                                                                ) {
                                                                    this.scheduled_inventory
                                                                        .toggle_reveal(
                                                                            reveal.clone(),
                                                                            &reveal.presentation,
                                                                        );
                                                                    cx.notify();
                                                                }
                                                            },
                                                        )),
                                                    )
                                                    .children(shown.then(|| {
                                                        div().text_xs().child(format!(
                                                            "{}:\n{}\n{}:\n{}",
                                                            tr(cx, M::OpsCommandDeclaredPlain),
                                                            preview_for(
                                                                &task.command,
                                                                COMMAND_PREVIEW,
                                                                i18n::active(cx).effective
                                                            ),
                                                            tr(cx, M::OpsActualLinePlain),
                                                            preview_for(
                                                                &task.actual_line,
                                                                COMMAND_PREVIEW,
                                                                i18n::active(cx).effective
                                                            )
                                                        ))
                                                    }))
                                            }),
                                    )
                            }))
                    }),
            )
            .into_any_element()
    }
    pub(super) fn render_scheduled_inventory(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(history) = &self.scheduled_inventory.history {
            let ticket = history.ticket.clone();
            return Some(
                div()
                    .id("scheduled-history")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .track_focus(&history.scope)
                    .child(div().text_sm().child(tr(cx, M::ScheduledHistory)))
                    .child(div().text_xs().child(tr(cx, M::ScheduledNoOwner)))
                    .child(self.render_scheduled_records(cx, &history.ticket))
                    .child(
                        Button::new("scheduled-history-close")
                            .small()
                            .ghost()
                            .label(tr(cx, M::OpsCloseHistory))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_scheduled(&ticket, window, cx)
                            })),
                    )
                    .into_any_element(),
            );
        }
        let p = self.scheduled_inventory.panel.as_ref()?;
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let busy = self.scheduled_inventory.active.is_some();
        Some(
            div()
                .id("scheduled-panel")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .track_focus(&p.scope)
                .child(div().text_sm().child(tr(cx, M::ScheduledTitle)))
                .child(div().text_xs().child(p.owner.label.clone()))
                .child(div().text_xs().child(tr(cx, M::ScheduledPolicy)))
                .children(p.review.is_none().then(|| {
                    Button::new("scheduled-inventory-review")
                        .small()
                        .label(tr(cx, M::ScheduledReview))
                        .disabled(busy)
                        .on_click(
                            cx.listener(move |this, _, w, cx| {
                                this.review_scheduled(&ticket, w, cx)
                            }),
                        )
                }))
                .children(p.review.as_ref().map(|r| {
                    let expected = r.clone();
                    let token = p.ticket.clone();
                    let edit_token = token.clone();
                    let edit_review = r.clone();
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .border_1()
                        .border_color(cx.theme().border)
                        .p_1()
                        .child(div().text_xs().child(r.owner.label.clone()))
                        .child(div().text_xs().child(r.command))
                        .child(
                            Button::new("scheduled-inventory-start")
                                .small()
                                .primary()
                                .label(tr(cx, M::ScheduledConfirm))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.start_scheduled(&token, &expected, w, cx)
                                })),
                        )
                        .child(
                            Button::new("scheduled-inventory-edit")
                                .small()
                                .ghost()
                                .label(tr(cx, M::ScheduledCancelReview))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(p) =
                                        this.scheduled_inventory.panel.as_mut().filter(|p| {
                                            Rc::ptr_eq(&p.ticket, &edit_token)
                                                && p.review
                                                    .as_ref()
                                                    .is_some_and(|r| r.same(&edit_review))
                                        })
                                    {
                                        p.review = None;
                                        cx.notify();
                                    }
                                })),
                        )
                }))
                .children(p.notice.map(|not| div().text_xs().child(not)))
                .child(self.render_scheduled_records(cx, &p.ticket))
                .child(
                    Button::new("scheduled-inventory-close")
                        .small()
                        .ghost()
                        .label(tr(cx, M::ScheduledClose))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_scheduled(&close, window, cx)
                        })),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owner(id: u64) -> Owner {
        Owner {
            tab: TabId(id),
            pane: EntityId::from(id),
            generation: id + 1,
            view: EntityId::from(id),
            members: vec![(EntityId::from(id), 0)],
            files_context: 7,
            close_epoch: 9,
            saved: None,
            label: format!("fixture {id}"),
        }
    }
    fn receipt(owner: &Owner, outcome: Outcome) -> Receipt {
        Receipt {
            generation: owner.generation,
            observed_elapsed: Duration::from_millis(42),
            outcome,
        }
    }
    fn task() -> ManagedTask {
        ManagedTask {
            id: "fixture".into(),
            name: "fixture".into(),
            cron: "* * * * *".into(),
            command: "echo synthetic".into(),
            declared_enabled: true,
            updated_at: "now".into(),
            actual_line: "# tampered".into(),
            prefix_consistent: false,
        }
    }
    #[::core::prelude::v1::test]
    fn review_exact_owner_layout_generation_nonce_and_fixed_command() {
        let o = owner(1);
        let r = Review::new(o.clone());
        assert!(r.same(&r.clone()));
        assert!(r.matches(&o));
        assert!(!r.same(&Review::new(o.clone())));
        assert!(!r.matches(&owner(2)));
        let mut changed = o.clone();
        changed.generation += 1;
        assert!(!r.matches(&changed));
        let mut changed = o.clone();
        changed.files_context += 1;
        assert!(!r.matches(&changed));
        let mut changed = o.clone();
        changed.close_epoch += 1;
        assert!(!r.matches(&changed));
        let mut changed = o.clone();
        changed.members.push((EntityId::from(6), 1));
        assert!(!r.matches(&changed));
        let mut changed = r.clone();
        changed.command = "invalid";
        assert!(!changed.matches(&o));
        assert!(!r.same(&changed));
    }
    #[::core::prelude::v1::test]
    fn configured_jump_cannot_be_reviewed_even_with_a_matching_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store =
            session_core::profiles::ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        for label in ["fixture-parent", "fixture-target"] {
            store
                .insert(session_core::profiles::Profile {
                    label: label.into(),
                    address: "fixture.invalid:22".into(),
                    user: "fixture".into(),
                    auth: session_core::profiles::ProfileAuth::Password,
                    identity: None,
                    host_key: session_core::Fingerprint::Sha256([2; 32]).to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: None,
                    initial_dir: None,
                })
                .unwrap();
        }
        let mut saved = store.get_record("fixture-target").unwrap().clone();
        let parent = store.get_record("fixture-parent").unwrap().id.clone();
        let mut o = owner(1);
        o.saved = Some(saved.clone());
        assert!(Review::new(o.clone()).matches(&o));
        saved.profile.jump_profile_id = Some(Box::new(parent));
        o.saved = Some(saved);
        assert!(!Review::new(o.clone()).matches(&o));
    }
    #[::core::prelude::v1::test]
    fn typed_empty_unmanaged_only_invalid_nonzero_incomplete_and_stale_distinct() {
        let o = owner(1);
        let listed = |unmanaged_lines| Outcome::Listed {
            listing: Listing {
                managed: vec![],
                unmanaged_lines,
            },
            stderr: String::new(),
        };
        let empty = row_from_receipt(1, o.clone(), receipt(&o, listed(0)));
        assert!(empty.status.contains("完整空"));
        let raw = row_from_receipt(2, o.clone(), receipt(&o, listed(4)));
        assert!(!raw.status.contains("完整空"));
        assert!(raw.status.contains("行数不是任务数"));
        for outcome in [
            Outcome::InvalidOutput {
                error: scheduled_inventory::ParseError::Malformed,
                stderr: String::new(),
            },
            Outcome::CommandFailed {
                exit_status: 1,
                stderr: "no crontab for fixture".into(),
            },
            Outcome::Rejected,
            Outcome::Incomplete {
                reason: session_core::remote_exec::IncompleteReason::OutputLimit,
                may_have_run: true,
            },
            Outcome::Incomplete {
                reason: session_core::remote_exec::IncompleteReason::Cancelled,
                may_have_run: true,
            },
        ] {
            let row = row_from_receipt(3, o.clone(), receipt(&o, outcome));
            assert!(row.listing.is_none());
            assert_eq!(row.elapsed_ms, 42);
        }
        let wrong = row_from_receipt(4, o.clone(), receipt(&owner(7), listed(0)));
        assert!(wrong.listing.is_none());
        let (declared, prefix) = declaration(&task());
        assert!(declared.contains("未验证实际运行"));
        assert!(prefix.contains("不一致"));
    }
    #[::core::prelude::v1::test]
    fn old_receipt_and_sensitive_reveal_never_retarget_and_text_is_escaped() {
        let mut ui = ScheduledUi::default();
        for id in 1..=8 {
            let o = owner(id);
            ui.push(row_from_receipt(
                id,
                o.clone(),
                receipt(
                    &o,
                    Outcome::Listed {
                        listing: Listing {
                            managed: vec![task()],
                            unmanaged_lines: 0,
                        },
                        stderr: String::new(),
                    },
                ),
            ));
            if id == 3 {
                ui.selected = Some(3);
            }
        }
        assert_eq!(ui.rows.len(), MAX_RECEIPTS);
        assert_eq!(ui.selected, Some(3));
        assert_eq!(ui.rows.last().unwrap().id, 8);
        let presentation = Rc::new(());
        let valid = Reveal {
            presentation: presentation.clone(),
            receipt: 3,
            owner: owner(3),
            index: 0,
            task_id: "fixture".into(),
            page: 0,
        };
        ui.toggle_reveal(valid.clone(), &presentation);
        assert!(ui.reveal.as_ref() == Some(&valid));
        let mut wrong = valid.clone();
        wrong.owner = owner(8);
        assert!(!ui.reveal_valid(&wrong, &presentation));
        let mut wrong = valid.clone();
        wrong.page = 1;
        assert!(!ui.reveal_valid(&wrong, &presentation));
        assert!(!ui.reveal_valid(&valid, &Rc::new(())));
        ui.selected = Some(8);
        assert!(!ui.reveal_valid(&valid, &presentation));
        let text = preview("x\x1b\u{202e}y", usize::MAX);
        assert!(!text.contains('\x1b'));
        assert!(!text.contains('\u{202e}'));
        assert!(preview(&"汉".repeat(1000), FIELD_PREVIEW).contains("截断"));
    }
}
