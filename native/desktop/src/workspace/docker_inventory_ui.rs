//! Read-only inventory on one explicitly reviewed, already authenticated SSH
//! pane. No container actions, arbitrary commands, privilege changes or retry.
use super::*;
use crate::localization::{self as i18n, OpsText, UiMessage as M, tr};
use gpui_kit::component::WindowExt;
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    docker_inventory::{Kind, Outcome, Receipt, Rows, Task},
    network_diagnostic::display_output,
    profiles::SavedProfile,
    remote_exec::Admission,
};
use std::{rc::Rc, time::Instant};

const MAX_RECEIPTS: usize = 6;
const ROWS_PER_PAGE: usize = 12;
const FIELD_PREVIEW: usize = 512;
const ERROR_PREVIEW: usize = 4096;
const PROFILE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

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
    kind: Kind,
    preview: String,
}
fn configured_route_supported(saved: Option<&SavedProfile>) -> bool {
    saved.is_none_or(|s| s.profile.jump_profile_id.is_none())
}
impl Review {
    fn new(owner: Owner, kind: Kind) -> Self {
        Self {
            nonce: Rc::new(()),
            owner,
            kind,
            preview: kind.command_preview(),
        }
    }
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.nonce, &other.nonce)
            && self.owner == other.owner
            && self.kind == other.kind
            && self.preview == other.preview
    }
    fn matches(&self, owner: &Owner, kind: Kind) -> bool {
        self.owner == *owner
            && configured_route_supported(owner.saved.as_ref())
            && self.kind == kind
            && self.preview == kind.command_preview()
    }
}
struct Panel {
    ticket: Rc<()>,
    owner: Owner,
    scope: FocusHandle,
    kind: Kind,
    review: Option<Review>,
    notice: Option<&'static str>,
    next_profile_check: Instant,
    _leave: Subscription,
}
struct Running {
    id: u64,
    ticket: Rc<()>,
    owner: Owner,
    kind: Kind,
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

// Core error strings are already escaped. Cap their displayed UTF-8 length
// without splitting a scalar or reinterpreting the result as rich text.
#[cfg(test)]
fn safe_preview(text: &str, limit: usize) -> String {
    safe_preview_for(text, limit, Locale::SimplifiedChinese)
}
fn safe_preview_for(text: &str, limit: usize, locale: Locale) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(limit);
    match locale {
        Locale::English => format!(
            "{} [preview truncated; original {} bytes]",
            &text[..end],
            text.len()
        ),
        Locale::SimplifiedChinese => format!("{} [预览截断；原 {} 字节]", &text[..end], text.len()),
    }
}
#[cfg(test)]
fn field(text: &str) -> String {
    field_for(text, Locale::SimplifiedChinese)
}
fn field_for(text: &str, locale: Locale) -> String {
    let end = text.floor_char_boundary(text.len().min(FIELD_PREVIEW));
    let mut out = display_output(&text.as_bytes()[..end]);
    if end < text.len() {
        out.push_str(match locale {
            Locale::English => " [field truncated]",
            Locale::SimplifiedChinese => " [字段截断]",
        });
    }
    out
}
struct ResultRow {
    id: u64,
    owner: Owner,
    kind: Kind,
    status: String,
    elapsed_ms: u128,
    rows: Option<Rows>,
    stderr: String,
    page: usize,
}
impl ResultRow {
    fn page_count(&self) -> usize {
        self.rows
            .as_ref()
            .map_or(1, |r| r.len().div_ceil(ROWS_PER_PAGE).max(1))
    }
}
#[cfg(test)]
fn result_row(id: u64, owner: Owner, kind: Kind, receipt: Receipt) -> ResultRow {
    result_row_for(id, owner, kind, receipt, Locale::SimplifiedChinese)
}
fn result_row_for(
    id: u64,
    owner: Owner,
    kind: Kind,
    receipt: Receipt,
    locale: Locale,
) -> ResultRow {
    let mut result = ResultRow {
        id,
        owner,
        kind,
        status: String::new(),
        elapsed_ms: receipt.elapsed.as_millis(),
        rows: None,
        stderr: String::new(),
        page: 0,
    };
    if result.owner.generation != receipt.generation || kind != receipt.kind {
        result.status = M::DockerMismatch.text(locale).into();
        return result;
    }
    match receipt.outcome {
        Outcome::Listed { rows, stderr } => {
            let matching = matches!(
                (kind, &rows),
                (Kind::Containers, Rows::Containers(_))
                    | (Kind::Images, Rows::Images(_))
                    | (Kind::Networks, Rows::Networks(_))
            );
            if !matching {
                result.status = M::DockerTypeMismatch.text(locale).into();
                return result;
            }
            result.status = if rows.is_empty() {
                M::DockerEmpty.text(locale).into()
            } else {
                OpsText::DockerCount { rows: rows.len() }.text(locale)
            };
            result.rows = Some(rows);
            result.stderr = safe_preview_for(&stderr, ERROR_PREVIEW, locale);
        }
        Outcome::InvalidOutput { error, stderr } => {
            result.status = OpsText::DockerParseFailure {
                error: &format!("{error:?}"),
            }
            .text(locale);
            result.stderr = safe_preview_for(&stderr, ERROR_PREVIEW, locale);
        }
        Outcome::CommandFailed {
            exit_status,
            stdout: _,
            stderr,
        } => {
            result.status = OpsText::DockerCommandFailure { exit: exit_status }.text(locale);
            result.stderr = safe_preview_for(&stderr, ERROR_PREVIEW, locale);
        }
        Outcome::Rejected => result.status = M::DockerRejected.text(locale).into(),
        Outcome::Incomplete {
            reason,
            may_have_run,
        } => {
            let detail = if reason == session_core::remote_exec::IncompleteReason::OutputLimit {
                M::DockerOutputLimit.text(locale)
            } else {
                ""
            };
            result.status = OpsText::Incomplete {
                reason: &format!("{reason:?}"),
                may_have_run,
                detail,
                inventory: true,
            }
            .text(locale)
        }
    }
    result
}

#[derive(Default)]
pub(super) struct DockerUi {
    panel: Option<Panel>,
    receipt_only: Option<Rc<()>>,
    active: Option<Running>,
    receipts: Vec<ResultRow>,
    selected: Option<u64>,
    next_id: u64,
}
impl DockerUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some() || self.receipt_only.is_some()
    }
    fn push(&mut self, r: ResultRow) {
        let id = r.id;
        self.receipts.push(r);
        if self.receipts.len() > MAX_RECEIPTS {
            self.receipts.remove(0);
        }
        // Preserve an explicitly selected earlier receipt when a late old
        // task arrives. Only choose a default when none is available.
        if self
            .selected
            .is_none_or(|s| !self.receipts.iter().any(|r| r.id == s))
        {
            self.selected = Some(id);
        }
    }
}
fn kind_label(kind: Kind, locale: Locale) -> &'static str {
    match kind {
        Kind::Containers => M::DockerContainers.text(locale),
        Kind::Images => M::DockerImages.text(locale),
        Kind::Networks => M::DockerNetworks.text(locale),
    }
}
#[cfg(test)]
fn page_rows(rows: &Rows, page: usize) -> Vec<Vec<(&'static str, String)>> {
    page_rows_for(rows, page, Locale::SimplifiedChinese)
}
fn page_rows_for(rows: &Rows, page: usize, locale: Locale) -> Vec<Vec<(&'static str, String)>> {
    let start = page.saturating_mul(ROWS_PER_PAGE);
    match rows {
        Rows::Containers(v) => v
            .iter()
            .skip(start)
            .take(ROWS_PER_PAGE)
            .map(|r| {
                vec![
                    ("ID", field_for(&r.id, locale)),
                    (M::Name.text(locale), field_for(&r.name, locale)),
                    (
                        M::DockerImageField.text(locale),
                        field_for(&r.image, locale),
                    ),
                    (M::OpsStatus.text(locale), field_for(&r.state, locale)),
                    (M::DockerDetails.text(locale), field_for(&r.status, locale)),
                    (M::DockerPortsText.text(locale), field_for(&r.ports, locale)),
                    (
                        M::DockerCreated.text(locale),
                        field_for(&r.created_at, locale),
                    ),
                    (
                        M::MonitorUptime.text(locale),
                        field_for(&r.running_for, locale),
                    ),
                ]
            })
            .collect(),
        Rows::Images(v) => v
            .iter()
            .skip(start)
            .take(ROWS_PER_PAGE)
            .map(|r| {
                vec![
                    ("ID", field_for(&r.id, locale)),
                    (M::DockerRepo.text(locale), field_for(&r.repository, locale)),
                    (M::DockerTag.text(locale), field_for(&r.tag, locale)),
                    (
                        M::DockerCreated.text(locale),
                        field_for(&r.created_at, locale),
                    ),
                    (
                        M::DockerCreatedTime.text(locale),
                        field_for(&r.created_since, locale),
                    ),
                    (M::DockerSize.text(locale), field_for(&r.size, locale)),
                ]
            })
            .collect(),
        Rows::Networks(v) => v
            .iter()
            .skip(start)
            .take(ROWS_PER_PAGE)
            .map(|r| {
                vec![
                    ("ID", field_for(&r.id, locale)),
                    (M::Name.text(locale), field_for(&r.name, locale)),
                    (M::DockerDriver.text(locale), field_for(&r.driver, locale)),
                    (M::DockerScope.text(locale), field_for(&r.scope, locale)),
                ]
            })
            .collect(),
    }
}

impl Workspace {
    fn docker_surface_clear(&self, cx: &App) -> bool {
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
    fn docker_owner(&self, cx: &App) -> Option<Owner> {
        if !self.docker_surface_clear(cx) {
            return None;
        }
        let tab = self.active()?;
        let pane = self.active_pane()?;
        let ssh = pane.read(cx);
        if !ssh.quick_search_allowed() || !ssh.docker_inventory_route_supported() {
            return None;
        }
        let (generation, _, _) = ssh.multi_exec_endpoint()?;
        // Existing single-target presentation includes exact tab/pane and
        // authenticated endpoint, not friendly profile-name lookup.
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
    fn docker_profile_current(&self, owner: &Owner) -> bool {
        owner.saved.as_ref().is_none_or(|s| {
            self.profiles
                .verify_profile_selection(std::slice::from_ref(s))
                .is_ok()
        })
    }
    pub(super) fn can_open_docker_inventory(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.docker_inventory.panel_open()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.docker_surface_clear(cx)
            && (self.docker_owner(cx).is_some()
                || self.docker_inventory.active.is_some()
                || !self.docker_inventory.receipts.is_empty())
    }
    pub(super) fn open_docker_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_docker_inventory(window, cx) {
            return;
        }
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let Some(owner) = self.docker_owner(cx) else {
            self.docker_inventory.receipt_only = Some(Rc::new(()));
            cx.notify();
            return;
        };
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let leave_ticket = ticket.clone();
        let leave = cx.on_focus_out(&scope, window, move |this, _, _, cx| {
            if let Some(p) = this
                .docker_inventory
                .panel
                .as_mut()
                .filter(|p| Rc::ptr_eq(&p.ticket, &leave_ticket))
            {
                p.review = None;
                cx.notify();
            }
        });
        self.docker_inventory.panel = Some(Panel {
            ticket: ticket.clone(),
            owner,
            scope: scope.clone(),
            kind: Kind::Containers,
            review: None,
            notice: None,
            next_profile_check: Instant::now(),
            _leave: leave,
        });
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && weak.upgrade().is_some_and(|w| {
                    w.read(cx)
                        .docker_inventory
                        .panel
                        .as_ref()
                        .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                })
            {
                scope.focus(window, cx);
            }
        });
        cx.notify();
    }
    fn docker_live(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.docker_inventory.panel.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag()
                && p.scope.contains_focused(window, cx)
                && self.docker_owner(cx).as_ref() == Some(&p.owner)
        })
    }
    fn review_docker(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.active.is_some() {
            return;
        }
        let p = self.docker_inventory.panel.as_ref().unwrap();
        let review = self
            .docker_profile_current(&p.owner)
            .then(|| Review::new(p.owner.clone(), p.kind));
        let p = self.docker_inventory.panel.as_mut().unwrap();
        p.notice = review.is_none().then_some(tr(cx, M::OpsSavedChanged));
        p.review = review;
        p.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
        cx.notify();
    }
    fn start_docker(
        &mut self,
        ticket: &Rc<()>,
        expected: &Review,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.active.is_some() {
            return;
        }
        let p = self.docker_inventory.panel.as_ref().unwrap();
        if !p.review.as_ref().is_some_and(|r| r.same(expected))
            || !expected.matches(&p.owner, p.kind)
            || !self.docker_profile_current(&p.owner)
        {
            let p = self.docker_inventory.panel.as_mut().unwrap();
            p.review = None;
            p.notice = Some(tr(cx, M::OpsStaleReview));
            cx.notify();
            return;
        }
        let Some(id) = self.docker_inventory.next_id.checked_add(1) else {
            return;
        };
        let owner = p.owner.clone();
        let kind = p.kind;
        let panel_ticket = p.ticket.clone();
        let result = self
            .active_pane()
            .unwrap()
            .read(cx)
            .request_docker_inventory(owner.generation, kind);
        let p = self.docker_inventory.panel.as_mut().unwrap();
        p.review = None;
        match result {
            Ok(task) => {
                p.notice = Some(tr(cx, M::DockerSubmitted));
                self.docker_inventory.next_id = id;
                self.docker_inventory.active = Some(Running {
                    id,
                    ticket: panel_ticket,
                    owner,
                    kind,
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
    fn close_docker(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if self
            .docker_inventory
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.docker_inventory.panel = None;
            if let Some(run) = self
                .docker_inventory
                .active
                .as_mut()
                .filter(|r| Rc::ptr_eq(&r.ticket, ticket))
            {
                run.cancel();
            }
            cx.notify();
        }
    }
    pub(super) fn suspend_docker_inventory(&mut self, cx: &mut Context<Self>) {
        if self.docker_inventory.receipt_only.take().is_some() {
            cx.notify();
        }
        if let Some(ticket) = self
            .docker_inventory
            .panel
            .as_ref()
            .map(|p| p.ticket.clone())
        {
            self.close_docker(&ticket, cx);
        }
        if let Some(run) = &mut self.docker_inventory.active {
            run.cancel();
        }
    }
    pub(super) fn poll_docker_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.docker_inventory.panel_open() && self.docker_inventory.active.is_none() {
            return;
        }
        let owner = self.docker_owner(cx);
        let invalid =
            !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag();
        if (invalid || !self.docker_surface_clear(cx))
            && self.docker_inventory.receipt_only.take().is_some()
        {
            cx.notify();
        }
        if let Some(p) = self.docker_inventory.panel.as_ref() {
            let ticket = p.ticket.clone();
            if invalid || owner.as_ref() != Some(&p.owner) {
                self.close_docker(&ticket, cx);
            } else if p.review.is_some() {
                let check = Instant::now() >= p.next_profile_check;
                let profile_ok = !check || self.docker_profile_current(&p.owner);
                let focused = p.scope.contains_focused(window, cx);
                let p = self.docker_inventory.panel.as_mut().unwrap();
                if check {
                    p.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
                }
                if !profile_ok || !focused {
                    p.review = None;
                    cx.notify();
                }
            }
        }
        if let Some(run) = &mut self.docker_inventory.active
            && !run.cancelled
            && (invalid || owner.as_ref() != Some(&run.owner))
        {
            run.cancel();
            cx.notify();
        }
        if let Some(receipt) = self
            .docker_inventory
            .active
            .as_mut()
            .and_then(|r| r.task.poll())
        {
            let run = self.docker_inventory.active.take().unwrap();
            if let Some(p) = self
                .docker_inventory
                .panel
                .as_mut()
                .filter(|p| Rc::ptr_eq(&p.ticket, &run.ticket))
                && p.review.is_none()
            {
                p.notice = Some(tr(cx, M::DockerReceipt));
            }
            self.docker_inventory.push(result_row_for(
                run.id,
                run.owner,
                run.kind,
                receipt,
                i18n::active(cx).effective,
            ));
            cx.notify();
        }
    }
    fn render_docker_receipts(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(self.docker_inventory.active.as_ref().map(|run| {
                let id = run.id;
                let owner = run.owner.clone();
                let ticket = run.ticket.clone();
                div()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().child(format!(
                        "{} #{id} · {} · {}",
                        tr(cx, M::OpsTask),
                        kind_label(run.kind, i18n::active(cx).effective),
                        run.owner.label
                    )))
                    .child(
                        Button::new("docker-inventory-cancel")
                            .small()
                            .ghost()
                            .label(if run.cancelled {
                                tr(cx, M::OpsRevoking)
                            } else {
                                tr(cx, M::OpsCancelTask)
                            })
                            .disabled(run.cancelled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(r) = this.docker_inventory.active.as_mut().filter(|r| {
                                    r.id == id && r.owner == owner && Rc::ptr_eq(&r.ticket, &ticket)
                                }) {
                                    r.cancel();
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .child(div().text_xs().child(tr(cx, M::DockerRecent)))
            .children(self.docker_inventory.receipts.iter().rev().map(|r| {
                let id = r.id;
                let owner = r.owner.clone();
                Button::new(("docker-inventory-receipt", id))
                    .small()
                    .selected(self.docker_inventory.selected == Some(id))
                    .label(format!(
                        "#{id} · {}",
                        kind_label(r.kind, i18n::active(cx).effective)
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this
                            .docker_inventory
                            .receipts
                            .iter()
                            .any(|r| r.id == id && r.owner == owner)
                        {
                            this.docker_inventory.selected = Some(id);
                            cx.notify();
                        }
                    }))
            }))
            .children(
                self.docker_inventory
                    .selected
                    .and_then(|id| self.docker_inventory.receipts.iter().find(|r| r.id == id))
                    .map(|r| {
                        let id = r.id;
                        let owner = r.owner.clone();
                        let previous = owner.clone();
                        let next = owner;
                        let page = r.page;
                        let pages = r.page_count();
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_1()
                            .child(div().text_xs().child(format!(
                                "{} #{id} · {} · {}",
                                tr(cx, M::OpsReceipt),
                                kind_label(r.kind, i18n::active(cx).effective),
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
                            .children(r.rows.as_ref().map(|rows| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_xs().child(format!(
                                        "{} {}/{} · {} {}",
                                        tr(cx, M::OpsPage),
                                        page + 1,
                                        pages,
                                        tr(cx, M::OpsTotal),
                                        rows.len()
                                    )))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child(
                                                Button::new("docker-inventory-prev")
                                                    .small()
                                                    .label(tr(cx, M::PreviousPage))
                                                    .disabled(page == 0)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.change_docker_page(
                                                                id, &previous, page, false, cx,
                                                            )
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("docker-inventory-next")
                                                    .small()
                                                    .label(tr(cx, M::NextPage))
                                                    .disabled(page + 1 >= pages)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.change_docker_page(
                                                                id, &next, page, true, cx,
                                                            )
                                                        },
                                                    )),
                                            ),
                                    )
                                    .children(
                                        page_rows_for(rows, page, i18n::active(cx).effective)
                                            .into_iter()
                                            .map(|fields| {
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .border_b_1()
                                                    .border_color(cx.theme().border)
                                                    .p_1()
                                                    .children(fields.into_iter().map(
                                                        |(label, value)| {
                                                            div()
                                                                .text_xs()
                                                                .child(format!("{label}：{value}"))
                                                        },
                                                    ))
                                            }),
                                    )
                            }))
                    }),
            )
            .into_any_element()
    }
    fn change_docker_page(
        &mut self,
        id: u64,
        owner: &Owner,
        expected: usize,
        next: bool,
        cx: &mut Context<Self>,
    ) {
        if self.docker_inventory.selected != Some(id) {
            return;
        }
        let Some(r) = self
            .docker_inventory
            .receipts
            .iter_mut()
            .find(|r| r.id == id && r.owner == *owner && r.page == expected)
        else {
            return;
        };
        r.page = if next {
            r.page.saturating_add(1).min(r.page_count() - 1)
        } else {
            r.page.saturating_sub(1)
        };
        cx.notify();
    }
    pub(super) fn render_docker_inventory(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(ticket) = &self.docker_inventory.receipt_only {
            let ticket = ticket.clone();
            return Some(
                div()
                    .id("docker-inventory-receipts")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .child(div().text_sm().child(tr(cx, M::DockerHistory)))
                    .child(div().text_xs().child(tr(cx, M::DockerNoOwner)))
                    .child(self.render_docker_receipts(cx))
                    .child(
                        Button::new("docker-inventory-close-history")
                            .small()
                            .ghost()
                            .label(tr(cx, M::OpsCloseHistory))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .docker_inventory
                                    .receipt_only
                                    .as_ref()
                                    .is_some_and(|t| Rc::ptr_eq(t, &ticket))
                                {
                                    this.docker_inventory.receipt_only = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }
        let p = self.docker_inventory.panel.as_ref()?;
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let busy = self.docker_inventory.active.is_some();
        Some(
            div()
                .id("docker-inventory-panel")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .track_focus(&p.scope)
                .child(div().text_sm().child(tr(cx, M::DockerTitle)))
                .child(div().text_xs().child(p.owner.label.clone()))
                .child(div().text_xs().child(tr(cx, M::DockerPolicy)))
                .children(p.review.is_none().then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div().flex().flex_wrap().gap_1().children(
                                [Kind::Containers, Kind::Images, Kind::Networks]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(i, kind)| {
                                        let token = p.ticket.clone();
                                        Button::new(("docker-inventory-kind", i))
                                            .small()
                                            .selected(p.kind == kind)
                                            .label(kind_label(kind, i18n::active(cx).effective))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(p) = this
                                                    .docker_inventory
                                                    .panel
                                                    .as_mut()
                                                    .filter(|p| Rc::ptr_eq(&p.ticket, &token))
                                                {
                                                    p.kind = kind;
                                                    p.review = None;
                                                    p.notice = None;
                                                    cx.notify();
                                                }
                                            }))
                                    }),
                            ),
                        )
                        .child(
                            Button::new("docker-inventory-review")
                                .small()
                                .label(tr(cx, M::DockerReview))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.review_docker(&ticket, w, cx)
                                })),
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
                        .child(div().text_xs().child(format!(
                            "{} {} · {}",
                            tr(cx, M::OpsRead),
                            kind_label(r.kind, i18n::active(cx).effective),
                            tr(cx, M::OpsFixedSocket)
                        )))
                        .child(div().text_xs().child(r.preview.clone()))
                        .child(
                            Button::new("docker-inventory-start")
                                .small()
                                .primary()
                                .label(tr(cx, M::DockerConfirm))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.start_docker(&token, &expected, w, cx)
                                })),
                        )
                        .child(
                            Button::new("docker-inventory-edit")
                                .small()
                                .ghost()
                                .label(tr(cx, M::OpsReturnSelect))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(p) =
                                        this.docker_inventory.panel.as_mut().filter(|p| {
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
                .child(self.render_docker_receipts(cx))
                .child(
                    Button::new("docker-inventory-close")
                        .small()
                        .ghost()
                        .label(tr(cx, M::OpsCloseTasks))
                        .on_click(cx.listener(move |this, _, _, cx| this.close_docker(&close, cx))),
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
    #[::core::prelude::v1::test]
    fn configured_jump_rejected_without_resolving_or_retargeting_current_profile() {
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
        let direct = store.get_record("fixture-target").unwrap().clone();
        let parent = store.get_record("fixture-parent").unwrap().id.clone();
        assert!(configured_route_supported(None));
        assert!(configured_route_supported(Some(&direct)));
        let mut routed = direct.clone();
        routed.profile.jump_profile_id = Some(Box::new(parent));
        assert!(!configured_route_supported(Some(&routed)));
        let mut o = owner(1);
        o.saved = Some(routed);
        let r = Review::new(o.clone(), Kind::Images);
        assert!(!r.matches(&o, Kind::Images));
    }
    #[::core::prelude::v1::test]
    fn review_is_bound_to_exact_owner_kind_nonce_and_preview() {
        let o = owner(1);
        let review = Review::new(o.clone(), Kind::Containers);
        assert!(review.same(&review.clone()));
        assert!(review.matches(&o, Kind::Containers));
        let other = Review::new(o.clone(), Kind::Containers);
        assert!(!review.same(&other));
        assert!(!review.matches(&owner(2), Kind::Containers));
        assert!(!review.matches(&o, Kind::Images));
        let mut changed = o.clone();
        changed.generation += 1;
        assert!(!review.matches(&changed, Kind::Containers));
        let mut changed = o.clone();
        changed.files_context += 1;
        assert!(!review.matches(&changed, Kind::Containers));
        let mut changed = o.clone();
        changed.close_epoch += 1;
        assert!(!review.matches(&changed, Kind::Containers));
        let mut changed = o.clone();
        changed.members.push((EntityId::from(7), 1));
        assert!(!review.matches(&changed, Kind::Containers));
        let mut corrupt = review.clone();
        corrupt.preview = "docker rm".into();
        assert!(!corrupt.matches(&o, Kind::Containers));
        assert!(!review.same(&corrupt));
    }
    fn receipt(kind: Kind, generation: u64, outcome: Outcome) -> Receipt {
        Receipt {
            kind,
            generation,
            elapsed: Duration::from_millis(123),
            outcome,
        }
    }
    #[::core::prelude::v1::test]
    fn empty_inventory_is_not_failure_invalid_output_uncertain_or_wrong_recipient() {
        let o = owner(1);
        let row = result_row(
            1,
            o.clone(),
            Kind::Images,
            receipt(
                Kind::Images,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Images(vec![]),
                    stderr: String::new(),
                },
            ),
        );
        assert!(row.rows.as_ref().is_some_and(Rows::is_empty));
        assert!(row.status.contains("完整空清单"));
        for outcome in [
            Outcome::InvalidOutput {
                error: session_core::docker_inventory::ParseError::Malformed,
                stderr: String::new(),
            },
            Outcome::CommandFailed {
                exit_status: 1,
                stdout: "not inventory".into(),
                stderr: "permission denied".into(),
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
            let row = result_row(
                2,
                o.clone(),
                Kind::Images,
                receipt(Kind::Images, o.generation, outcome),
            );
            assert!(row.rows.is_none());
            assert!(!row.status.contains("完整空清单"));
            assert_eq!(row.elapsed_ms, 123);
        }
        let stale = result_row(
            3,
            o.clone(),
            Kind::Images,
            receipt(
                Kind::Images,
                o.generation + 1,
                Outcome::Listed {
                    rows: Rows::Images(vec![]),
                    stderr: String::new(),
                },
            ),
        );
        assert!(stale.rows.is_none());
        assert!(stale.status.contains("来源不一致"));
        let wrong = result_row(
            4,
            o.clone(),
            Kind::Images,
            receipt(
                Kind::Networks,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Networks(vec![]),
                    stderr: String::new(),
                },
            ),
        );
        assert!(wrong.rows.is_none());
        let wrong = result_row(
            5,
            o.clone(),
            Kind::Images,
            receipt(
                Kind::Images,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Containers(vec![]),
                    stderr: String::new(),
                },
            ),
        );
        assert!(wrong.rows.is_none());
    }
    #[::core::prelude::v1::test]
    fn late_receipt_never_reselects_available_history_and_page_is_bounded() {
        let mut ui = DockerUi::default();
        for id in 1..=8 {
            let o = owner(id);
            ui.push(result_row(
                id,
                o.clone(),
                Kind::Networks,
                receipt(Kind::Networks, o.generation, Outcome::Rejected),
            ));
            if id == 3 {
                ui.selected = Some(3);
            }
        }
        assert_eq!(ui.receipts.len(), MAX_RECEIPTS);
        assert_eq!(ui.selected, Some(3));
        assert_eq!(ui.receipts.last().unwrap().id, 8);
        assert_eq!(ui.receipts[0].owner.label, "fixture 3");
        assert!(ui.active.is_none() && ui.panel.is_none());
        ui.receipt_only = Some(Rc::new(()));
        assert!(ui.panel_open());
        let network = session_core::docker_inventory::Network {
            id: "0123456789ab".into(),
            name: "x\u{202e}\x1b".into(),
            driver: "bridge".into(),
            scope: "local".into(),
        };
        let rows = Rows::Networks(vec![network; ROWS_PER_PAGE + 1]);
        let a = page_rows(&rows, 0);
        assert_eq!(a.len(), ROWS_PER_PAGE);
        assert_eq!(page_rows(&rows, 1).len(), 1);
        assert!(page_rows(&rows, 2).is_empty());
        assert!(!a[0][1].1.contains('\x1b'));
        assert!(!a[0][1].1.contains('\u{202e}'));
        assert!(field(&"汉".repeat(1000)).contains("字段截断"));
        assert!(safe_preview(&"汉".repeat(2000), ERROR_PREVIEW).contains("截断"));
    }
}
