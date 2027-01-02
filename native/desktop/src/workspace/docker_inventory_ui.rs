//! Explicit inventory and bounded single-container/image operations on one reviewed
//! authenticated SSH pane. No arbitrary commands, escalation, or retry.
use super::*;
use crate::localization::{self as i18n, OpsText, UiMessage as M, tr};
use gpui_kit::component::WindowExt;
#[cfg(test)]
use session_core::docker_inventory::Container;
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    docker_inventory::{Kind, Outcome, Receipt, Rows, Task, container_ops as ops},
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
    operation: Option<Rc<OperationReview>>,
    selection_epoch: Rc<()>,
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

impl Panel {
    fn invalidate_operation(&mut self) {
        self.operation = None;
        self.selection_epoch = Rc::new(());
    }
}

/// The raw selected row is preserved independently of its escaped preview.
struct OperationReview {
    epoch: Rc<()>,
    receipt: u64,
    page: usize,
    index: usize,
    owner: Owner,
    core: ops::Review,
}
struct OperationRun {
    id: u64,
    ticket: Rc<()>,
    owner: Owner,
    row: ops::OperationRow,
    operation: ops::Operation,
    task: ops::Task,
    cancelled: bool,
}
impl OperationRun {
    fn cancel(&mut self) {
        if !self.cancelled {
            self.task.cancel();
            self.cancelled = true;
        }
    }
}
struct OperationResult {
    id: u64,
    owner: Owner,
    row: ops::OperationRow,
    operation: ops::Operation,
    receipt: ops::Receipt,
}
fn op_label(op: ops::Operation, locale: Locale) -> &'static str {
    match (op, locale) {
        (ops::Operation::NetworkInspect, Locale::English) => "Inspect network",
        (ops::Operation::NetworkInspect, Locale::SimplifiedChinese) => "查看网络详情",
        (ops::Operation::ImageInspect, Locale::English) => "Inspect image",
        (ops::Operation::ImageInspect, Locale::SimplifiedChinese) => "查看镜像详情",
        (ops::Operation::Inspect, Locale::English) => "Inspect summary",
        (ops::Operation::Inspect, Locale::SimplifiedChinese) => "查看详情摘要",
        (ops::Operation::Logs { .. }, Locale::English) => "Logs (last 120 lines)",
        (ops::Operation::Logs { .. }, Locale::SimplifiedChinese) => "日志（最近120行）",
        (ops::Operation::Start, Locale::English) => "Start",
        (ops::Operation::Start, Locale::SimplifiedChinese) => "启动",
        (ops::Operation::Stop, Locale::English) => "Stop",
        (ops::Operation::Stop, Locale::SimplifiedChinese) => "停止",
        (ops::Operation::Restart, Locale::English) => "Restart",
        (ops::Operation::Restart, Locale::SimplifiedChinese) => "重启",
        (ops::Operation::Remove, Locale::English) => "Remove",
        (ops::Operation::Remove, Locale::SimplifiedChinese) => "删除",
    }
}
fn op_text(locale: Locale, english: &'static str, chinese: &'static str) -> &'static str {
    match locale {
        Locale::English => english,
        Locale::SimplifiedChinese => chinese,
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

fn operation_receipt_text(r: &OperationResult, locale: Locale) -> (String, String, String) {
    if !r.operation.is_read_only_summary() {
        return (
            op_text(locale, "Unbound operation unavailable", "未绑定操作不可用").into(),
            String::new(),
            String::new(),
        );
    }
    if r.receipt.generation != r.owner.generation
        || r.receipt.container_id != r.row.id()
        || r.receipt.operation != r.operation
    {
        return (
            op_text(
                locale,
                "Receipt identity mismatch; verify manually",
                "回执来源不符；请手动核对",
            )
            .into(),
            String::new(),
            String::new(),
        );
    }
    if let ops::Outcome::ImageReported(summary) = &r.receipt.outcome {
        if r.operation != ops::Operation::ImageInspect
            || r.row.kind() != Kind::Images
            || summary.id != r.row.id()
        {
            return (
                op_text(
                    locale,
                    "Receipt identity mismatch; verify manually",
                    "回执来源不符；请手动核对",
                )
                .into(),
                String::new(),
                String::new(),
            );
        }
        let text = format!(
            "ID: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {} bytes",
            summary.id,
            op_text(locale, "Architecture", "架构"),
            summary.architecture,
            op_text(locale, "OS", "系统"),
            summary.os,
            op_text(locale, "Created", "创建"),
            summary.created,
            op_text(locale, "Size", "大小"),
            summary.size
        );
        return (
            op_text(
                locale,
                "Reviewed image summary returned",
                "已返回审核镜像摘要",
            )
            .into(),
            safe_preview_for(
                &session_core::network_diagnostic::display_output(text.as_bytes()),
                ERROR_PREVIEW,
                locale,
            ),
            String::new(),
        );
    }
    if let ops::Outcome::NetworkReported(summary) = &r.receipt.outcome {
        if r.operation != ops::Operation::NetworkInspect
            || r.row.kind() != Kind::Networks
            || summary.id != r.row.id()
        {
            return (
                op_text(
                    locale,
                    "Receipt identity mismatch; verify manually",
                    "回执来源不符；请手动核对",
                )
                .into(),
                String::new(),
                String::new(),
            );
        }
        let text = format!(
            "ID: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\nIPv6: {}",
            summary.id,
            op_text(locale, "Name", "名称"),
            summary.name,
            op_text(locale, "Driver", "驱动"),
            summary.driver,
            op_text(locale, "Scope", "范围"),
            summary.scope,
            op_text(locale, "Internal", "内部"),
            summary.internal,
            op_text(locale, "Attachable", "可附加"),
            summary.attachable,
            op_text(locale, "Ingress", "入口"),
            summary.ingress,
            summary.ipv6
        );
        return (
            op_text(
                locale,
                "Reviewed network summary returned",
                "已返回审核网络摘要",
            )
            .into(),
            safe_preview_for(
                &session_core::network_diagnostic::display_output(text.as_bytes()),
                ERROR_PREVIEW,
                locale,
            ),
            String::new(),
        );
    }
    if let ops::Outcome::InspectReported(summary) = &r.receipt.outcome {
        if r.operation != ops::Operation::Inspect
            || r.row.kind() != Kind::Containers
            || summary.id != r.row.id()
        {
            return (
                op_text(
                    locale,
                    "Receipt identity mismatch; verify manually",
                    "回执来源不符；请手动核对",
                )
                .into(),
                String::new(),
                String::new(),
            );
        }
        let text = format!(
            "ID: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {}\n{}: {} / {}\n{}: {}\n{}: {}\n{}: {}",
            summary.id,
            op_text(locale, "Name", "名称"),
            summary.name,
            op_text(locale, "Image ID", "镜像 ID"),
            summary.image_id,
            op_text(locale, "Status", "状态"),
            summary.status,
            op_text(locale, "Running", "运行中"),
            summary.running,
            op_text(locale, "Restart policy / retries", "重启策略／重试次数"),
            summary.restart_policy,
            summary.max_retries,
            op_text(locale, "Created", "创建"),
            summary.created,
            op_text(locale, "Started", "启动"),
            summary.started_at,
            op_text(locale, "Finished", "结束"),
            summary.finished_at,
        );
        return (
            op_text(locale, "Reviewed summary returned", "已返回审核详情摘要").into(),
            safe_preview_for(
                &session_core::network_diagnostic::display_output(text.as_bytes()),
                ERROR_PREVIEW,
                locale,
            ),
            String::new(),
        );
    }
    let (status, stdout, stderr) = match &r.receipt.outcome {
        ops::Outcome::InspectReported(_)
        | ops::Outcome::NetworkReported(_)
        | ops::Outcome::ImageReported(_) => {
            unreachable!("handled above")
        }
        ops::Outcome::InspectInvalid => (
            op_text(
                locale,
                "Invalid, incomplete or unexpected inspection data",
                "详情数据无效、不完整或非预期",
            )
            .into(),
            "",
            "",
        ),
        ops::Outcome::LogsReported { .. } | ops::Outcome::CommandReported { .. } => (
            op_text(
                locale,
                "Unexpected operation receipt; unavailable",
                "非预期操作回执；不可用",
            )
            .into(),
            "",
            "",
        ),
        ops::Outcome::Failed { exit_status, .. } => (
            format!("{} {exit_status}", op_text(locale, "Exit", "退出码")),
            "",
            "",
        ),
        ops::Outcome::Rejected => (op_text(locale, "Rejected", "已拒绝").into(), "", ""),
        ops::Outcome::Incomplete {
            reason,
            may_have_run,
        } => (
            format!(
                "{} {reason:?}; {}",
                op_text(locale, "Incomplete", "回执不完整"),
                if *may_have_run {
                    op_text(
                        locale,
                        "may have run; verify manually",
                        "可能已执行；请手动核对",
                    )
                } else {
                    op_text(
                        locale,
                        "may_have_run=false",
                        "may_have_run=false（核心回执）",
                    )
                }
            ),
            "",
            "",
        ),
    };
    (
        status,
        safe_preview_for(stdout, ERROR_PREVIEW, locale),
        safe_preview_for(stderr, ERROR_PREVIEW, locale),
    )
}

#[derive(Default)]
pub(super) struct DockerUi {
    panel: Option<Panel>,
    receipt_only: Option<Rc<()>>,
    active: Option<Running>,
    receipts: Vec<ResultRow>,
    selected: Option<u64>,
    next_id: u64,
    // Exactly one fresh successful inventory source, tied to its admitting
    // panel ticket. History stays readable but cannot execute operations.
    operation_source: Option<(Rc<()>, u64)>,
    operation_run: Option<OperationRun>,
    operation_receipts: Vec<OperationResult>,
}
impl DockerUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some() || self.receipt_only.is_some()
    }
    fn busy(&self) -> bool {
        self.active.is_some() || self.operation_run.is_some()
    }
    fn operation_row(
        &self,
        ticket: &Rc<()>,
        id: u64,
        page: usize,
        index: usize,
        owner: &Owner,
    ) -> Option<ops::OperationRow> {
        if self.selected != Some(id)
            || !self
                .operation_source
                .as_ref()
                .is_some_and(|(t, source)| Rc::ptr_eq(t, ticket) && *source == id)
            || index >= ROWS_PER_PAGE
        {
            return None;
        }
        let receipt = self
            .receipts
            .iter()
            .find(|r| r.id == id && r.page == page && &r.owner == owner)?;
        let offset = page.checked_mul(ROWS_PER_PAGE)?.checked_add(index)?;
        match (&receipt.kind, &receipt.rows) {
            (Kind::Containers, Some(Rows::Containers(rows))) => {
                let row = rows.get(offset)?;
                (rows.iter().filter(|r| r.id == row.id).count() == 1)
                    .then(|| ops::OperationRow::Container(row.clone()))
            }
            (Kind::Images, Some(Rows::Images(rows))) => {
                let row = rows.get(offset)?;
                // A repeated digest/tag alias is ambiguous. No row operation
                // even if the other alias is on a different page.
                (rows.iter().filter(|r| r.id == row.id).count() == 1)
                    .then(|| ops::OperationRow::Image(row.clone()))
            }
            (Kind::Networks, Some(Rows::Networks(rows))) => {
                let row = rows.get(offset)?;
                (rows.iter().filter(|r| r.id == row.id).count() == 1
                    && !rows.iter().any(|r| r.id != row.id && r.name == row.id))
                .then(|| ops::OperationRow::Network(row.clone()))
            }
            _ => None,
        }
    }
    fn invalidate_operation(&mut self) {
        if let Some(p) = &mut self.panel {
            p.invalidate_operation();
        }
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
                || self.docker_inventory.busy()
                || !self.docker_inventory.receipts.is_empty()
                || !self.docker_inventory.operation_receipts.is_empty())
    }
    pub(super) fn open_docker_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_docker_inventory(window, cx) {
            return;
        }
        self.invalidate_owner_transition(window);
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
                p.invalidate_operation();
                cx.notify();
            }
        });
        self.docker_inventory.panel = Some(Panel {
            ticket: ticket.clone(),
            owner,
            scope: scope.clone(),
            kind: Kind::Containers,
            review: None,
            operation: None,
            selection_epoch: Rc::new(()),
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
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.busy() {
            return;
        }
        let p = self.docker_inventory.panel.as_ref().unwrap();
        let review = self
            .docker_profile_current(&p.owner)
            .then(|| Review::new(p.owner.clone(), p.kind));
        let p = self.docker_inventory.panel.as_mut().unwrap();
        p.invalidate_operation();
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
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.busy() {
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
                self.docker_inventory.operation_source = None;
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
    fn close_docker(&mut self, ticket: &Rc<()>, window: &Window, cx: &mut Context<Self>) {
        if self
            .docker_inventory
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
        {
            self.invalidate_owner_transition(window);
            self.docker_inventory.panel = None;
            self.docker_inventory.operation_source = None;
            if let Some(run) = self
                .docker_inventory
                .operation_run
                .as_mut()
                .filter(|r| Rc::ptr_eq(&r.ticket, ticket))
            {
                run.cancel();
            }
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
    pub(super) fn suspend_docker_inventory(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.docker_inventory.receipt_only.is_some() {
            self.invalidate_owner_transition(window);
            self.docker_inventory.receipt_only = None;
            cx.notify();
        }
        if let Some(ticket) = self
            .docker_inventory
            .panel
            .as_ref()
            .map(|p| p.ticket.clone())
        {
            self.close_docker(&ticket, window, cx);
        }
        if let Some(run) = &mut self.docker_inventory.active {
            run.cancel();
        }
        if let Some(run) = &mut self.docker_inventory.operation_run {
            run.cancel();
        }
    }
    pub(super) fn poll_docker_inventory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.docker_inventory.panel_open() && !self.docker_inventory.busy() {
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
                self.close_docker(&ticket, window, cx);
            } else if p.review.is_some() || p.operation.is_some() {
                let check = Instant::now() >= p.next_profile_check;
                let profile_ok = !check || self.docker_profile_current(&p.owner);
                let focused = p.scope.contains_focused(window, cx);
                let p = self.docker_inventory.panel.as_mut().unwrap();
                if check {
                    p.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
                }
                if !profile_ok || !focused {
                    p.review = None;
                    p.invalidate_operation();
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
            let row = result_row_for(
                run.id,
                run.owner,
                run.kind,
                receipt,
                i18n::active(cx).effective,
            );
            if !run.cancelled
                && matches!(
                    &row.rows,
                    Some(Rows::Containers(_) | Rows::Images(_) | Rows::Networks(_))
                )
                && self
                    .docker_inventory
                    .panel
                    .as_ref()
                    .is_some_and(|p| Rc::ptr_eq(&p.ticket, &run.ticket) && p.owner == row.owner)
            {
                self.docker_inventory.operation_source = Some((run.ticket, run.id));
            }
            self.docker_inventory.push(row);
            self.docker_inventory.invalidate_operation();
            cx.notify();
        }
        if let Some(run) = &mut self.docker_inventory.operation_run
            && !run.cancelled
            && (invalid || owner.as_ref() != Some(&run.owner))
        {
            run.cancel();
            cx.notify();
        }
        if let Some(receipt) = self
            .docker_inventory
            .operation_run
            .as_mut()
            .and_then(|r| r.task.poll())
        {
            let run = self.docker_inventory.operation_run.take().unwrap();
            self.docker_inventory
                .operation_receipts
                .push(OperationResult {
                    id: run.id,
                    owner: run.owner,
                    row: run.row,
                    operation: run.operation,
                    receipt,
                });
            if self.docker_inventory.operation_receipts.len() > MAX_RECEIPTS {
                self.docker_inventory.operation_receipts.remove(0);
            }
            cx.notify();
        }
    }
    fn review_docker_operation(
        &mut self,
        ticket: &Rc<()>,
        expected: &OperationReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.busy() {
            return;
        }
        let p = self.docker_inventory.panel.as_ref().unwrap();
        if p.review.is_some()
            || p.operation.is_some()
            || p.kind != expected.core.row().kind()
            || !Rc::ptr_eq(&p.selection_epoch, &expected.epoch)
            || p.owner != expected.owner
            || !self.docker_profile_current(&p.owner)
        {
            return;
        }
        let Some(row) = self.docker_inventory.operation_row(
            ticket,
            expected.receipt,
            expected.page,
            expected.index,
            &expected.owner,
        ) else {
            return;
        };
        if !expected.core.matches_row(&row) {
            return;
        }
        let Ok(core) = ops::Review::new_row(&row, expected.core.operation()) else {
            return;
        };
        let p = self.docker_inventory.panel.as_mut().unwrap();
        p.invalidate_operation();
        p.operation = Some(Rc::new(OperationReview {
            epoch: p.selection_epoch.clone(),
            receipt: expected.receipt,
            page: expected.page,
            index: expected.index,
            owner: expected.owner.clone(),
            core,
        }));
        p.notice = None;
        p.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
        cx.notify();
    }
    fn confirm_docker_operation(
        &mut self,
        ticket: &Rc<()>,
        expected: &Rc<OperationReview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.docker_live(ticket, window, cx) || self.docker_inventory.busy() {
            return;
        }
        let p = self.docker_inventory.panel.as_ref().unwrap();
        if !p
            .operation
            .as_ref()
            .is_some_and(|r| Rc::ptr_eq(r, expected))
            || !Rc::ptr_eq(&p.selection_epoch, &expected.epoch)
            || p.review.is_some()
            || p.kind != expected.core.row().kind()
            || p.owner != expected.owner
            || !self.docker_profile_current(&p.owner)
        {
            return;
        }
        let Some(row) = self.docker_inventory.operation_row(
            ticket,
            expected.receipt,
            expected.page,
            expected.index,
            &expected.owner,
        ) else {
            return;
        };
        if !expected.core.matches_row(&row) {
            return;
        }
        let operation = expected.core.operation();
        let Ok(core) = ops::Review::new_row(&row, operation) else {
            return;
        };
        if core.command_preview() != expected.core.command_preview() {
            return;
        }
        let Some(id) = self.docker_inventory.next_id.checked_add(1) else {
            return;
        };
        let Some(pane) = self.active_pane() else {
            return;
        };
        let owner = p.owner.clone();
        let result = pane
            .read(cx)
            .request_docker_inventory_operation(owner.generation, core, &row);
        let p = self.docker_inventory.panel.as_mut().unwrap();
        p.invalidate_operation();
        // Require an explicit new inventory request even after admission failure.
        // No retries from the same observation, and no implicit refresh.
        self.docker_inventory.operation_source = None;
        match result {
            Ok(task) => {
                p.notice = Some(tr(cx, M::DockerSubmitted));
                self.docker_inventory.next_id = id;
                self.docker_inventory.operation_run = Some(OperationRun {
                    id,
                    ticket: ticket.clone(),
                    owner,
                    row,
                    operation,
                    task,
                    cancelled: false,
                });
            }
            Err(ops::StartError::Admission(Admission::Busy)) => {
                p.notice = Some(tr(cx, M::OpsBusyNoRetry))
            }
            Err(_) => p.notice = Some(tr(cx, M::OpsConnectionInvalid)),
        }
        cx.notify();
    }
    fn render_operation_buttons(
        &self,
        receipt: &ResultRow,
        index: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let p = self.docker_inventory.panel.as_ref()?;
        if self.docker_inventory.busy()
            || p.review.is_some()
            || p.operation.is_some()
            || p.kind != receipt.kind
            || p.owner != receipt.owner
        {
            return None;
        }
        let row = self.docker_inventory.operation_row(
            &p.ticket,
            receipt.id,
            receipt.page,
            index,
            &p.owner,
        )?;
        let locale = i18n::active(cx).effective;
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(
                    [
                        ops::Operation::NetworkInspect,
                        ops::Operation::ImageInspect,
                        ops::Operation::Inspect,
                    ]
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, operation)| {
                        let core = ops::Review::new_row(&row, operation).ok()?;
                        let expected = OperationReview {
                            epoch: p.selection_epoch.clone(),
                            receipt: receipt.id,
                            page: receipt.page,
                            index,
                            owner: p.owner.clone(),
                            core,
                        };
                        let ticket = p.ticket.clone();
                        Some(
                            Button::new(("docker-container-op", index * 3 + i))
                                .small()
                                .label(op_label(operation, locale))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.review_docker_operation(&ticket, &expected, w, cx)
                                })),
                        )
                    }),
                )
                .into_any_element(),
        )
    }
    fn render_operation_review(&self, p: &Panel, cx: &Context<Self>) -> Option<AnyElement> {
        let r = p.operation.as_ref()?.clone();
        let token = p.ticket.clone();
        let edit_token = token.clone();
        let edit_review = r.clone();
        let locale = i18n::active(cx).effective;
        let row = r.core.row();
        let operation = r.core.operation();
        Some(div().flex().flex_col().gap_1().border_1().border_color(cx.theme().border).p_1()
            .child(div().text_xs().child(format!("{} · #{} · {} · {}", r.owner.label, r.receipt, op_label(operation, locale), field_for(row.display_name(), locale))))
            .child(div().text_xs().child(format!("ID: {} · {}: {}", row.id(), if row.kind() == Kind::Images { op_text(locale, "Observed tag", "观察标签") } else if row.kind() == Kind::Networks { op_text(locale, "Observed scope", "观察范围") } else { tr(cx, M::OpsStatus) }, field_for(row.display_state(), locale))))
            .child(div().text_xs().child(r.core.command_preview()))
            .child(div().text_xs().child(if operation == ops::Operation::NetworkInspect {
                op_text(locale, "Read-only network observation. Returned full ID is checked; no refresh or retry.", "只读网络观察；校验返回的完整 ID，不自动刷新或重试。")
            } else if operation == ops::Operation::Inspect {
                op_text(locale, "Point-in-time observation of the exact container. No automatic refresh or retry.", "精确容器的单次观察，不自动刷新或重试。")
            } else if operation == ops::Operation::ImageInspect {
                op_text(locale, "Read-only image observation. Returned full digest is verified. No automatic refresh or retry.", "只读镜像观察；校验返回的完整摘要，不自动刷新或重试。")
            } else {
                op_text(locale,"Unbound operation unavailable.","未绑定操作不可用。")
            }))
            .child(div().text_xs().child(match operation {
                ops::Operation::NetworkInspect => op_text(locale, "Fixed summary only. No raw data, labels, options, IPAM or endpoints.", "仅固定字段摘要，不读取原始响应、标签、选项、IPAM 或端点。"),
                ops::Operation::ImageInspect => op_text(locale, "Fixed summary only; no config, environment, secrets, raw response or image removal.", "仅固定字段摘要；不读取配置、环境变量、秘密、原始响应，不删除镜像。"),
                ops::Operation::Inspect => op_text(locale, "Read only; fixed summary fields only. No raw response, environment, command, mounts or labels.", "只读固定字段摘要。不返回原始响应、环境变量、命令、挂载或标签。"),
                _ => op_text(locale,"Unbound operation unavailable.","未绑定操作不可用。"),
            }))
            .child(Button::new("docker-operation-confirm").small().primary()
                .label(op_text(locale, "Confirm exact inventory operation", "确认此精确库存操作"))
                .disabled(self.docker_inventory.busy())
                .on_click(cx.listener(move |this, _, w, cx| this.confirm_docker_operation(&token, &r, w, cx))))
            .child(Button::new("docker-operation-back").small().ghost().label(tr(cx, M::OpsReturnSelect))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = this.docker_inventory.panel.as_mut().filter(|p| Rc::ptr_eq(&p.ticket, &edit_token) && p.operation.as_ref().is_some_and(|r| Rc::ptr_eq(r, &edit_review))) {
                        p.invalidate_operation(); cx.notify();
                    }
                }))).into_any_element())
    }
    fn render_operation_receipts(&self, cx: &Context<Self>) -> AnyElement {
        let locale = i18n::active(cx).effective;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(self.docker_inventory.operation_run.as_ref().map(|run| {
                let id = run.id;
                let owner = run.owner.clone();
                let ticket = run.ticket.clone();
                div()
                    .flex()
                    .flex_col()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .child(div().text_xs().child(format!(
                        "{} #{id} · {} · {} · {}",
                        tr(cx, M::OpsTask),
                        owner.label,
                        op_label(run.operation, locale),
                        run.row.id()
                    )))
                    .child(
                        Button::new("docker-operation-cancel")
                            .small()
                            .ghost()
                            .label(if run.cancelled {
                                tr(cx, M::OpsRevoking)
                            } else {
                                tr(cx, M::OpsCancelTask)
                            })
                            .disabled(run.cancelled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(run) =
                                    this.docker_inventory.operation_run.as_mut().filter(|r| {
                                        r.id == id
                                            && r.owner == owner
                                            && Rc::ptr_eq(&r.ticket, &ticket)
                                    })
                                {
                                    run.cancel();
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .children(
                self.docker_inventory
                    .operation_receipts
                    .iter()
                    .rev()
                    .map(|r| {
                        let receipt = &r.receipt;
                        let (status, stdout, stderr) = operation_receipt_text(r, locale);
                        div()
                            .flex()
                            .flex_col()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_1()
                            .child(div().text_xs().child(format!(
                                "{} #{} · {} · {} · {} · {}",
                                tr(cx, M::OpsReceipt),
                                r.id,
                                r.owner.label,
                                op_label(r.operation, locale),
                                field_for(r.row.display_name(), locale),
                                r.row.id()
                            )))
                            .child(
                                div().text_xs().child(format!(
                                    "{status} · {} ms",
                                    receipt.elapsed.as_millis()
                                )),
                            )
                            .children(
                                (!stdout.is_empty())
                                    .then(|| div().text_xs().child(format!("stdout:\n{stdout}"))),
                            )
                            .children(
                                (!stderr.is_empty())
                                    .then(|| div().text_xs().child(format!("stderr:\n{stderr}"))),
                            )
                    }),
            )
            .into_any_element()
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
                            this.docker_inventory.invalidate_operation();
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
                                            .enumerate()
                                            .map(|(index, fields)| {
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
                                                    .children(
                                                        self.render_operation_buttons(r, index, cx),
                                                    )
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
        self.docker_inventory.invalidate_operation();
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
                    .child(self.render_operation_receipts(cx))
                    .child(
                        Button::new("docker-inventory-close-history")
                            .small()
                            .ghost()
                            .label(tr(cx, M::OpsCloseHistory))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .docker_inventory
                                    .receipt_only
                                    .as_ref()
                                    .is_some_and(|t| Rc::ptr_eq(t, &ticket))
                                {
                                    this.invalidate_owner_transition(window);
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
        let busy = self.docker_inventory.busy();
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
                .children((p.review.is_none() && p.operation.is_none()).then(|| {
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
                                                    p.invalidate_operation();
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
                .children(self.render_operation_review(p, cx))
                .children(p.notice.map(|not| div().text_xs().child(not)))
                .child(self.render_docker_receipts(cx))
                .child(self.render_operation_receipts(cx))
                .child(
                    Button::new("docker-inventory-close")
                        .small()
                        .ghost()
                        .label(tr(cx, M::OpsCloseTasks))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_docker(&close, window, cx)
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
    fn container_fixture(id: &str) -> Container {
        Container {
            id: id.into(),
            name: "fixture".into(),
            image: "fixture:test".into(),
            state: "running".into(),
            status: "Up".into(),
            ports: String::new(),
            created_at: "fixture".into(),
            running_for: "fixture".into(),
        }
    }

    #[::core::prelude::v1::test]
    fn operation_source_is_only_exact_current_panel_receipt_page_row_and_owner() {
        let o = owner(1);
        let ticket = Rc::new(());
        let row = container_fixture(&"a".repeat(64));
        let mut ui = DockerUi::default();
        ui.push(result_row(
            1,
            o.clone(),
            Kind::Containers,
            receipt(
                Kind::Containers,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Containers(vec![row.clone()]),
                    stderr: String::new(),
                },
            ),
        ));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.operation_source = Some((ticket.clone(), 1));
        assert!(
            ui.operation_row(&ticket, 1, 0, 0, &o)
                == Some(ops::OperationRow::Container(row.clone()))
        );
        assert!(ui.operation_row(&Rc::new(()), 1, 0, 0, &o).is_none());
        assert!(ui.operation_row(&ticket, 1, 1, 0, &o).is_none());
        assert!(ui.operation_row(&ticket, 1, 0, ROWS_PER_PAGE, &o).is_none());
        let mut changed = o.clone();
        changed.generation += 1;
        assert!(ui.operation_row(&ticket, 1, 0, 0, &changed).is_none());
        ui.selected = None;
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.selected = Some(1);
        ui.receipts[0].rows = Some(Rows::Containers(vec![row.clone(), row.clone()]));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.receipts[0].rows = Some(Rows::Containers(vec![row.clone()]));
        let review = ops::Review::new(&row, ops::Operation::Inspect).unwrap();
        let mut modified = row.clone();
        modified.status = "changed".into();
        assert!(!review.matches(&modified));
        ui.operation_source = None;
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        assert_eq!(ui.receipts.len(), 1);
    }

    #[::core::prelude::v1::test]
    fn operation_receipt_suppresses_unbound_and_distinguishes_summary_unknown_source_mismatch() {
        let o = owner(1);
        let row = container_fixture(&"b".repeat(64));
        let mut r = OperationResult {
            id: 1,
            owner: o.clone(),
            row: ops::OperationRow::Container(row.clone()),
            operation: ops::Operation::Stop,
            receipt: ops::Receipt {
                container_id: row.id.clone(),
                operation: ops::Operation::Stop,
                generation: o.generation,
                elapsed: Duration::ZERO,
                outcome: ops::Outcome::CommandReported {
                    stdout: "fixture".into(),
                    stderr: String::new(),
                },
            },
        };
        let (status, stdout, _) = operation_receipt_text(&r, Locale::English);
        assert!(status.contains("unavailable"));
        assert!(stdout.is_empty());
        r.operation = ops::Operation::Inspect;
        r.receipt.operation = ops::Operation::Inspect;
        for outcome in [
            ops::Outcome::CommandReported {
                stdout: "fixture-secret".into(),
                stderr: "fixture-secret".into(),
            },
            ops::Outcome::LogsReported {
                stdout: "fixture-secret".into(),
                stderr: "fixture-secret".into(),
            },
            ops::Outcome::Failed {
                exit_status: 1,
                stdout: "fixture-secret".into(),
                stderr: "fixture-secret".into(),
            },
        ] {
            r.receipt.outcome = outcome;
            let (status, stdout, stderr) = operation_receipt_text(&r, Locale::English);
            assert!(!status.contains("fixture-secret"));
            assert!(stdout.is_empty() && stderr.is_empty());
        }
        r.receipt.outcome = ops::Outcome::Incomplete {
            reason: session_core::remote_exec::IncompleteReason::Cancelled,
            may_have_run: true,
        };
        assert!(
            operation_receipt_text(&r, Locale::English)
                .0
                .contains("may have run")
        );
        r.receipt.generation += 1;
        let (status, stdout, stderr) = operation_receipt_text(&r, Locale::English);
        assert!(status.contains("identity mismatch"));
        assert!(stdout.is_empty() && stderr.is_empty());
    }

    #[::core::prelude::v1::test]
    fn image_operation_source_rejects_aliases_and_stale_identity() {
        use session_core::docker_inventory::Image;
        let o = owner(1);
        let ticket = Rc::new(());
        let row = Image {
            id: format!("sha256:{}", "a".repeat(64)),
            repository: "fixture".into(),
            tag: "latest".into(),
            created_at: "fixture".into(),
            created_since: "fixture".into(),
            size: "1MB".into(),
        };
        let mut ui = DockerUi::default();
        ui.push(result_row(
            1,
            o.clone(),
            Kind::Images,
            receipt(
                Kind::Images,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Images(vec![row.clone()]),
                    stderr: String::new(),
                },
            ),
        ));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.operation_source = Some((ticket.clone(), 1));
        let selected = ui.operation_row(&ticket, 1, 0, 0, &o).unwrap();
        assert!(selected == ops::OperationRow::Image(row.clone()));
        let review = ops::Review::new_row(&selected, ops::Operation::ImageInspect).unwrap();
        assert!(ui.operation_row(&Rc::new(()), 1, 0, 0, &o).is_none());
        let mut changed = row.clone();
        changed.tag = "other".into();
        assert!(!review.matches_row(&ops::OperationRow::Image(changed.clone())));
        ui.receipts[0].rows = Some(Rows::Images(vec![row, changed]));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.operation_source = None;
        assert_eq!(ui.receipts.len(), 1);
    }
    #[::core::prelude::v1::test]
    fn network_operation_source_rejects_stale_and_ambiguous_identity() {
        use session_core::docker_inventory::Network;
        let o = owner(1);
        let ticket = Rc::new(());
        let row = Network {
            id: "a".repeat(64),
            name: "fixture".into(),
            driver: "bridge".into(),
            scope: "local".into(),
        };
        let mut ui = DockerUi::default();
        ui.push(result_row(
            1,
            o.clone(),
            Kind::Networks,
            receipt(
                Kind::Networks,
                o.generation,
                Outcome::Listed {
                    rows: Rows::Networks(vec![row.clone()]),
                    stderr: String::new(),
                },
            ),
        ));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.operation_source = Some((ticket.clone(), 1));
        let selected = ui.operation_row(&ticket, 1, 0, 0, &o).unwrap();
        assert!(selected == ops::OperationRow::Network(row.clone()));
        assert!(ops::Review::new_row(&selected, ops::Operation::NetworkInspect).is_ok());
        assert!(ops::Review::new_row(&selected, ops::Operation::Remove).is_err());
        assert!(ui.operation_row(&Rc::new(()), 1, 0, 0, &o).is_none());
        let mut conflict = row.clone();
        conflict.id = "b".repeat(64);
        conflict.name = row.id.clone();
        ui.receipts[0].rows = Some(Rows::Networks(vec![row.clone(), conflict]));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
        ui.receipts[0].rows = Some(Rows::Networks(vec![row.clone(), row]));
        assert!(ui.operation_row(&ticket, 1, 0, 0, &o).is_none());
    }
}
