//! Explicit, one-shot AI request. Workspace-local drafts, review, credential
//! and result are different lifetimes. No terminal capture/command execution.
use super::*;
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent, Textarea, TextareaState},
};
use session_core::{
    ai_http::{ApiKey, StreamOutcome},
    ai_protocol::{ApiFormat, ContextBlock, PreparedRequest, Provider},
    ai_worker::{AiWorker, Outcome, Snapshot, TaskId},
};
use std::rc::Rc;

const PAGE_BYTES: usize = 8192;

#[derive(Clone, Eq, PartialEq)]
struct Raw {
    format: ApiFormat,
    endpoint: String,
    model: String,
    question: String,
    context: String,
}
impl Raw {
    fn prepare(&self) -> Option<PreparedRequest> {
        let provider = Provider::new(self.format, &self.endpoint, &self.model).ok()?;
        let contexts = if self.context.is_empty() {
            vec![]
        } else {
            vec![ContextBlock::new("手工输入的上下文".into(), self.context.clone()).ok()?]
        };
        PreparedRequest::prepare(provider, vec![], self.question.clone(), contexts, true).ok()
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}
#[derive(Clone, Copy, Eq, PartialEq)]
enum AuthChoice {
    NoAuth,
    Key,
}
struct Review {
    ticket: Rc<()>,
    owner: Owner,
    raw: Raw,
    request: PreparedRequest,
    preview: Entity<TextareaState>,
    auth: Option<AuthChoice>,
    key: Option<Entity<InputState>>,
}
impl Review {
    fn matches(&self, ticket: &Rc<()>, owner: Owner, raw: &Raw, composing: bool) -> bool {
        review_identity_matches(
            &self.ticket,
            ticket,
            self.owner,
            owner,
            &self.raw,
            raw,
            composing,
        )
    }
}
fn review_identity_matches(
    expected_ticket: &Rc<()>,
    ticket: &Rc<()>,
    expected_owner: Owner,
    owner: Owner,
    expected_raw: &Raw,
    raw: &Raw,
    composing: bool,
) -> bool {
    !composing
        && Rc::ptr_eq(expected_ticket, ticket)
        && expected_owner == owner
        && expected_raw == raw
}
struct Panel {
    ticket: Rc<()>,
    epoch: u64,
    scope: FocusHandle,
    format: ApiFormat,
    endpoint: Entity<InputState>,
    model: Entity<InputState>,
    question: Entity<TextareaState>,
    context: Entity<TextareaState>,
    review: Option<Review>,
    notice: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}
impl Panel {
    fn raw(&self, cx: &App) -> Raw {
        Raw {
            format: self.format,
            endpoint: self.endpoint.read(cx).value().to_string(),
            model: self.model.read(cx).value().to_string(),
            question: self.question.read(cx).value().to_string(),
            context: self.context.read(cx).value().to_string(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.endpoint.read(cx).is_composing()
            || self.model.read(cx).is_composing()
            || self.question.read(cx).is_composing()
            || self.context.read(cx).is_composing()
            || self
                .review
                .as_ref()
                .and_then(|r| r.key.as_ref())
                .is_some_and(|k| k.read(cx).is_composing())
    }
}
struct Run {
    panel: Rc<()>,
    task: TaskId,
    endpoint: String,
    model: String,
    result: Option<Snapshot>,
    cancelling: bool,
    // None follows newest bytes; user can explicitly browse older pages.
    page: Option<usize>,
}
#[derive(Default)]
pub(super) struct AiUi {
    panel: Option<Panel>,
    worker: AiWorker,
    run: Option<Run>,
    epoch: u64,
}
impl AiUi {
    pub(super) fn panel_open(&self) -> bool {
        self.panel.is_some()
    }
}
fn visible_text(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        if (c.is_control() && !matches!(c, '\n' | '\t'))
            || matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        {
            result.extend(c.escape_unicode());
        } else {
            result.push(c);
        }
    }
    result
}
fn pages(s: &str) -> usize {
    s.len().div_ceil(PAGE_BYTES).max(1)
}
fn output_page(s: &str, page: usize) -> &str {
    let page = page.min(pages(s) - 1);
    let boundary = |raw: usize| {
        let mut i = raw.min(s.len());
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    &s[boundary(page * PAGE_BYTES)..boundary((page + 1) * PAGE_BYTES)]
}
fn status(outcome: Outcome) -> String {
    match outcome {
        Outcome::RuntimeUnavailableBeforeDispatch => "后台运行时无法启动；未派发。".into(),
        Outcome::WorkerStoppedPotentiallySent => "后台任务异常中止；可能已发送，结果未知。".into(),
        Outcome::OutputLimitPotentiallySent => "输出达到保护上限；可能已发送，结果不完整。".into(),
        Outcome::Stream(o) => match o {
            StreamOutcome::Completed => "已收到协议完成标记。内容仅供参考，无命令执行。".into(),
            StreamOutcome::CancelledBeforeDispatch => "已取消；未派发。".into(),
            StreamOutcome::CancelledPotentiallySent => {
                "已取消；请求可能已发送，保留部分输出。".into()
            }
            StreamOutcome::TimedOutPotentiallySent => "超时；请求可能已发送，结果不完整。".into(),
            StreamOutcome::TransportFailurePotentiallySent => {
                "连接/传输失败；请求可能已发送。".into()
            }
            StreamOutcome::TlsSetupFailed => "本机 TLS 信任初始化失败；未发送 HTTP 请求。".into(),
            StreamOutcome::InvalidRequest => "请求无效；未发送 HTTP 请求。".into(),
            StreamOutcome::HttpStatus(code) => {
                format!("HTTP {code}；服务端已返回状态，不读取错误正文。")
            }
            StreamOutcome::InvalidResponse => {
                "响应类型无效；请求可能已发送，不显示错误正文。".into()
            }
            StreamOutcome::Protocol(e) => format!("响应协议失败/不完整：{e:?}；请求可能已发送。"),
        },
    }
}
impl Workspace {
    fn ai_owner(&self, cx: &App) -> Owner {
        Owner {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        }
    }
    fn ai_surface_clear(&self, cx: &App) -> bool {
        !(self.launcher_panel_open()
            || self.vault_ui.panel_open()
            || self.display_settings.panel_open()
            || self.show_files
            || self.closing.is_some()
            || self.close_notice.is_some()
            || self.monitor_panel.is_some()
            || self.snapshot_panel.is_some()
            || self.command_panel.is_some()
            || self.network_diagnostic.panel_open()
            || self.docker_inventory.panel_open()
            || self.scheduled_inventory.panel_open()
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
            || self.profiles.search_composing(cx)
            || self
                .active_pane()
                .is_some_and(|p| !p.read(cx).quick_search_allowed()))
    }
    pub(super) fn can_open_ai(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.ai_ui.panel_open()
            && self.ai_surface_clear(cx)
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
    }
    pub(super) fn open_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_ai(window, cx) {
            return;
        }
        let Some(epoch) = self.ai_ui.epoch.checked_add(1) else {
            return;
        };
        self.ai_ui.epoch = epoch;
        self.profiles.invalidate_organizer_drag();
        self.cancel_pending_jump_reviews(cx);
        let ticket = Rc::new(());
        let scope = cx.focus_handle();
        let endpoint = cx
            .new(|cx| InputState::new(window, cx).placeholder("HTTPS API endpoint / 数值回环HTTP"));
        let model = cx.new(|cx| InputState::new(window, cx).placeholder("模型名称"));
        let question = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder("手工输入本次问题")
        });
        let context = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder("可选：手工粘贴本次上下文")
        });
        let mut subscriptions = Vec::new();
        for field in [&endpoint, &model] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe_in(
                field,
                window,
                move |this, _, e: &InputEvent, w, cx| {
                    if matches!(e, InputEvent::Change) && this.ai_panel_matches(&token) {
                        this.invalidate_ai_review(w, cx);
                    }
                },
            ));
        }
        for field in [&question, &context] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe_in(
                field,
                window,
                move |this, _, e: &InputEvent, w, cx| {
                    if matches!(e, InputEvent::Change) && this.ai_panel_matches(&token) {
                        this.invalidate_ai_review(w, cx);
                    }
                },
            ));
        }
        let token = ticket.clone();
        subscriptions.push(cx.on_focus_out(&scope, window, move |this, _, w, cx| {
            if this.ai_panel_matches(&token) {
                this.invalidate_ai_review(w, cx);
            }
        }));
        self.ai_ui.panel = Some(Panel {
            ticket: ticket.clone(),
            epoch,
            scope: scope.clone(),
            format: ApiFormat::OpenaiCompatible,
            endpoint,
            model,
            question,
            context,
            review: None,
            notice: None,
            _subscriptions: subscriptions,
        });
        let weak = cx.weak_entity();
        window.defer(cx, move |w, cx| {
            if w.is_window_active()
                && weak
                    .upgrade()
                    .is_some_and(|v| v.read(cx).ai_panel_matches(&ticket))
            {
                scope.focus(w, cx);
            }
        });
        cx.notify();
    }
    fn ai_panel_matches(&self, ticket: &Rc<()>) -> bool {
        self.ai_ui
            .panel
            .as_ref()
            .is_some_and(|p| Rc::ptr_eq(&p.ticket, ticket))
    }
    fn ai_live(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.ai_ui.panel.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, ticket)
                && p.scope.contains_focused(window, cx)
                && !p.composing(cx)
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag()
                && self.ai_surface_clear(cx)
        })
    }
    pub(super) fn invalidate_ai_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.ai_ui.panel.as_mut()
            && let Some(review) = p.review.take()
        {
            if let Some(key) = review.key {
                key.update(cx, |i, cx| i.set_value("", window, cx));
            }
            p.notice = Some("审核失效；一次性密钥已清空，需重新审核。");
            cx.notify();
        }
    }
    fn ai_review(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ai_live(ticket, window, cx)
            || self.ai_ui.worker.task().is_some()
            || self.ai_ui.panel.as_ref().is_none_or(|p| p.review.is_some())
        {
            return;
        }
        let owner = self.ai_owner(cx);
        let Some(p) = self.ai_ui.panel.as_mut() else {
            return;
        };
        let raw = p.raw(cx);
        let Some(request) = raw.prepare() else {
            p.notice = Some("配置/问题/上下文不合法或超限；未派发。");
            cx.notify();
            return;
        };
        p.scope.focus(window, cx);
        let preview = cx.new(|cx| TextareaState::new(window, cx).rows(8));
        let body = std::str::from_utf8(request.body()).expect("JSON is UTF-8");
        preview.update(cx, |i, cx| i.set_value(visible_text(body), window, cx));
        p.review = Some(Review {
            ticket: Rc::new(()),
            owner,
            raw,
            request,
            preview,
            auth: None,
            key: None,
        });
        p.notice = Some("请核对完整目标与JSON正文，然后选择认证方式。");
        cx.notify();
    }
    fn ai_review_matches(&self, panel: &Rc<()>, review: &Rc<()>) -> bool {
        self.ai_ui.panel.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, panel)
                && p.review
                    .as_ref()
                    .is_some_and(|r| Rc::ptr_eq(&r.ticket, review))
        })
    }
    fn ai_review_live(
        &self,
        panel: &Rc<()>,
        review: &Rc<()>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.ai_live(panel, window, cx)
            && self.ai_ui.worker.task().is_none()
            && self.ai_ui.panel.as_ref().is_some_and(|p| {
                p.review.as_ref().is_some_and(|r| {
                    r.matches(review, self.ai_owner(cx), &p.raw(cx), p.composing(cx))
                })
            })
    }
    fn ai_auth(
        &mut self,
        panel: &Rc<()>,
        review: &Rc<()>,
        choice: AuthChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_review_matches(panel, review) {
            return;
        }
        if !self.ai_review_live(panel, review, window, cx) {
            self.invalidate_ai_review(window, cx);
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        p.scope.focus(window, cx);
        let r = p.review.as_mut().unwrap();
        if let Some(key) = r.key.take() {
            key.update(cx, |i, cx| i.set_value("", window, cx));
        }
        // Rotate the review action ticket when auth changes, so a stale
        // confirm button cannot send under a different auth selection.
        r.ticket = Rc::new(());
        r.auth = Some(choice);
        r.key = (choice == AuthChoice::Key).then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .context_menu(false)
                    .placeholder("本次 API Key")
            })
        });
        cx.notify();
    }
    fn ai_send(
        &mut self,
        panel: &Rc<()>,
        review: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_review_matches(panel, review) {
            return;
        }
        if !self.ai_review_live(panel, review, window, cx) {
            self.invalidate_ai_review(window, cx);
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        p.scope.focus(window, cx);
        let r = p.review.take().unwrap();
        // Move-only key is constructed solely here, after final review match.
        let auth = match r.auth {
            Some(AuthChoice::NoAuth) => Some(None),
            Some(AuthChoice::Key) => r
                .key
                .as_ref()
                .and_then(|k| ApiKey::new(k.read(cx).text().to_string()))
                .map(Some),
            None => None,
        };
        if let Some(key) = r.key {
            key.update(cx, |i, cx| i.set_value("", window, cx));
        }
        let Some(key) = auth else {
            p.notice = Some("请选择有效一次性认证；未派发，需重新审核。");
            cx.notify();
            return;
        };
        let endpoint = r.request.provider().endpoint().to_owned();
        let model = r.request.provider().model().to_owned();
        match self.ai_ui.worker.start(p.epoch, r.request, key) {
            Ok(task) => {
                self.ai_ui.run = Some(Run {
                    panel: p.ticket.clone(),
                    task,
                    endpoint,
                    model,
                    result: None,
                    cancelling: false,
                    page: None,
                });
                p.notice = Some("已派发单次后台任务。不会重试或向终端发送任何内容。");
            }
            Err(_) => p.notice = Some("后台任务未被接纳；未派发，请重新审核。"),
        }
        cx.notify();
    }
    pub(super) fn poll_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.ai_ui.panel.as_ref()
            && let Some(r) = p.review.as_ref()
            && (!window.is_window_active()
                || !p.scope.contains_focused(window, cx)
                || window.has_active_dialog(cx)
                || cx.has_active_drag()
                || !self.ai_surface_clear(cx)
                || !r.matches(&r.ticket, self.ai_owner(cx), &p.raw(cx), p.composing(cx)))
        {
            self.invalidate_ai_review(window, cx);
        }
        if let Some(run) = self.ai_ui.run.as_mut()
            && let Some(s) = self
                .ai_ui
                .worker
                .poll(run.task, run.result.as_ref().map(|s| s.revision))
        {
            run.result = Some(s);
            cx.notify();
        }
    }
    fn ai_cancel(&mut self, panel: &Rc<()>, task: TaskId, cx: &mut Context<Self>) {
        if self.ai_panel_matches(panel)
            && let Some(r) = self.ai_ui.run.as_mut()
            && Rc::ptr_eq(&r.panel, panel)
            && r.task == task
            && !r.cancelling
            && r.result.as_ref().is_none_or(|s| s.outcome.is_none())
            && self.ai_ui.worker.cancel(task)
        {
            r.cancelling = true;
            cx.notify();
        }
    }
    fn ai_clear(&mut self, panel: &Rc<()>, task: TaskId, cx: &mut Context<Self>) {
        if self.ai_panel_matches(panel)
            && self.ai_ui.run.as_ref().is_some_and(|r| {
                r.task == task
                    && Rc::ptr_eq(&r.panel, panel)
                    && r.result.as_ref().is_some_and(|s| s.outcome.is_some())
            })
            && self.ai_ui.worker.clear(task)
        {
            self.ai_ui.run = None;
            if let Some(p) = self.ai_ui.panel.as_mut() {
                p.notice = Some("已明确清除本次结果；重新发送需重新审核。");
            }
            cx.notify();
        }
    }
    fn ai_close(&mut self, ticket: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if self.ai_panel_matches(ticket) && self.ai_ui.worker.task().is_none() {
            self.invalidate_ai_review(w, cx);
            self.ai_ui.panel = None;
            cx.notify();
        }
    }
    pub(super) fn guard_ai_close(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        self.invalidate_ai_review(w, cx);
        if self.ai_ui.worker.task().is_some() {
            if let Some(p) = self.ai_ui.panel.as_mut() {
                p.notice = Some("请取消或等待当前任务，并明确清除回执后关闭窗口。");
            }
            cx.notify();
            false
        } else {
            true
        }
    }
    fn render_ai_run(&self, r: &Run, cx: &Context<Self>) -> AnyElement {
        let panel = r.panel.clone();
        let task = r.task;
        let clear = panel.clone();
        let cancel = panel.clone();
        let current = r.result.as_ref();
        let text = current.map_or("", |s| s.output.as_str());
        let count = pages(text);
        let page = r.page.unwrap_or(count - 1).min(count - 1);
        let done = current.is_some_and(|s| s.outcome.is_some());
        let mut row =
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_xs().child(format!(
                    "任务 {} · {} · {}",
                    task.id,
                    visible_text(&r.endpoint),
                    visible_text(&r.model)
                )))
                .child(
                    div().text_xs().child(
                        current
                            .and_then(|s| s.outcome)
                            .map(status)
                            .unwrap_or_else(|| {
                                if r.cancelling {
                                    "取消请求中；等待真实回执。".into()
                                } else {
                                    "正在等待或接收服务端输出…".into()
                                }
                            }),
                    ),
                )
                .child(div().text_xs().child(format!(
                    "输出原始 {} 字节 · 页 {}/{}{}",
                    text.len(),
                    page + 1,
                    count,
                    if r.page.is_none() {
                        " · 跟随最新"
                    } else {
                        ""
                    }
                )))
                .child(div().text_xs().child(visible_text(output_page(text, page))))
                .child(
                    div().flex().gap_1().flex_wrap().children(
                        [
                            (Some(page.saturating_sub(1)), "上一页", page == 0),
                            (Some((page + 1).min(count - 1)), "下一页", page + 1 >= count),
                            (None, "最新", r.page.is_none()),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, (target, label, disabled))| {
                            let panel = panel.clone();
                            Button::new(("ai-output-page", i))
                                .small()
                                .label(label)
                                .disabled(disabled)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.ai_panel_matches(&panel)
                                        && let Some(run) = this.ai_ui.run.as_mut()
                                        && run.task == task
                                        && Rc::ptr_eq(&run.panel, &panel)
                                    {
                                        run.page = target;
                                        cx.notify();
                                    }
                                }))
                        }),
                    ),
                );
        if done {
            row = row.child(
                Button::new("ai-clear-result")
                    .small()
                    .label("明确清除本次结果")
                    .on_click(cx.listener(move |this, _, _, cx| this.ai_clear(&clear, task, cx))),
            );
        } else {
            row = row.child(
                Button::new("ai-cancel-task")
                    .small()
                    .label("取消本次请求")
                    .disabled(r.cancelling)
                    .on_click(cx.listener(move |this, _, _, cx| this.ai_cancel(&cancel, task, cx))),
            );
        }
        row.into_any_element()
    }
    pub(super) fn render_ai(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.ai_ui.panel.as_ref()?;
        let busy = self.ai_ui.worker.task().is_some();
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let mut d=div().id("native-ai-panel").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("AI 助手 · 单次请求"))
            .child(div().text_xs().child("仅发送明确审核的手工问题/上下文。不会读取终端、聊天历史或执行命令；不保存密钥、聊天或服务配置。"))
            .children(p.notice.map(|s|div().text_xs().child(s)));
        if let Some(run) = self.ai_ui.run.as_ref() {
            d = d.child(self.render_ai_run(run, cx));
        } else if let Some(r) = p.review.as_ref() {
            let cancel = ticket.clone();
            let review_cancel = r.ticket.clone();
            let send = ticket.clone();
            let review = r.ticket.clone();
            d = d
                .child(div().text_xs().child(format!(
                    "将向这个精确地址 POST：\n{}",
                    r.request.provider().endpoint()
                )))
                .child(div().text_xs().child(format!(
                    "模型：{} · 正文 {} 字节。完整JSON如下（控制/双向字符可见转义）。",
                    visible_text(r.request.provider().model()),
                    r.request.body().len()
                )))
                .child(Textarea::new(&r.preview).readonly(true))
                .child(div().text_xs().child(
                    if r.request.provider().endpoint().starts_with("http://") {
                        "注意：数值回环 HTTP 为明文，只有信任本机服务时才继续。"
                    } else {
                        "HTTPS 使用本机根信任和主机名验证；服务端会收到以下正文。"
                    },
                ))
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [AuthChoice::NoAuth, AuthChoice::Key]
                            .into_iter()
                            .enumerate()
                            .map(|(i, choice)| {
                                let t = ticket.clone();
                                let rev = r.ticket.clone();
                                Button::new(("ai-auth-mode", i))
                                    .small()
                                    .label(if choice == AuthChoice::NoAuth {
                                        "明确无认证"
                                    } else {
                                        "单次 API Key"
                                    })
                                    .selected(r.auth == Some(choice))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.ai_auth(&t, &rev, choice, w, cx)
                                    }))
                            }),
                    ),
                )
                .children(r.key.as_ref().map(Input::new))
                .child(
                    Button::new("ai-confirm-send")
                        .small()
                        .primary()
                        .label("确认并单次发送")
                        .disabled(r.auth.is_none())
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.ai_send(&send, &review, w, cx)),
                        ),
                )
                .child(
                    Button::new("ai-cancel-review")
                        .small()
                        .label("撤销审核 / 修改草稿")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.ai_review_matches(&cancel, &review_cancel) {
                                this.invalidate_ai_review(w, cx);
                            }
                        })),
                );
        } else {
            let review = ticket.clone();
            d = d
                .child(
                    div().flex().flex_wrap().gap_1().children(
                        [ApiFormat::OpenaiCompatible, ApiFormat::Anthropic]
                            .into_iter()
                            .enumerate()
                            .map(|(i, format)| {
                                let t = ticket.clone();
                                Button::new(("ai-format", i))
                                    .small()
                                    .label(if format == ApiFormat::OpenaiCompatible {
                                        "OpenAI 兼容"
                                    } else {
                                        "Anthropic"
                                    })
                                    .selected(format == p.format)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.ai_live(&t, w, cx)
                                            && this.ai_ui.worker.task().is_none()
                                            && this
                                                .ai_ui
                                                .panel
                                                .as_ref()
                                                .is_some_and(|p| p.review.is_none())
                                            && let Some(p) = this.ai_ui.panel.as_mut()
                                        {
                                            p.format = format;
                                            p.notice = None;
                                            cx.notify();
                                        }
                                    }))
                            }),
                    ),
                )
                .child(Input::new(&p.endpoint))
                .child(Input::new(&p.model))
                .child(Textarea::new(&p.question))
                .child(Textarea::new(&p.context))
                .child(
                    Button::new("ai-review")
                        .small()
                        .primary()
                        .label("审核将外发的完整正文")
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.ai_review(&review, w, cx)),
                        ),
                );
        }
        Some(
            d.child(
                Button::new("ai-close")
                    .small()
                    .ghost()
                    .label("关闭并丢弃草稿")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, w, cx| this.ai_close(&close, w, cx))),
            )
            .into_any_element(),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn reviewed_body_contains_manual_text_only_and_canonical_endpoint() {
        let raw = Raw {
            format: ApiFormat::OpenaiCompatible,
            endpoint: "http://127.0.0.1:8123/v1".into(),
            model: "fixture".into(),
            question: "问题一次".into(),
            context: "手工上下文".into(),
        };
        let request = raw.prepare().unwrap();
        assert_eq!(
            request.provider().endpoint(),
            "http://127.0.0.1:8123/v1/chat/completions"
        );
        let wire = std::str::from_utf8(request.body()).unwrap();
        assert!(
            wire.contains("问题一次")
                && wire.contains("手工上下文")
                && !wire.contains("fixture-key")
        );
        let mut changed = raw.clone();
        changed.question = "其他问题".into();
        assert_ne!(changed.prepare().unwrap().body(), request.body());
    }
    #[::core::prelude::v1::test]
    fn paged_plain_output_keeps_unicode_and_exposes_control_characters() {
        let s = format!("{}雪{}", "a".repeat(PAGE_BYTES - 1), "b".repeat(PAGE_BYTES));
        let joined = (0..pages(&s))
            .map(|i| output_page(&s, i))
            .collect::<String>();
        assert_eq!(joined, s);
        assert_eq!(visible_text("雪\x1b\u{202e}\n"), "雪\\u{1b}\\u{202e}\n");
        assert_eq!(output_page("", 100), "");
    }
    #[::core::prelude::v1::test]
    fn stale_scope_auth_ticket_raw_and_composition_cannot_admit() {
        let raw = Raw {
            format: ApiFormat::OpenaiCompatible,
            endpoint: "https://fixture.invalid/v1".into(),
            model: "fixture".into(),
            question: "manual".into(),
            context: String::new(),
        };
        let ticket = Rc::new(());
        let owner = Owner {
            tab: Some(TabId(1)),
            pane: None,
            files_context: 9,
            close_epoch: 3,
        };
        let fresh = ticket.clone();
        assert!(review_identity_matches(
            &ticket, &fresh, owner, owner, &raw, &raw, false
        ));
        assert!(!review_identity_matches(
            &ticket,
            &Rc::new(()),
            owner,
            owner,
            &raw,
            &raw,
            false
        ));
        let other = Owner {
            close_epoch: 4,
            ..owner
        };
        assert!(!review_identity_matches(
            &ticket, &fresh, owner, other, &raw, &raw, false
        ));
        let mut edited = raw.clone();
        edited.context = "new".into();
        assert!(!review_identity_matches(
            &ticket, &fresh, owner, owner, &raw, &edited, false
        ));
        assert!(!review_identity_matches(
            &ticket, &fresh, owner, owner, &raw, &raw, true
        ));
    }
}
