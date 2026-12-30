//! Explicit fixed single-target network diagnostics on one existing SSH
//! pane. Draft, task and historical receipt have separate identities.
use super::*;
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent},
};
use session_core::{
    network_diagnostic::{self, Kind, Receipt, Request, Task},
    profiles::SavedProfile,
    remote_exec::{Admission, Outcome},
};
use std::{rc::Rc, time::Instant};

const MAX_RECEIPTS: usize = 6;
const PREVIEW_BYTES: usize = 16 * 1024;
const PROFILE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Eq, PartialEq)]
struct Owner {
    tab: TabId,
    pane: EntityId,
    generation: u64,
    view: EntityId,
    members: Vec<(EntityId, usize)>,
    context: u64,
    close_epoch: u64,
    saved: Option<SavedProfile>,
    label: String,
}
#[derive(Clone, Eq, PartialEq)]
struct RawInputs {
    target: String,
    port: Option<String>,
}
#[derive(Clone)]
struct Review {
    ticket: Rc<()>,
    owner: Owner,
    request: Request,
    raw: RawInputs,
}
impl Review {
    fn matches(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.ticket, &other.ticket)
            && self.owner == other.owner
            && self.request == other.request
            && self.raw == other.raw
    }
    fn allows(&self, current: &Owner, request: &Request, raw: &RawInputs, composing: bool) -> bool {
        !composing && self.owner == *current && self.request == *request && self.raw == *raw
    }
}
struct Draft {
    ticket: Rc<()>,
    owner: Owner,
    scope: FocusHandle,
    kind: Kind,
    target: Entity<InputState>,
    port: Entity<InputState>,
    review: Option<Review>,
    notice: Option<&'static str>,
    next_profile_check: Instant,
    _subscriptions: Vec<Subscription>,
}
impl Draft {
    fn raw(&self, cx: &App) -> RawInputs {
        RawInputs {
            target: self.target.read(cx).value().to_string(),
            port: (self.kind == Kind::Tcp).then(|| self.port.read(cx).value().to_string()),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.target.read(cx).is_composing() || self.port.read(cx).is_composing()
    }
    fn current(&self, cx: &App) -> Option<Request> {
        if self.composing(cx) {
            return None;
        }
        let port = if self.kind == Kind::Tcp {
            // Strict decimal spelling, no surrounding whitespace or sign.
            let value = self.port.read(cx).value();
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(value.parse::<u16>().ok()?)
        } else {
            None
        };
        Request::new(self.kind, &self.target.read(cx).value(), port).ok()
    }
    fn invalidate(&mut self) {
        self.review = None;
    }
}
struct Running {
    id: u64,
    draft: Rc<()>,
    owner: Owner,
    request: Request,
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
struct ResultRow {
    id: u64,
    owner: Owner,
    request: Request,
    status: String,
    elapsed_ms: u128,
    stdout: String,
    stderr: String,
}
fn output_preview(bytes: &[u8]) -> String {
    let mut text = network_diagnostic::display_output(&bytes[..bytes.len().min(PREVIEW_BYTES)]);
    if bytes.len() > PREVIEW_BYTES {
        text.push_str(&format!(
            "\n[界面预览截断：原始 {} 字节，仅显示前 {PREVIEW_BYTES} 字节]",
            bytes.len()
        ));
    }
    text
}
fn receipt_result(id: u64, owner: Owner, expected: Request, receipt: Receipt) -> ResultRow {
    if receipt.generation != owner.generation || receipt.request != expected {
        return ResultRow {
            id,
            owner,
            request: expected,
            status: "回执来源不一致；结果不可采用。".into(),
            elapsed_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
        };
    }
    let (status, stdout, stderr) = match receipt.outcome {
        Outcome::Completed {
            exit_status,
            stdout,
            stderr,
        } => (
            format!("已收完整退出回执：Exit {exit_status}（不代表目标可达）"),
            output_preview(&stdout),
            output_preview(&stderr),
        ),
        Outcome::Rejected => ("远端拒绝 exec 请求。".into(), String::new(), String::new()),
        Outcome::Incomplete {
            reason,
            may_have_run,
        } => (
            format!(
                "Incomplete：{reason:?} · MayHaveRun={may_have_run}；执行结果未确认，不自动重试。"
            ),
            String::new(),
            String::new(),
        ),
    };
    ResultRow {
        id,
        owner,
        request: expected,
        status,
        elapsed_ms: receipt.observed_elapsed.as_millis(),
        stdout,
        stderr,
    }
}
#[derive(Default)]
pub(super) struct DiagnosticUi {
    draft: Option<Draft>,
    receipt_only: Option<Rc<()>>,
    active: Option<Running>,
    receipts: Vec<ResultRow>,
    next_id: u64,
}
impl DiagnosticUi {
    pub(super) fn panel_open(&self) -> bool {
        self.draft.is_some() || self.receipt_only.is_some()
    }
    fn push_receipt(&mut self, r: ResultRow) {
        self.receipts.push(r);
        if self.receipts.len() > MAX_RECEIPTS {
            self.receipts.remove(0);
        }
    }
}
fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Ping => "Ping",
        Kind::Tcp => "TCP 端口",
        Kind::Dns => "DNS",
        Kind::Trace => "路由追踪",
    }
}
fn request_label(r: &Request) -> String {
    format!(
        "{} · {}{}",
        kind_label(r.kind()),
        r.target(),
        r.port().map_or(String::new(), |p| format!(" · 端口 {p}"))
    )
}
impl Workspace {
    fn diagnostic_surface_clear(&self, cx: &App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        !(self.launcher_panel_open()
            || self.ai_ui.panel_open()
            || self.display_settings.panel_open()
            || self.vault_ui.panel_open()
            || self.closing.is_some()
            || self.close_notice.is_some()
            || self.snapshot_panel.is_some()
            || self.monitor_panel.is_some()
            || self.command_panel.is_some()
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
    fn diagnostic_owner(&self, cx: &App) -> Option<Owner> {
        if !self.diagnostic_surface_clear(cx) {
            return None;
        }
        let tab = self.active()?;
        let pane = self.active_pane()?;
        let view = match &tab.view {
            TerminalTab::One(v) => v.entity_id(),
            TerminalTab::Split(v) => v.entity_id(),
            TerminalTab::Quad(v) => v.entity_id(),
        };
        let ssh = pane.read(cx);
        if !ssh.quick_search_allowed() {
            return None;
        }
        let (generation, user, address) = ssh.multi_exec_endpoint()?;
        let slot = tab.pane_slot(
            tab.panes
                .iter()
                .position(|p| p.entity_id() == pane.entity_id())?,
        );
        let saved = ssh.saved_origin().cloned();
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
            context: self.files_context,
            close_epoch: self.close_epoch,
            label: format!(
                "标签 {} · 窗格 {} · {}@{} · 代次 {}{}",
                tab.id.0,
                ['A', 'B', 'C', 'D'][slot],
                user.escape_debug(),
                address.escape_debug(),
                generation,
                saved.as_ref().map_or(String::new(), |s| {
                    crate::workspace_profiles::profile_route_suffix(&s.profile)
                })
            ),
            saved,
        })
    }
    fn diagnostic_profile_current(&self, owner: &Owner) -> bool {
        owner.saved.as_ref().is_none_or(|s| {
            self.profiles
                .verify_profile_selection(std::slice::from_ref(s))
                .is_ok()
        })
    }
    pub(super) fn can_open_network_diagnostic(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.network_diagnostic.panel_open()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.diagnostic_surface_clear(cx)
            && (self.diagnostic_owner(cx).is_some()
                || self.network_diagnostic.active.is_some()
                || !self.network_diagnostic.receipts.is_empty())
    }
    pub(super) fn open_network_diagnostic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_network_diagnostic(window, cx) {
            return;
        }
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let Some(owner) = self.diagnostic_owner(cx) else {
            self.network_diagnostic.receipt_only = Some(Rc::new(()));
            cx.notify();
            return;
        };
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let target = cx.new(|cx| InputState::new(window, cx).placeholder("单个主机名 / IP"));
        let port = cx.new(|cx| InputState::new(window, cx).placeholder("TCP 端口"));
        let mut subscriptions = Vec::new();
        for field in [&target, &port] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change)
                    && let Some(d) = this
                        .network_diagnostic
                        .draft
                        .as_mut()
                        .filter(|d| Rc::ptr_eq(&d.ticket, &token))
                {
                    d.invalidate();
                    d.notice = None;
                    cx.notify();
                }
            }));
        }
        let token = ticket.clone();
        subscriptions.push(cx.on_focus_out(&scope, window, move |this, _, _, cx| {
            if let Some(d) = this
                .network_diagnostic
                .draft
                .as_mut()
                .filter(|d| Rc::ptr_eq(&d.ticket, &token))
            {
                d.invalidate();
                cx.notify();
            }
        }));
        self.network_diagnostic.draft = Some(Draft {
            ticket: ticket.clone(),
            owner,
            scope,
            kind: Kind::Ping,
            target: target.clone(),
            port,
            review: None,
            notice: None,
            next_profile_check: Instant::now(),
            _subscriptions: subscriptions,
        });
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if window.is_window_active()
                && weak.upgrade().is_some_and(|w| {
                    w.read(cx)
                        .network_diagnostic
                        .draft
                        .as_ref()
                        .is_some_and(|d| Rc::ptr_eq(&d.ticket, &ticket))
                })
            {
                target.read(cx).focus_handle(cx).focus(window, cx);
            }
        });
        cx.notify();
    }
    fn diagnostic_live(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.network_diagnostic.draft.as_ref().is_some_and(|d| {
            Rc::ptr_eq(&d.ticket, ticket)
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag()
                && d.scope.contains_focused(window, cx)
                && !d.composing(cx)
                && self.diagnostic_owner(cx).as_ref() == Some(&d.owner)
        })
    }
    fn review_diagnostic(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.diagnostic_live(ticket, window, cx) || self.network_diagnostic.active.is_some() {
            return;
        }
        let d = self.network_diagnostic.draft.as_ref().unwrap();
        let request = d.current(cx);
        let raw = request.as_ref().map(|_| d.raw(cx));
        let current = self.diagnostic_profile_current(&d.owner);
        let d = self.network_diagnostic.draft.as_mut().unwrap();
        d.invalidate();
        if let Some(request) = request.filter(|_| current) {
            d.review = Some(Review {
                ticket: Rc::new(()),
                owner: d.owner.clone(),
                request,
                raw: raw.expect("validated request has exact raw text"),
            });
            // The editable widgets are unmounted while the review is shown;
            // focus the parent scope so no IME can alter a hidden draft.
            d.scope.focus(window, cx);
            d.notice = None;
            d.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
        } else {
            d.notice = Some("目标或端口无效，或连接配置已修改。请重新核对当前连接。");
        }
        cx.notify();
    }
    fn start_diagnostic(
        &mut self,
        ticket: &Rc<()>,
        expected: &Review,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.diagnostic_live(ticket, window, cx) || self.network_diagnostic.active.is_some() {
            return;
        }
        let d = self.network_diagnostic.draft.as_ref().unwrap();
        if !d.review.as_ref().is_some_and(|r| r.matches(expected))
            || !d
                .current(cx)
                .is_some_and(|r| expected.allows(&d.owner, &r, &d.raw(cx), d.composing(cx)))
            || !self.diagnostic_profile_current(&d.owner)
        {
            let d = self.network_diagnostic.draft.as_mut().unwrap();
            d.invalidate();
            d.notice = Some("原审核已失效，请重新审核。");
            cx.notify();
            return;
        }
        let Some(id) = self.network_diagnostic.next_id.checked_add(1) else {
            return;
        };
        let draft = d.ticket.clone();
        let owner = d.owner.clone();
        let request = expected.request.clone();
        // One synchronous lookup of exact currently active authenticated pane;
        // never resolve by saved profile or friendly title.
        let result = self
            .active_pane()
            .unwrap()
            .read(cx)
            .request_network_diagnostic(owner.generation, request.clone());
        self.network_diagnostic.draft.as_mut().unwrap().invalidate();
        match result {
            Ok(task) => {
                self.network_diagnostic.next_id = id;
                self.network_diagnostic.active = Some(Running {
                    id,
                    draft,
                    owner,
                    request,
                    task,
                    cancelled: false,
                });
                self.network_diagnostic.draft.as_mut().unwrap().notice =
                    Some("已提交一次固定只读诊断，等待实际回执。");
            }
            Err(e) => {
                self.network_diagnostic.draft.as_mut().unwrap().notice = Some(match e {
                    Admission::Busy => "独立 exec 通道繁忙或尚未确认关闭。未排队、未重试。",
                    _ => "连接不可用或代次已变。未自动重连、未重试。",
                });
            }
        }
        cx.notify();
    }
    fn close_diagnostic(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if self
            .network_diagnostic
            .draft
            .as_ref()
            .is_some_and(|d| Rc::ptr_eq(&d.ticket, ticket))
        {
            self.network_diagnostic.draft = None;
            if let Some(run) = self
                .network_diagnostic
                .active
                .as_mut()
                .filter(|r| Rc::ptr_eq(&r.draft, ticket))
            {
                run.cancel();
            }
            cx.notify();
        }
    }
    pub(super) fn suspend_network_diagnostic(&mut self, cx: &mut Context<Self>) {
        if self.network_diagnostic.receipt_only.take().is_some() {
            cx.notify();
        }
        if let Some(ticket) = self
            .network_diagnostic
            .draft
            .as_ref()
            .map(|d| d.ticket.clone())
        {
            self.close_diagnostic(&ticket, cx);
        }
        if let Some(run) = &mut self.network_diagnostic.active {
            run.cancel();
        }
    }
    pub(super) fn poll_network_diagnostic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.network_diagnostic.panel_open() && self.network_diagnostic.active.is_none() {
            return;
        }
        let owner = self.diagnostic_owner(cx);
        let invalid_window =
            !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag();
        if (invalid_window || !self.diagnostic_surface_clear(cx))
            && self.network_diagnostic.receipt_only.take().is_some()
        {
            cx.notify();
        }
        if let Some(d) = self.network_diagnostic.draft.as_ref() {
            let ticket = d.ticket.clone();
            if invalid_window || owner.as_ref() != Some(&d.owner) {
                self.close_diagnostic(&ticket, cx);
            } else if d.review.is_some() {
                let composing = d.composing(cx);
                let focused = d.scope.contains_focused(window, cx);
                let profile_check = Instant::now() >= d.next_profile_check;
                let profile_ok = !profile_check || self.diagnostic_profile_current(&d.owner);
                let d = self.network_diagnostic.draft.as_mut().unwrap();
                if profile_check {
                    d.next_profile_check = Instant::now() + PROFILE_CHECK_INTERVAL;
                }
                if composing || !focused || !profile_ok {
                    d.invalidate();
                    cx.notify();
                }
            }
        }
        // A closed/replaced panel does not own a new run. Old result remains
        // associated with the original run until exact cancellation receipt.
        if let Some(run) = &mut self.network_diagnostic.active
            && (invalid_window || owner.as_ref() != Some(&run.owner))
            && !run.cancelled
        {
            run.cancel();
            cx.notify();
        }
        if let Some(receipt) = self
            .network_diagnostic
            .active
            .as_mut()
            .and_then(|r| r.task.poll())
        {
            let run = self.network_diagnostic.active.take().unwrap();
            if let Some(d) = self
                .network_diagnostic
                .draft
                .as_mut()
                .filter(|d| Rc::ptr_eq(&d.ticket, &run.draft))
                && d.review.is_none()
            {
                d.notice = Some("已收到所属任务回执，见下方详情。");
            }
            let row = receipt_result(run.id, run.owner, run.request, receipt);
            self.network_diagnostic.push_receipt(row);
            // Old receipt cannot clear or replace a newer draft or review.
            cx.notify();
        }
    }
    fn render_network_diagnostic_records(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(self.network_diagnostic.active.as_ref().map(|r| {
                let id = r.id;
                let ticket = r.draft.clone();
                let owner = r.owner.clone();
                div()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .child(format!("任务 #{id} · {}", r.owner.label)),
                    )
                    .child(div().text_xs().child(request_label(&r.request)))
                    .child(
                        Button::new("network-diag-cancel")
                            .small()
                            .ghost()
                            .label(if r.cancelled {
                                "正在撤销…"
                            } else {
                                "取消该任务"
                            })
                            .disabled(r.cancelled)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(run) =
                                    this.network_diagnostic.active.as_mut().filter(|run| {
                                        run.id == id
                                            && run.owner == owner
                                            && Rc::ptr_eq(&run.draft, &ticket)
                                    })
                                {
                                    run.cancel();
                                    cx.notify();
                                }
                            })),
                    )
            }))
            .child(
                div()
                    .text_xs()
                    .child("最近回执（按原任务及连接标记；退出码不代表可达）"),
            )
            .children(self.network_diagnostic.receipts.iter().rev().map(|r| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .child(
                        div()
                            .text_xs()
                            .child(format!("回执 #{} · {}", r.id, r.owner.label)),
                    )
                    .child(div().text_xs().child(request_label(&r.request)))
                    .child(
                        div()
                            .text_xs()
                            .child(format!("{} · 本机观察 {} ms", r.status, r.elapsed_ms)),
                    )
                    .children(
                        (!r.stdout.is_empty())
                            .then(|| div().text_xs().child(format!("stdout:\n{}", r.stdout))),
                    )
                    .children(
                        (!r.stderr.is_empty())
                            .then(|| div().text_xs().child(format!("stderr:\n{}", r.stderr))),
                    )
            }))
            .into_any_element()
    }
    pub(super) fn render_network_diagnostic(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if let Some(ticket) = self.network_diagnostic.receipt_only.as_ref() {
            let ticket = ticket.clone();
            return Some(
                div()
                    .id("network-diag-receipt-view")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_2()
                    .child(div().text_sm().child("网络诊断 · 历史回执"))
                    .child(
                        div()
                            .text_xs()
                            .child("当前没有可审核的已连接 SSH 窗格；仅查看原任务回执。"),
                    )
                    .child(self.render_network_diagnostic_records(cx))
                    .child(
                        Button::new("network-diag-receipt-close")
                            .small()
                            .label("关闭回执")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this
                                    .network_diagnostic
                                    .receipt_only
                                    .as_ref()
                                    .is_some_and(|t| Rc::ptr_eq(t, &ticket))
                                {
                                    this.network_diagnostic.receipt_only = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }
        let d = self.network_diagnostic.draft.as_ref()?;
        let close = d.ticket.clone();
        let review = d.ticket.clone();
        let busy = self.network_diagnostic.active.is_some();
        let can_review = d.current(cx).is_some() && !busy;
        Some(div().id("network-diagnostic-panel").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&d.scope)
            .child(div().text_sm().child("网络诊断 · 当前 SSH"))
            .child(div().text_xs().child(d.owner.label.clone()))
            .child(div().text_xs().child("仅在该已认证 SSH 连接执行。固定单目标 Linux 工具；6 秒工具超时，10 秒通道期限；不扫描、重连或重试。"))
            .children(d.review.is_none().then(||div().flex().flex_col().gap_1()
            .child(div().flex().flex_wrap().gap_1().children([Kind::Ping,Kind::Tcp,Kind::Dns,Kind::Trace].into_iter().enumerate().map(|(i,kind)|{
                let token=d.ticket.clone();
                Button::new(("network-diag-kind",i)).small().selected(d.kind==kind).label(kind_label(kind))
                    .on_click(cx.listener(move|this,_,_,cx|{
                        if let Some(d)=this.network_diagnostic.draft.as_mut().filter(|d|Rc::ptr_eq(&d.ticket,&token)){
                            d.kind=kind;d.invalidate();d.notice=None;cx.notify();
                        }
                    }))
            })))
            .child(Input::new(&d.target).small())
            .children((d.kind==Kind::Tcp).then(||Input::new(&d.port).small()))
            .child(Button::new("network-diag-review").small().label("审核本次诊断").disabled(!can_review)
                .on_click(cx.listener(move|this,_,w,cx|this.review_diagnostic(&review,w,cx))))))
            .children(d.review.as_ref().map(|r|{
                let expected=r.clone();let ticket=d.ticket.clone();let edit=d.ticket.clone();let edit_review=r.clone();
                div().flex().flex_col().gap_1().border_1().border_color(cx.theme().border).p_1()
                    .child(div().text_xs().child(r.owner.label.clone()))
                    .child(div().text_xs().child(request_label(&r.request)))
                    .child(div().text_xs().child(r.request.command_preview()))
                    .child(Button::new("network-diag-start").small().primary().label("确认执行一次").disabled(busy||d.composing(cx))
                        .on_click(cx.listener(move|this,_,w,cx|this.start_diagnostic(&ticket,&expected,w,cx))))
                    .child(Button::new("network-diag-edit").small().ghost().label("返回编辑（取消审核）")
                        .on_click(cx.listener(move|this,_,_,cx|{
                            if let Some(d)=this.network_diagnostic.draft.as_mut().filter(|d|Rc::ptr_eq(&d.ticket,&edit)&&d.review.as_ref().is_some_and(|r|r.matches(&edit_review))){
                                d.invalidate();cx.notify();
                            }
                        })))
            }))
            .children(d.notice.map(|notice|div().text_xs().child(notice)))
            .child(self.render_network_diagnostic_records(cx))
            .child(Button::new("network-diag-close").small().ghost().label("关闭面板（取消所属在途任务）")
                .on_click(cx.listener(move|this,_,_,cx|this.close_diagnostic(&close,cx))))
            .into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn exact_review_does_not_follow_same_profile_other_pane_or_changed_input() {
        let owner = Owner {
            tab: TabId(1),
            pane: EntityId::from(2),
            generation: 4,
            view: EntityId::from(3),
            members: vec![(EntityId::from(2), 0)],
            context: 7,
            close_epoch: 9,
            saved: None,
            label: "fixture".into(),
        };
        let request = Request::new(Kind::Tcp, "example.com", Some(443)).unwrap();
        let review = Review {
            ticket: Rc::new(()),
            owner: owner.clone(),
            request: request.clone(),
            raw: RawInputs {
                target: "example.com".into(),
                port: Some("443".into()),
            },
        };
        assert!(review.matches(&review.clone()));
        assert!(review.allows(&owner, &request, &review.raw, false));
        let mut other = review.clone();
        other.ticket = Rc::new(());
        assert!(!review.matches(&other));
        let mut changed = owner.clone();
        changed.pane = EntityId::from(5);
        assert!(!review.allows(&changed, &request, &review.raw, false));
        let mut changed = owner.clone();
        changed.generation += 1;
        assert!(!review.allows(&changed, &request, &review.raw, false));
        let mut changed = owner.clone();
        changed.context += 1;
        assert!(!review.allows(&changed, &request, &review.raw, false));
        let mut changed = owner.clone();
        changed.close_epoch += 1;
        assert!(!review.allows(&changed, &request, &review.raw, false));
        let mut changed = owner.clone();
        changed.members.push((EntityId::from(6), 1));
        assert!(!review.allows(&changed, &request, &review.raw, false));
        assert!(!review.allows(
            &owner,
            &Request::new(Kind::Tcp, "example.com", Some(80)).unwrap(),
            &review.raw,
            false
        ));
        assert!(!review.allows(
            &owner,
            &Request::new(Kind::Tcp, "elsewhere.example", Some(443)).unwrap(),
            &review.raw,
            false
        ));
        assert!(!review.allows(&owner, &request, &review.raw, true));
        let normalized_same = RawInputs {
            target: "Example.COM".into(),
            port: Some("0443".into()),
        };
        assert!(!review.allows(&owner, &request, &normalized_same, false));
    }
    #[::core::prelude::v1::test]
    fn bounded_history_keeps_original_task_and_owner_without_active_connection() {
        let mut ui = DiagnosticUi::default();
        let request = Request::new(Kind::Dns, "fixture.example", None).unwrap();
        for id in 1..=8 {
            let owner = Owner {
                tab: TabId(id),
                pane: EntityId::from(id),
                generation: id + 10,
                view: EntityId::from(id),
                members: vec![(EntityId::from(id), 0)],
                context: id,
                close_epoch: 0,
                saved: None,
                label: format!("owner {id}"),
            };
            let receipt = Receipt {
                request: request.clone(),
                generation: id + 10,
                observed_elapsed: Duration::ZERO,
                outcome: Outcome::Rejected,
            };
            ui.push_receipt(receipt_result(id, owner, request.clone(), receipt));
        }
        assert_eq!(ui.receipts.len(), MAX_RECEIPTS);
        assert_eq!(ui.receipts[0].id, 3);
        assert_eq!(ui.receipts.last().unwrap().owner.label, "owner 8");
        assert!(ui.active.is_none() && ui.draft.is_none() && !ui.panel_open());
        ui.receipt_only = Some(Rc::new(()));
        assert!(ui.panel_open() && ui.active.is_none() && ui.draft.is_none());
    }
    #[::core::prelude::v1::test]
    fn receipt_keeps_exact_old_owner_and_typed_uncertainty() {
        let owner = Owner {
            tab: TabId(1),
            pane: EntityId::from(2),
            generation: 4,
            view: EntityId::from(3),
            members: vec![(EntityId::from(2), 0)],
            context: 7,
            close_epoch: 9,
            saved: None,
            label: "fixture A".into(),
        };
        let request = Request::new(Kind::Ping, "example.com", None).unwrap();
        let row = receipt_result(
            3,
            owner.clone(),
            request.clone(),
            Receipt {
                request: request.clone(),
                generation: 4,
                observed_elapsed: Duration::from_millis(25),
                outcome: Outcome::Incomplete {
                    reason: session_core::remote_exec::IncompleteReason::Cancelled,
                    may_have_run: true,
                },
            },
        );
        assert!(row.owner == owner);
        assert_eq!(row.id, 3);
        assert_eq!(row.elapsed_ms, 25);
        assert!(row.status.contains("MayHaveRun=true"));
        assert!(row.status.contains("Cancelled"));
        let row = receipt_result(
            4,
            owner.clone(),
            request.clone(),
            Receipt {
                request: request.clone(),
                generation: 5,
                observed_elapsed: Duration::ZERO,
                outcome: Outcome::Completed {
                    exit_status: 0,
                    stdout: b"forged".to_vec(),
                    stderr: vec![],
                },
            },
        );
        assert!(row.status.contains("来源不一致"));
        assert!(row.stdout.is_empty());
        let row = receipt_result(
            5,
            owner,
            request.clone(),
            Receipt {
                request,
                generation: 4,
                observed_elapsed: Duration::ZERO,
                outcome: Outcome::Completed {
                    exit_status: 0,
                    stdout: b"x\x1b]52;\r\n".to_vec(),
                    stderr: vec![b'x'; PREVIEW_BYTES + 1],
                },
            },
        );
        assert!(row.status.contains("不代表目标可达"));
        assert!(!row.stdout.contains('\x1b'));
        assert!(row.stderr.contains("截断"));
    }
}
