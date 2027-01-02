//! Explicit, one-shot AI request. Workspace-local drafts, review, credential
//! and result are different lifetimes. Terminal snapshots are only attached
//! by explicit action; no automatic capture, storage or command execution.
use super::*;
use crate::{
    shortcut_runtime,
    ssh_view::{AiContextKind, AiContextOffer, RetainedOffer, ai_retained_block},
};
use session_core::profiles::ui_preferences::shortcuts::{ActionId, Focus, Invocation};
#[path = "ai_catalog_ui.rs"]
mod catalog_ui;
#[path = "ai_suggestion_ui.rs"]
mod suggestion_ui;
use catalog_ui::{SaveOrigin, Selection, same_recipient};
use gpui_kit::component::{
    WindowExt,
    input::{Input, InputEvent, Textarea, TextareaState},
};
use session_core::{
    ai_http::{ApiKey, StreamOutcome},
    ai_protocol::{ApiFormat, ContextBlock, Message, PreparedRequest, Provider, Role},
    ai_worker::{AiWorker, Outcome, Snapshot, TaskId},
    profiles::ai_catalog::{AiCatalog, AuthMode, Conversation, ProviderInput, ProviderRow},
};
use std::rc::Rc;
use suggestion_ui::{Batch as SuggestionBatch, CopyReview as SuggestionReview};

const PAGE_BYTES: usize = 8192;

#[derive(Clone, Eq, PartialEq)]
struct Raw {
    format: ApiFormat,
    endpoint: String,
    model: String,
    question: String,
    context: String,
    attachments: Attachments,
}
impl Raw {
    #[cfg(test)]
    fn prepare(&self) -> Option<PreparedRequest> {
        self.prepare_selected(&Selection::default(), None)
    }
    fn prepare_selected(
        &self,
        selection: &Selection,
        catalog: Option<&AiCatalog>,
    ) -> Option<PreparedRequest> {
        let provider = Provider::new(self.format, &self.endpoint, &self.model).ok()?;
        let mut contexts = if self.context.is_empty() {
            vec![]
        } else {
            vec![ContextBlock::new("手工输入的上下文".into(), self.context.clone()).ok()?]
        };
        contexts.extend(self.attachments.blocks.iter().flatten().cloned());
        selection
            .prepare(catalog, provider, self.question.clone(), contexts)
            .ok()
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
struct Owner {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}
const ATTACHMENT_KINDS: [AiContextKind; 4] = [
    AiContextKind::Selection,
    AiContextKind::Visible,
    AiContextKind::Retained,
    AiContextKind::Connection,
];

fn attachment_index(kind: AiContextKind) -> usize {
    match kind {
        AiContextKind::Selection => 0,
        AiContextKind::Visible => 1,
        AiContextKind::Retained => 2,
        AiContextKind::Connection => 3,
    }
}

struct AttachmentOffer {
    owner: Owner,
    revision: u64,
    kind: AiContextKind,
    source: AttachmentSource,
}
enum AttachmentSource {
    Frame(AiContextOffer),
    Retained(RetainedOffer),
    Metadata(u64),
}
#[derive(Clone)]
struct RetainedBinding {
    nonce: Rc<()>,
    owner: Owner,
    revision: u64,
    offered: RetainedOffer,
}
impl RetainedBinding {
    fn matches(&self, other: &Self, generation: u64) -> bool {
        Rc::ptr_eq(&self.nonce, &other.nonce)
            && self.owner == other.owner
            && self.revision == other.revision
            && self.offered == other.offered
            && self.offered.generation == generation
    }
}
struct PendingRetained {
    binding: RetainedBinding,
    task: session_core::terminal_local::SelectAllTask,
    deadline: std::time::Instant,
}

#[derive(Clone, Default, Eq, PartialEq)]
struct Attachments {
    revision: u64,
    owner: Option<Owner>,
    blocks: [Option<ContextBlock>; 4],
}
impl Attachments {
    fn matches_owner(&self, owner: Owner) -> bool {
        self.owner.is_none() || self.owner == Some(owner)
    }
    fn get(&self, kind: AiContextKind) -> Option<&ContextBlock> {
        self.blocks[attachment_index(kind)].as_ref()
    }
    fn attach(&mut self, owner: Owner, kind: AiContextKind, text: String) -> bool {
        ContextBlock::new(kind.label().into(), text)
            .is_ok_and(|block| self.attach_block(owner, kind, block))
    }
    fn attach_block(&mut self, owner: Owner, kind: AiContextKind, block: ContextBlock) -> bool {
        if owner.pane.is_none() || !self.matches_owner(owner) || self.get(kind).is_some() {
            return false;
        }
        let Some(next) = self.revision.checked_add(1) else {
            return false;
        };
        self.revision = next;
        self.owner = Some(owner);
        self.blocks[attachment_index(kind)] = Some(block);
        true
    }
    fn remove(&mut self, kind: AiContextKind) -> bool {
        let removed = self.blocks[attachment_index(kind)].take().is_some();
        if removed {
            self.revision = self.revision.saturating_add(1);
        }
        if self.blocks.iter().all(Option::is_none) {
            self.owner = None;
        }
        removed
    }
    fn clear(&mut self) -> bool {
        let present = self.owner.is_some();
        if present {
            self.owner = None;
            self.blocks = [None, None, None, None];
            self.revision = self.revision.saturating_add(1);
        }
        present
    }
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
    selection: Selection,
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
#[derive(Clone, Eq, PartialEq)]
enum DeleteTarget {
    Provider(ProviderRow),
    Conversation(Conversation),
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
    attachments: Attachments,
    pending_retained: Option<PendingRetained>,
    provider_name: Entity<InputState>,
    provider_auth: AuthMode,
    catalog: Option<AiCatalog>,
    selection: Selection,
    include_owner: Option<Owner>,
    editing: Option<ProviderRow>,
    delete: Option<(Rc<()>, DeleteTarget)>,
    history_preview: Option<Entity<TextareaState>>,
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
            attachments: self.attachments.clone(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.provider_name.read(cx).is_composing()
            || self.endpoint.read(cx).is_composing()
            || self.model.read(cx).is_composing()
            || self.question.read(cx).is_composing()
            || self.context.read(cx).is_composing()
            || self
                .review
                .as_ref()
                .and_then(|r| r.key.as_ref())
                .is_some_and(|k| k.read(cx).is_composing())
    }
    fn metadata(&self, cx: &App) -> ProviderInput {
        ProviderInput {
            name: self.provider_name.read(cx).value().to_string(),
            format: self.format,
            endpoint: self.endpoint.read(cx).value().to_string(),
            model: self.model.read(cx).value().to_string(),
            auth: self.provider_auth,
        }
    }
    fn clear_context(&mut self, w: &mut Window, cx: &mut App) {
        self.attachments.clear();
        self.pending_retained = None;
        self.question.update(cx, |i, cx| i.set_value("", w, cx));
        self.context.update(cx, |i, cx| i.set_value("", w, cx));
    }
    fn retire_selection(&mut self, w: &mut Window, cx: &mut App) {
        self.attachments.clear();
        self.pending_retained = None;
        if self.selection.provider.is_some() || self.selection.conversation.is_some() {
            self.clear_context(w, cx);
        }
        self.selection.select_provider(None);
        self.include_owner = None;
        self.history_preview = None;
        self.delete = None;
    }
}
struct LocalSaveReview {
    ticket: Rc<()>,
    revision: u64,
    title: String,
    preview: Entity<TextareaState>,
}
struct Run {
    panel: Rc<()>,
    task: TaskId,
    owner: Owner,
    endpoint: String,
    model: String,
    result: Option<Snapshot>,
    suggestions: Option<SuggestionBatch>,
    suggestion_review: Option<SuggestionReview>,
    cancelling: bool,
    // None follows newest bytes; user can explicitly browse older pages.
    page: Option<usize>,
    save_origin: Option<SaveOrigin>,
    save_review: Option<LocalSaveReview>,
    saved: bool,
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
fn auth_label(a: AuthMode) -> &'static str {
    match a {
        AuthMode::Anonymous => "明确无认证",
        AuthMode::PromptEachRequest => "每次输入一次性 API Key",
    }
}
fn format_label(f: ApiFormat) -> &'static str {
    match f {
        ApiFormat::OpenaiCompatible => "OpenAI 兼容",
        ApiFormat::Anthropic => "Anthropic",
    }
}
fn provider_label(p: &ProviderRow) -> String {
    let c = p.config();
    format!(
        "{} · ID {} · 版本 {} · {} · {} · {} · {}",
        visible_text(&c.name),
        p.id(),
        p.revision(),
        format_label(c.format),
        visible_text(&c.endpoint),
        visible_text(&c.model),
        auth_label(c.auth)
    )
}
fn original_label(c: &Conversation) -> String {
    let r = &c.recipient;
    format!(
        "原接收方 ID {} · 版本 {} · {} · {} · {} · {}",
        r.provider_id(),
        r.provider_revision(),
        format_label(r.format),
        visible_text(&r.endpoint),
        visible_text(&r.model),
        auth_label(r.auth)
    )
}
fn allowed_auth(selection: &Selection, choice: AuthChoice) -> bool {
    selection.provider.as_ref().is_none_or(|p| {
        matches!(
            (p.config().auth, choice),
            (AuthMode::Anonymous, AuthChoice::NoAuth)
                | (AuthMode::PromptEachRequest, AuthChoice::Key)
        )
    })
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
        if self.macro_ui.panel_open() {
            return false;
        }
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
        self.invalidate_owner_transition(window);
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
        let provider_name =
            cx.new(|cx| InputState::new(window, cx).placeholder("本地服务名称（不含秘密）"));
        let mut subscriptions = Vec::new();
        for field in [&endpoint, &model, &provider_name] {
            let token = ticket.clone();
            subscriptions.push(cx.subscribe_in(
                field,
                window,
                move |this, _, e: &InputEvent, w, cx| {
                    if matches!(e, InputEvent::Change) && this.ai_panel_matches(&token) {
                        this.invalidate_ai_review(w, cx);
                        if let Some(p) = this.ai_ui.panel.as_mut() {
                            p.retire_selection(w, cx);
                        }
                        cx.notify();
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
            attachments: Attachments::default(),
            pending_retained: None,
            provider_name,
            provider_auth: AuthMode::PromptEachRequest,
            catalog: None,
            selection: Selection::default(),
            include_owner: None,
            editing: None,
            delete: None,
            history_preview: None,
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
        let mut changed = false;
        let owner = self.ai_owner(cx);
        let surface = self.ai_surface_clear(cx);
        let source_live = self.ai_attachment_source_live(cx);
        if let Some(p) = self.ai_ui.panel.as_mut() {
            let dropped_attachment =
                (!surface || !source_live || !p.attachments.matches_owner(owner))
                    && p.attachments.clear();
            let cancelled_retained = p.pending_retained.take().is_some();
            changed |= dropped_attachment || cancelled_retained;
            changed |= p.selection.included.take().is_some();
            p.include_owner = None;
            changed |= p.delete.take().is_some();
            if let Some(review) = p.review.take() {
                if let Some(key) = review.key {
                    key.update(cx, |i, cx| i.set_value("", window, cx));
                }
                changed = true;
            }
            if dropped_attachment {
                p.notice = Some("会话或界面范围变化，已清除终端附件；手工草稿保留，须重新审核。");
            } else if cancelled_retained {
                p.notice = Some("保留输出请求已撤销；未添加或发送。");
            } else if changed {
                p.notice = Some("审核失效；一次性密钥/历史发送许可已清空，需重新审核。");
            }
        }
        if let Some(run) = self.ai_ui.run.as_mut() {
            changed |= run.save_review.take().is_some();
            changed |= run.suggestion_review.take().is_some();
        }
        if changed {
            cx.notify();
        }
    }
    pub(super) fn ai_local_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(p) = self.ai_ui.panel.as_ref() else {
            return false;
        };
        if !p.question.read(cx).focus_handle(cx).is_focused(window)
            || p.composing(cx)
            || p.review.is_some()
            || p.pending_retained.is_some()
            || p.editing.is_some()
            || p.delete.is_some()
            || p.history_preview.is_some()
            || self.ai_ui.run.is_some()
            || self.ai_ui.worker.task().is_some()
            || self.pane_modal.active()
        {
            return false;
        }
        let ticket = p.ticket.clone();
        if !self.ai_live(&ticket, window, cx) {
            return false;
        }
        let invocation =
            shortcut_runtime::decide(cx, event, false, Focus::AiInput, &[ActionId::AiLocal]);
        if !matches!(
            invocation,
            Some(Invocation::Run(ActionId::AiLocal) | Invocation::Held(ActionId::AiLocal))
        ) {
            return false;
        }
        // Preparing is bounded, local, and side-effect free. Nothing is sent:
        // existing ai_review performs the exact review, then the separate
        // explicit auth selection and outbound confirmation remain necessary.
        let owner = self.ai_owner(cx);
        let Some(p) = self.ai_ui.panel.as_ref() else {
            return false;
        };
        if !p.attachments.matches_owner(owner)
            || (p.attachments.owner.is_some() && !self.ai_attachment_source_live(cx))
            || p.selection.included.is_some() && p.include_owner != Some(owner)
            || p.raw(cx)
                .prepare_selected(&p.selection, p.catalog.as_ref())
                .is_none()
        {
            return false;
        }
        if matches!(invocation, Some(Invocation::Run(_))) {
            self.ai_review(&ticket, window, cx);
        }
        true
    }
    fn ai_review(&mut self, ticket: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ai_live(ticket, window, cx)
            || self.ai_ui.worker.task().is_some()
            || self
                .ai_ui
                .panel
                .as_ref()
                .is_none_or(|p| p.review.is_some() || p.pending_retained.is_some())
        {
            return;
        }
        let owner = self.ai_owner(cx);
        let source_live = self.ai_attachment_source_live(cx);
        let Some(p) = self.ai_ui.panel.as_mut() else {
            return;
        };
        if !p.attachments.matches_owner(owner) || (p.attachments.owner.is_some() && !source_live) {
            p.attachments.clear();
            p.notice = Some("原会话终端附件已清除；请重新添加并审核。");
            cx.notify();
            return;
        }
        if p.selection.included.is_some() && p.include_owner != Some(owner) {
            p.selection.included = None;
            p.include_owner = None;
            p.notice = Some("窗口/会话范围变化，历史许可已撤销；须重新明确审核。");
            cx.notify();
            return;
        }
        p.delete = None;
        let raw = p.raw(cx);
        let Some(request) = raw.prepare_selected(&p.selection, p.catalog.as_ref()) else {
            p.selection.included = None;
            p.include_owner = None;
            p.notice = Some("配置或会话已变化，或内容不合法；未派发，须重新审核。");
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
            selection: p.selection.clone(),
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
                    p.attachments.matches_owner(self.ai_owner(cx))
                        && (p.attachments.owner.is_none() || self.ai_attachment_source_live(cx))
                        && r.selection == p.selection
                        && r.matches(review, self.ai_owner(cx), &p.raw(cx), p.composing(cx))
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
        if !allowed_auth(&p.selection, choice) {
            return;
        }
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
        let valid = self.ai_ui.panel.as_ref().is_some_and(|p| {
            p.review.as_ref().is_some_and(|r| {
                r.raw
                    .prepare_selected(&p.selection, p.catalog.as_ref())
                    .is_some_and(|fresh| {
                        fresh.provider() == r.request.provider() && fresh.body() == r.request.body()
                    })
                    && r.auth
                        .is_some_and(|choice| allowed_auth(&p.selection, choice))
            })
        });
        if !valid {
            self.invalidate_ai_review(window, cx);
            if let Some(p) = self.ai_ui.panel.as_mut() {
                p.notice = Some("配置或会话已变化，或认证未选；未派发。请刷新并重新审核。");
            }
            cx.notify();
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        p.scope.focus(window, cx);
        let r = p.review.take().unwrap();
        let save_origin = r.selection.save_origin(&r.request);
        p.selection.included = None;
        p.include_owner = None;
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
                // Captured blocks are one-shot: the worker owns the already
                // reviewed immutable request. No automatic reattachment.
                p.attachments.clear();
                self.ai_ui.run = Some(Run {
                    panel: p.ticket.clone(),
                    task,
                    owner: r.owner,
                    endpoint,
                    model,
                    result: None,
                    suggestions: None,
                    suggestion_review: None,
                    cancelling: false,
                    page: None,
                    save_origin,
                    save_review: None,
                    saved: false,
                });
                p.notice = Some("已派发单次后台任务。不会重试或向终端发送任何内容。");
            }
            Err(_) => p.notice = Some("后台任务未被接纳；未派发，请重新审核。"),
        }
        cx.notify();
    }
    pub(super) fn poll_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.poll_ai_retained(window, cx);
        self.poll_ai_suggestion_review(window, cx);
        if self.ai_ui.panel.as_ref().is_some_and(|p| {
            p.attachments.owner.is_some()
                && (!p.attachments.matches_owner(self.ai_owner(cx))
                    || !self.ai_attachment_source_live(cx)
                    || !self.ai_surface_clear(cx))
        }) {
            self.invalidate_ai_review(window, cx);
        }
        if let Some(p) = self.ai_ui.panel.as_ref()
            && ((p.selection.included.is_some() && p.include_owner != Some(self.ai_owner(cx)))
                || (self
                    .ai_ui
                    .run
                    .as_ref()
                    .is_some_and(|r| r.save_review.is_some())
                    && (!window.is_window_active()
                        || !p.scope.contains_focused(window, cx)
                        || window.has_active_dialog(cx)
                        || cx.has_active_drag()
                        || !self.ai_surface_clear(cx))))
        {
            self.invalidate_ai_review(window, cx);
        }
        if let Some(p) = self.ai_ui.panel.as_ref()
            && let Some(r) = p.review.as_ref()
            && (!window.is_window_active()
                || !p.scope.contains_focused(window, cx)
                || window.has_active_dialog(cx)
                || cx.has_active_drag()
                || !self.ai_surface_clear(cx)
                || r.selection != p.selection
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
            // Only the exact terminal completed snapshot creates local
            // suggestions; no parsing/actions from a streaming prefix.
            run.suggestions = SuggestionBatch::from_snapshot(&s, run.task);
            run.suggestion_review = None;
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
            self.invalidate_owner_transition(w);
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
    fn ai_catalog_idle(&self, t: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.ai_live(t, w, cx)
            && self.ai_ui.worker.task().is_none()
            && self
                .ai_ui
                .panel
                .as_ref()
                .is_some_and(|p| p.review.is_none() && p.pending_retained.is_none())
    }
    fn ai_attachment_source_live(&self, cx: &App) -> bool {
        self.active_pane()
            .is_some_and(|pane| pane.read(cx).ai_context_owner_live())
    }

    fn ai_attachment_idle(&self, t: &Rc<()>, w: &mut Window, cx: &mut App) -> bool {
        self.ai_catalog_idle(t, w, cx)
            && self.ai_ui.run.is_none()
            && !self.pane_modal.active()
            && self
                .ai_ui
                .panel
                .as_ref()
                .is_some_and(|p| p.delete.is_none())
    }

    fn ai_attach_context(
        &mut self,
        t: &Rc<()>,
        offered: &AttachmentOffer,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let AttachmentOffer {
            owner,
            revision,
            kind,
            source,
        } = offered;
        let (owner, revision, kind) = (*owner, *revision, *kind);
        if !self.ai_panel_matches(t) {
            return;
        }
        if !self.ai_attachment_idle(t, w, cx) || self.ai_owner(cx) != owner {
            self.invalidate_ai_review(w, cx);
            return;
        }
        let Some(p) = self.ai_ui.panel.as_ref() else {
            return;
        };
        if p.attachments.revision != revision
            || !p.attachments.matches_owner(owner)
            || p.attachments.get(kind).is_some()
        {
            return;
        }
        let text = match source {
            AttachmentSource::Frame(frame) => self
                .active_pane()
                .and_then(|pane| pane.read(cx).capture_ai_context(kind, frame)),
            AttachmentSource::Metadata(generation) => self
                .active_pane()
                .and_then(|pane| pane.read(cx).capture_ai_metadata(*generation)),
            AttachmentSource::Retained(offered) => {
                self.start_ai_retained(t, owner, revision, *offered, w, cx);
                return;
            }
        };
        // Re-check draft/owner after extracting only the local exact frame.
        if !self.ai_attachment_idle(t, w, cx) || self.ai_owner(cx) != owner {
            return;
        }
        self.invalidate_ai_review(w, cx);
        let Some(p) = self.ai_ui.panel.as_mut() else {
            return;
        };
        if p.attachments.revision != revision {
            return;
        }
        p.notice = Some(
            if text.is_some_and(|text| p.attachments.attach(owner, kind, text)) {
                "已添加本地终端快照，尚未发送。输出可能含敏感信息；请审核完整正文。"
            } else {
                "选区/画面变化、为空或超过 8000 字符/32 KiB，或含不合法字符；未添加。"
            },
        );
        cx.notify();
    }

    fn start_ai_retained(
        &mut self,
        t: &Rc<()>,
        owner: Owner,
        revision: u64,
        offered: RetainedOffer,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_attachment_idle(t, w, cx) || self.ai_owner(cx) != owner {
            return;
        }
        // Explicit click requests one bounded local read of an exact grid.
        let task = self
            .active_pane()
            .and_then(|pane| pane.read(cx).start_ai_retained(offered));
        self.invalidate_ai_review(w, cx);
        let Some(p) = self.ai_ui.panel.as_mut() else {
            return;
        };
        if p.attachments.revision != revision
            || p.attachments.get(AiContextKind::Retained).is_some()
        {
            return;
        }
        if let Some(task) = task {
            p.pending_retained = Some(PendingRetained {
                binding: RetainedBinding {
                    nonce: Rc::new(()),
                    owner,
                    revision,
                    offered,
                },
                task,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(2),
            });
            p.notice = Some("正在读取明确选择的保留输出；不发送请求，不读取剪贴板。");
        } else {
            p.notice = Some("当前保留网格变化或查询繁忙；未添加，请重新选择。");
        }
        cx.notify();
    }

    fn retained_current(
        &self,
        ticket: &Rc<()>,
        binding: &RetainedBinding,
        w: &mut Window,
        cx: &mut App,
    ) -> bool {
        let RetainedBinding {
            owner,
            revision,
            offered,
            ..
        } = *binding;
        self.ai_live(ticket, w, cx)
            && self.ai_ui.run.is_none()
            && self.ai_ui.worker.task().is_none()
            && !self.pane_modal.active()
            && self.ai_owner(cx) == owner
            && self
                .active_pane()
                .and_then(|pane| pane.read(cx).ai_retained_offer())
                == Some(offered)
            && self.ai_ui.panel.as_ref().is_some_and(|p| {
                p.review.is_none()
                    && p.delete.is_none()
                    && p.attachments.revision == revision
                    && p.attachments.matches_owner(owner)
                    && p.attachments.get(AiContextKind::Retained).is_none()
                    && p.pending_retained.as_ref().is_some_and(|pending| {
                        pending.binding.matches(binding, pending.task.generation())
                            && std::time::Instant::now() < pending.deadline
                    })
            })
    }

    fn cancel_ai_retained(&mut self, ticket: &Rc<()>, nonce: &Rc<()>, cx: &mut Context<Self>) {
        if let Some(p) = self.ai_ui.panel.as_mut()
            && Rc::ptr_eq(ticket, &p.ticket)
            && p.pending_retained
                .as_ref()
                .is_some_and(|r| Rc::ptr_eq(&r.binding.nonce, nonce))
        {
            p.pending_retained = None;
            p.notice = Some("保留输出请求已取消、过期或画面已变化；未添加。");
            cx.notify();
        }
    }

    fn poll_ai_retained(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some((ticket, binding)) = self.ai_ui.panel.as_ref().and_then(|p| {
            p.pending_retained
                .as_ref()
                .map(|r| (p.ticket.clone(), r.binding.clone()))
        }) else {
            return;
        };
        if !self.retained_current(&ticket, &binding, w, cx) {
            self.cancel_ai_retained(&ticket, &binding.nonce, cx);
            return;
        }
        let Some(result) = self
            .ai_ui
            .panel
            .as_mut()
            .and_then(|p| p.pending_retained.as_mut())
            .and_then(|r| r.task.poll())
        else {
            return;
        };
        if !self.retained_current(&ticket, &binding, w, cx) {
            self.cancel_ai_retained(&ticket, &binding.nonce, cx);
            return;
        }
        let block = result
            .ok()
            .and_then(|selection| ai_retained_block(binding.offered, &selection));
        // Consume exact pending nonce before editing attachments. A stale or
        // partial result can never become a new attachment.
        let Some(p) = self.ai_ui.panel.as_mut() else {
            return;
        };
        p.pending_retained = None;
        p.notice = Some(
            if block.is_some_and(|block| {
                p.attachments
                    .attach_block(binding.owner, AiContextKind::Retained, block)
            }) {
                "已添加完整保留缓冲区的尾部快照；尚未发送，请审核完整正文。"
            } else {
                "保留输出不完整、为空或无法验证；拒绝添加，不会把部分前缀当作尾部。"
            },
        );
        cx.notify();
    }

    fn ai_remove_context(
        &mut self,
        t: &Rc<()>,
        revision: u64,
        kind: AiContextKind,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_attachment_idle(t, w, cx)
            || self.ai_ui.panel.as_ref().is_none_or(|p| {
                p.attachments.revision != revision || p.attachments.get(kind).is_none()
            })
        {
            return;
        }
        self.invalidate_ai_review(w, cx);
        if let Some(p) = self.ai_ui.panel.as_mut()
            && p.attachments.remove(kind)
        {
            p.notice = Some("已移除本地终端附件；手工上下文保留。");
            cx.notify();
        }
    }

    fn ai_load_catalog(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        p.retire_selection(w, cx);
        p.editing = None;
        match p.catalog.as_mut() {
            Some(store) => {
                p.notice = Some(if store.reload().is_ok() {
                    "已明确刷新本地目录；未选择服务或历史。"
                } else {
                    "刷新失败；保留原文件，不允许用旧审核发送。"
                })
            }
            None => match AiCatalog::open() {
                Ok(store) => {
                    p.catalog = Some(store);
                    p.notice = Some("已读取本地目录；未发起网络请求。");
                }
                Err(_) => p.notice = Some("本地 AI 目录读取失败；原文件保留。"),
            },
        }
        cx.notify();
    }
    fn ai_pick_provider(
        &mut self,
        t: &Rc<()>,
        row: &ProviderRow,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        if p.catalog
            .as_ref()
            .is_none_or(|s| s.verify_provider(row).is_err())
        {
            p.notice = Some("服务配置已变化，须刷新。");
            p.retire_selection(w, cx);
            cx.notify();
            return;
        }
        p.clear_context(w, cx);
        let cfg = row.config();
        p.selection.select_provider(Some(row.clone()));
        p.editing = Some(row.clone());
        p.delete = None;
        p.history_preview = None;
        p.format = cfg.format;
        p.provider_auth = cfg.auth;
        p.endpoint
            .update(cx, |i, cx| i.set_value(cfg.endpoint.clone(), w, cx));
        p.model
            .update(cx, |i, cx| i.set_value(cfg.model.clone(), w, cx));
        p.provider_name
            .update(cx, |i, cx| i.set_value(cfg.name.clone(), w, cx));
        p.notice = Some("已选择精确服务版本；历史和旧问题/上下文已清空。未发起网络请求。");
        cx.notify();
    }
    fn ai_new_provider(&mut self, t: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        p.retire_selection(w, cx);
        p.clear_context(w, cx);
        p.editing = None;
        p.provider_auth = AuthMode::PromptEachRequest;
        p.endpoint.update(cx, |i, cx| i.set_value("", w, cx));
        p.model.update(cx, |i, cx| i.set_value("", w, cx));
        p.provider_name.update(cx, |i, cx| i.set_value("", w, cx));
        p.notice = Some("手工/新建服务草稿，未选择历史。");
        cx.notify();
    }
    fn ai_save_provider(
        &mut self,
        t: &Rc<()>,
        expected: Option<&ProviderRow>,
        config: &ProviderInput,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        if p.editing.as_ref() != expected || p.metadata(cx) != *config {
            return;
        }
        let Some(catalog) = p.catalog.as_mut() else {
            return;
        };
        match catalog.save_provider(expected, config.clone()) {
            Ok(row) => {
                // New revision is deliberately not automatically selected for
                // sending; user must choose it explicitly.
                p.retire_selection(w, cx);
                p.editing = Some(row);
                p.notice = Some("元数据已本地保存；请明确选择新版本。无密钥、无网络请求。");
            }
            Err(_) => {
                p.notice = Some("元数据保存失败或回执不确定；保留原记录，请刷新核对，不自动重试。")
            }
        }
        cx.notify();
    }
    fn ai_pick_conversation(
        &mut self,
        t: &Rc<()>,
        row: &Conversation,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        if p.catalog
            .as_ref()
            .is_none_or(|s| !s.conversations().contains(row))
        {
            return;
        }
        // Viewing a local record is not permission to transmit it.
        p.attachments.clear();
        p.selection.select_conversation(Some(row.clone()));
        p.delete = None;
        p.scope.focus(w, cx);
        let preview = cx.new(|cx| TextareaState::new(w, cx).rows(8));
        let text = row
            .turns()
            .iter()
            .enumerate()
            .map(|(i, turn)| {
                format!(
                    "第 {} 轮\n用户：\n{}\n助手：\n{}\n",
                    i + 1,
                    visible_text(&turn.user),
                    visible_text(&turn.assistant)
                )
            })
            .collect::<String>();
        preview.update(cx, |i, cx| i.set_value(text, w, cx));
        p.history_preview = Some(preview);
        p.notice = Some("仅本地查看；未包含历史、未请求服务。");
        cx.notify();
    }
    fn ai_include_history(
        &mut self,
        t: &Rc<()>,
        row: &Conversation,
        dest: &ProviderRow,
        cross: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let owner = self.ai_owner(cx);
        let p = self.ai_ui.panel.as_mut().unwrap();
        let Some(store) = p.catalog.as_ref() else {
            return;
        };
        p.selection.included = None;
        p.include_owner = None;
        p.notice = Some(if p.selection.include(store, row, dest, cross).is_ok() {
            p.include_owner = Some(owner);
            "本次已明确选择历史；请审核完整外发 JSON 后另行确认。"
        } else {
            "历史或接收方已变化，未允许包含；请刷新。"
        });
        cx.notify();
    }
    fn ai_delete_review(
        &mut self,
        t: &Rc<()>,
        target: DeleteTarget,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        let Some(s) = p.catalog.as_ref() else {
            return;
        };
        let exists = match &target {
            DeleteTarget::Provider(row) => s.providers().contains(row),
            DeleteTarget::Conversation(row) => s.conversations().contains(row),
        };
        if exists {
            p.selection.included = None;
            p.delete = Some((Rc::new(()), target));
            cx.notify();
        }
    }
    fn ai_delete_confirm(
        &mut self,
        t: &Rc<()>,
        token: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_catalog_idle(t, w, cx) {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        if p.delete
            .as_ref()
            .is_none_or(|(nonce, _)| !Rc::ptr_eq(nonce, token))
        {
            return;
        }
        let (_, target) = p.delete.take().unwrap();
        let Some(s) = p.catalog.as_mut() else {
            return;
        };
        let outcome = match &target {
            DeleteTarget::Provider(row) => s.delete_provider(row),
            DeleteTarget::Conversation(row) => s.delete_conversation(row),
        };
        p.retire_selection(w, cx);
        p.editing = None;
        p.notice = Some(if outcome.is_ok() {
            "本地记录已删除；删除服务元数据不删除历史。"
        } else {
            "删除失败或回执不确定；请刷新核对，不重试。"
        });
        cx.notify();
    }
    fn ai_save_review(&mut self, t: &Rc<()>, task: TaskId, w: &mut Window, cx: &mut Context<Self>) {
        if !self.ai_live(t, w, cx) {
            return;
        }
        let Some(run) = self.ai_ui.run.as_mut().filter(|r| {
            r.task == task
                && Rc::ptr_eq(&r.panel, t)
                && !r.saved
                && r.save_review.is_none()
                && r.suggestion_review.is_none()
        }) else {
            return;
        };
        let (Some(origin), Some(result)) = (run.save_origin.as_ref(), run.result.as_ref()) else {
            return;
        };
        if result.task != task || result.outcome != Some(Outcome::Stream(StreamOutcome::Completed))
        {
            return;
        }
        // Bound both exact fields before preview. No truncation or partial save.
        if Message::new(Role::User, origin.user.clone()).is_err()
            || Message::new(Role::Assistant, result.output.clone()).is_err()
        {
            if let Some(p) = self.ai_ui.panel.as_mut() {
                p.notice = Some("完整问答超出本地保存限制或不合法；不能保存，不截断。");
            }
            cx.notify();
            return;
        }
        let p = self.ai_ui.panel.as_ref().unwrap();
        p.scope.focus(w, cx);
        let title = origin.existing.as_ref().map_or_else(
            || format!("对话 {}-{}", task.epoch, task.id),
            |c| c.title.clone(),
        );
        let preview = cx.new(|cx| TextareaState::new(w, cx).rows(8));
        let text = format!(
            "服务：{}\n{}\n标题：{}\n用户（实际发送的完整问题和已审核上下文）：\n{}\n助手（完整协议完成回复）：\n{}",
            provider_label(&origin.provider),
            if origin.existing.is_some() {
                "明确追加同接收方原会话"
            } else {
                "新建独立会话；不复制旧历史"
            },
            visible_text(&title),
            visible_text(&origin.user),
            visible_text(&result.output)
        );
        preview.update(cx, |i, cx| i.set_value(text, w, cx));
        run.save_review = Some(LocalSaveReview {
            ticket: Rc::new(()),
            revision: result.revision,
            title,
            preview,
        });
        cx.notify();
    }
    fn ai_save_confirm(
        &mut self,
        t: &Rc<()>,
        task: TaskId,
        token: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.ai_live(t, w, cx) {
            return;
        }
        let Some(run) = self
            .ai_ui
            .run
            .as_mut()
            .filter(|r| r.task == task && Rc::ptr_eq(&r.panel, t) && !r.saved)
        else {
            return;
        };
        if run
            .save_review
            .as_ref()
            .is_none_or(|r| !Rc::ptr_eq(&r.ticket, token))
        {
            return;
        }
        let review = run.save_review.take().unwrap();
        let (Some(origin), Some(result)) = (run.save_origin.as_ref(), run.result.as_ref()) else {
            return;
        };
        if result.task != task
            || result.revision != review.revision
            || result.outcome != Some(Outcome::Stream(StreamOutcome::Completed))
        {
            return;
        }
        let p = self.ai_ui.panel.as_mut().unwrap();
        let Some(store) = p.catalog.as_mut() else {
            return;
        };
        // On unknown commit, do not retry this run's save (could duplicate).
        run.saved = true;
        p.notice = Some(match origin.save(store, review.title, result) {
            Ok(Some(_)) => "已明确保存此次完整问答（无认证密钥）。",
            _ => "保存失败或回执不确定；本次不重复保存，请清除回执后明确刷新核对。",
        });
        cx.notify();
    }
    fn render_ai_save(&self, run: &Run, cx: &Context<Self>) -> AnyElement {
        let panel = run.panel.clone();
        let task = run.task;
        if run.saved {
            return div()
                .text_xs()
                .child("本次保存已处理；不重复保存，结果见提示。")
                .into_any_element();
        }
        if run
            .result
            .as_ref()
            .is_none_or(|s| s.outcome != Some(Outcome::Stream(StreamOutcome::Completed)))
            || run.save_origin.is_none()
        {
            return div()
                .text_xs()
                .child("未完成的回复或未选择本地服务版本不保存。")
                .into_any_element();
        }
        if run.suggestion_review.is_some() {
            return div().into_any_element();
        }
        if let Some(r) = &run.save_review {
            let token = r.ticket.clone();
            let cancel = panel.clone();
            return div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .child("本地明文记录；请确认不含任何秘密。当前仅预览，不保存。"),
                )
                .child(Textarea::new(&r.preview).readonly(true))
                .child(
                    Button::new("ai-confirm-save-turn")
                        .small()
                        .primary()
                        .label("明确保存此次完整问答到本地")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.ai_save_confirm(&panel, task, &token, w, cx)
                        })),
                )
                .child(
                    Button::new("ai-cancel-save-turn")
                        .small()
                        .label("取消本地保存审核")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.ai_panel_matches(&cancel) {
                                this.invalidate_ai_review(w, cx);
                            }
                        })),
                )
                .into_any_element();
        }
        Button::new("ai-review-save-turn")
            .small()
            .label("审核本地保存完整问答（可选）")
            .on_click(cx.listener(move |this, _, w, cx| this.ai_save_review(&panel, task, w, cx)))
            .into_any_element()
    }
    fn render_ai_catalog(&self, p: &Panel, cx: &Context<Self>) -> AnyElement {
        let t = p.ticket.clone();
        let reload = t.clone();
        let new = t.clone();
        let mut d = div()
            .flex()
            .flex_col()
            .gap_1()
            .border_1()
            .border_color(cx.theme().border)
            .p_1()
            .child(
                div()
                    .text_xs()
                    .child("本地服务 / 历史（无网络、无 API Key 存储；对话明文）"),
            )
            .child(
                Button::new("ai-load-catalog")
                    .small()
                    .label(if p.catalog.is_some() {
                        "明确刷新本地配置/对话"
                    } else {
                        "明确读取本地配置/对话"
                    })
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.ai_load_catalog(&reload, w, cx)),
                    ),
            )
            .child(
                Button::new("ai-new-provider")
                    .small()
                    .label("手工请求 / 新建本地服务")
                    .on_click(cx.listener(move |this, _, w, cx| this.ai_new_provider(&new, w, cx))),
            );
        let Some(store) = p.catalog.as_ref() else {
            return d.into_any_element();
        };
        d = d.child(Input::new(&p.provider_name)).child(
            div().flex().flex_wrap().gap_1().children(
                [AuthMode::Anonymous, AuthMode::PromptEachRequest]
                    .into_iter()
                    .enumerate()
                    .map(|(i, mode)| {
                        let t = t.clone();
                        Button::new(("ai-catalog-auth", i))
                            .small()
                            .label(auth_label(mode))
                            .selected(p.provider_auth == mode)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.ai_catalog_idle(&t, w, cx) {
                                    let p = this.ai_ui.panel.as_mut().unwrap();
                                    if p.provider_auth != mode {
                                        p.provider_auth = mode;
                                        p.retire_selection(w, cx);
                                        cx.notify();
                                    }
                                }
                            }))
                    }),
            ),
        );
        let config = p.metadata(cx);
        let edit = p.editing.clone();
        let save = t.clone();
        d = d
            .child(
                div()
                    .text_xs()
                    .child("下方端点/模型/协议为当前服务草稿；保存仅写非秘密元数据。"),
            )
            .child(
                Button::new("ai-save-provider")
                    .small()
                    .label(if edit.is_some() {
                        "明确更新原服务版本"
                    } else {
                        "明确新建本地服务"
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.ai_save_provider(&save, edit.as_ref(), &config, w, cx)
                    })),
            );
        for (i, row) in store.providers().iter().enumerate() {
            let select = t.clone();
            let remove = t.clone();
            let a = row.clone();
            let b = row.clone();
            d = d.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .child(div().text_xs().child(provider_label(row)))
                    .child(
                        Button::new(("ai-provider-select", i))
                            .small()
                            .label("选择精确服务版本")
                            .selected(p.selection.provider.as_ref() == Some(row))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.ai_pick_provider(&select, &a, w, cx)
                            })),
                    )
                    .child(
                        Button::new(("ai-provider-delete", i))
                            .small()
                            .ghost()
                            .label("审核删除服务元数据")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.ai_delete_review(
                                    &remove,
                                    DeleteTarget::Provider(b.clone()),
                                    w,
                                    cx,
                                )
                            })),
                    ),
            );
        }
        if let Some(row) = p.selection.provider.as_ref() {
            d = d.child(
                div()
                    .text_xs()
                    .child(format!("当前选用：{}", provider_label(row))),
            );
        }
        for (i, row) in store.conversations().iter().enumerate() {
            let pick = t.clone();
            let remove = t.clone();
            let a = row.clone();
            let b = row.clone();
            d = d.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_1()
                    .border_color(cx.theme().border)
                    .p_1()
                    .child(div().text_xs().child(format!(
                        "{} · {} 轮 · {}",
                        visible_text(&row.title),
                        row.turns().len(),
                        original_label(row)
                    )))
                    .child(
                        Button::new(("ai-history-local", i))
                            .small()
                            .label("仅本地查看")
                            .selected(p.selection.conversation.as_ref() == Some(row))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.ai_pick_conversation(&pick, &a, w, cx)
                            })),
                    )
                    .child(
                        Button::new(("ai-history-delete", i))
                            .small()
                            .ghost()
                            .label("审核删除本地对话")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.ai_delete_review(
                                    &remove,
                                    DeleteTarget::Conversation(b.clone()),
                                    w,
                                    cx,
                                )
                            })),
                    ),
            );
        }
        if let Some(c) = p.selection.conversation.as_ref() {
            let clear = t.clone();
            d = d
                .child(div().text_xs().child(original_label(c)))
                .children(
                    p.history_preview
                        .as_ref()
                        .map(|p| Textarea::new(p).readonly(true)),
                )
                .child(
                    Button::new("ai-history-clear")
                        .small()
                        .label("不发送/清除历史选择")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.ai_catalog_idle(&clear, w, cx) {
                                let p = this.ai_ui.panel.as_mut().unwrap();
                                p.attachments.clear();
                                p.selection.select_conversation(None);
                                p.history_preview = None;
                                cx.notify();
                            }
                        })),
                );
            if let Some(dest) = p.selection.provider.as_ref() {
                let cross = !same_recipient(c, dest);
                let token = t.clone();
                let c = c.clone();
                let dest2 = dest.clone();
                d = d
                    .child(
                        div()
                            .text_xs()
                            .child(format!("本次接收方：{}", provider_label(dest))),
                    )
                    .child(div().text_xs().child(if cross {
                        "警告：接收方不同。允许后完整旧历史才进入本次审核；可单独继续不含历史。"
                    } else {
                        "相同服务版本仍可能使用不同账户/API Key，包含历史需明确同意。"
                    }))
                    .child(
                        Button::new("ai-include-history")
                            .small()
                            .primary()
                            .label(if cross {
                                "我明确允许把完整旧历史传给上述不同接收方"
                            } else {
                                "明确包含该完整历史（本次）"
                            })
                            .selected(p.selection.included.is_some())
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.ai_include_history(&token, &c, &dest2, cross, w, cx)
                            })),
                    );
            } else {
                d = d.child(
                    div()
                        .text_xs()
                        .child("仅本地查看，须先明确选择当前保存服务版本才能审核历史。"),
                );
            }
        }
        if let Some((nonce, target)) = &p.delete {
            let token = nonce.clone();
            let t2 = t.clone();
            let cancel = t.clone();
            let text = match target {
                DeleteTarget::Provider(row) => {
                    format!("删除服务元数据：{}（保留历史）", provider_label(row))
                }
                DeleteTarget::Conversation(row) => format!(
                    "删除本地对话：{} · {}",
                    visible_text(&row.title),
                    original_label(row)
                ),
            };
            d = d
                .child(div().text_xs().child(text))
                .child(
                    Button::new("ai-delete-confirm")
                        .small()
                        .primary()
                        .label("明确确认删除本地记录")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.ai_delete_confirm(&t2, &token, w, cx)
                        })),
                )
                .child(
                    Button::new("ai-delete-cancel")
                        .small()
                        .label("取消删除")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if this.ai_panel_matches(&cancel) {
                                this.invalidate_ai_review(w, cx);
                            }
                        })),
                );
        }
        d.into_any_element()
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
            row = row
                .child(self.render_ai_suggestions(r, cx))
                .child(self.render_ai_save(r, cx))
                .child(
                    Button::new("ai-clear-result")
                        .small()
                        .label("明确清除本次结果")
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.ai_clear(&clear, task, cx)),
                        ),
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
    fn render_ai_attachments(&self, p: &Panel, cx: &Context<Self>) -> AnyElement {
        let owner = self.ai_owner(cx);
        let revision = p.attachments.revision;
        let mut body = div().flex().flex_col().gap_1().child(div().text_xs().child(
            "终端附件 · 明确添加选区、可见画面、保留输出尾部或 SSH 信息；不读隐藏文字或剪贴板。",
        ));
        if let Some(pending) = p.pending_retained.as_ref() {
            let ticket = p.ticket.clone();
            let nonce = pending.binding.nonce.clone();
            body = body.child(
                Button::new("ai-cancel-retained-context")
                    .small()
                    .label("取消保留输出读取")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_ai_retained(&ticket, &nonce, cx)
                    })),
            );
        }
        for kind in ATTACHMENT_KINDS {
            let ticket = p.ticket.clone();
            let index = attachment_index(kind);
            if let Some(block) = p.attachments.get(kind) {
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(div().flex_1().text_xs().child(format!(
                            "{} · {} 字符（静态快照）",
                            block.title(),
                            block.content().chars().count()
                        )))
                        .child(
                            Button::new(("ai-remove-attachment", index))
                                .small()
                                .label("移除")
                                .disabled(p.pending_retained.is_some())
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.ai_remove_context(&ticket, revision, kind, w, cx)
                                })),
                        ),
                );
            } else {
                let offer = self
                    .active_pane()
                    .and_then(|pane| {
                        let view = pane.read(cx);
                        match kind {
                            AiContextKind::Selection | AiContextKind::Visible => {
                                view.ai_context_offer(kind).map(AttachmentSource::Frame)
                            }
                            AiContextKind::Retained => {
                                view.ai_retained_offer().map(AttachmentSource::Retained)
                            }
                            AiContextKind::Connection => {
                                view.ai_metadata_offer().map(AttachmentSource::Metadata)
                            }
                        }
                    })
                    .map(|source| AttachmentOffer {
                        owner,
                        revision,
                        kind,
                        source,
                    });
                body = body.child(
                    Button::new(("ai-add-attachment", index))
                        .small()
                        .label(format!("添加{}", kind.label()))
                        .disabled(
                            offer.is_none()
                                || !p.attachments.matches_owner(owner)
                                || p.pending_retained.is_some(),
                        )
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if let Some(offer) = &offer {
                                this.ai_attach_context(&ticket, offer, w, cx);
                            }
                        })),
                );
            }
        }
        body.into_any_element()
    }
    pub(super) fn render_ai(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.ai_ui.panel.as_ref()?;
        let busy = self.ai_ui.worker.task().is_some();
        let ticket = p.ticket.clone();
        let close = ticket.clone();
        let mut d=div().id("native-ai-panel").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2().p_2().track_focus(&p.scope)
            .child(div().text_sm().child("AI 助手 · 单次请求"))
            .child(div().text_xs().child("仅发送明确审核的问题、手工上下文及明确选择的终端快照。不会自动读取终端、附加历史或执行命令。完整对话（含附件）仅按明确选择本地保存；不保存 API Key。"))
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
                .children(
                    r.selection
                        .provider
                        .as_ref()
                        .map(|p| div().text_xs().child(provider_label(p))),
                )
                .children(r.selection.included.as_ref().map(|i| {
                    div().text_xs().child(format!(
                        "{} · {}",
                        if i.cross {
                            "已明确允许跨接收方历史传输"
                        } else {
                            "已明确包含历史（账户可能因 API Key 变化）"
                        },
                        original_label(&i.conversation)
                    ))
                }))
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
                                    .disabled(!allowed_auth(&r.selection, choice))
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
                .child(self.render_ai_catalog(p, cx))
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
                                            if p.format != format {
                                                p.format = format;
                                                p.retire_selection(w, cx);
                                                p.notice = None;
                                            }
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
                .child(self.render_ai_attachments(p, cx))
                .child(
                    Button::new("ai-review")
                        .small()
                        .primary()
                        .label("审核将外发的完整正文")
                        .disabled(p.pending_retained.is_some())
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
            attachments: Attachments::default(),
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
    fn actual_openai_and_anthropic_review_preserves_manual_and_terminal_blocks() {
        let owner = Owner {
            tab: Some(TabId(4)),
            pane: Some((EntityId::from(10_u64), 8)),
            files_context: 9,
            close_epoch: 3,
        };
        let mut attachments = Attachments::default();
        assert!(attachments.attach(owner, AiContextKind::Selection, "选区雪\nmarker".into()));
        assert!(!attachments.attach(owner, AiContextKind::Selection, "must-not-overwrite".into()));
        let mut other = owner;
        other.pane = Some((EntityId::from(11_u64), 8));
        assert!(!attachments.matches_owner(other));
        assert!(!attachments.attach(other, AiContextKind::Visible, "wrong-pane".into()));
        assert!(attachments.attach(owner, AiContextKind::Visible, "visible fixture".into()));
        assert!(!attachments.matches_owner(Owner {
            pane: Some((EntityId::from(10_u64), 9)),
            ..owner
        }));
        assert!(!attachments.matches_owner(Owner {
            close_epoch: 4,
            ..owner
        }));
        for format in [ApiFormat::OpenaiCompatible, ApiFormat::Anthropic] {
            let mut raw = Raw {
                format,
                endpoint: "https://fixture.invalid/v1".into(),
                model: "fixture".into(),
                question: "test question".into(),
                context: "manual fixture".into(),
                attachments: attachments.clone(),
            };
            let prepared = raw.prepare().unwrap();
            let current = prepared.current_user_content().unwrap();
            let blocks = current
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect::<Vec<_>>();
            assert_eq!(blocks.len(), 3);
            assert_eq!(blocks[0]["content"], "manual fixture");
            assert_eq!(blocks[1]["title"], AiContextKind::Selection.label());
            assert_eq!(blocks[1]["content"], "选区雪\nmarker");
            assert_eq!(blocks[2]["title"], AiContextKind::Visible.label());
            assert_eq!(blocks[2]["content"], "visible fixture");
            assert!(
                current.ends_with("test question")
                    && !current.contains("wrong-pane")
                    && !current.contains("must-not-overwrite")
            );
            let reviewed = raw.clone();
            let ticket = Rc::new(());
            let rev = raw.attachments.revision;
            assert!(raw.attachments.remove(AiContextKind::Selection));
            assert!(raw.attachments.revision > rev);
            assert_eq!(raw.context, "manual fixture");
            assert!(!review_identity_matches(
                &ticket, &ticket, owner, owner, &reviewed, &raw, false
            ));
            assert_ne!(raw.prepare().unwrap().body(), prepared.body());
            assert!(raw.attachments.clear());
            assert!(raw.attachments.owner.is_none());
            assert!(
                raw.prepare()
                    .unwrap()
                    .current_user_content()
                    .unwrap()
                    .contains("manual fixture")
            );
        }
    }

    #[::core::prelude::v1::test]
    fn retained_nonce_stamp_and_owner_cannot_be_reused_and_all_blocks_reviewed() {
        let owner = Owner {
            tab: Some(TabId(12)),
            pane: Some((EntityId::from(20_u64), 4)),
            files_context: 3,
            close_epoch: 2,
        };
        let mut terminal = terminal_runtime::Terminal::new(terminal_runtime::Viewport::new(20, 3));
        terminal.feed(b"primary harmless");
        let stamp = terminal.frame().grid_stamp().unwrap();
        let binding = RetainedBinding {
            nonce: Rc::new(()),
            owner,
            revision: 9,
            offered: RetainedOffer {
                generation: 4,
                stamp,
            },
        };
        assert!(binding.matches(&binding.clone(), 4));
        assert!(!binding.matches(&binding.clone(), 5));
        let mut stale = binding.clone();
        stale.nonce = Rc::new(());
        assert!(!binding.matches(&stale, 4));
        let mut stale = binding.clone();
        stale.owner.pane = Some((EntityId::from(21_u64), 4));
        assert!(!binding.matches(&stale, 4));
        let mut stale = binding.clone();
        stale.revision += 1;
        assert!(!binding.matches(&stale, 4));
        terminal.feed(b" updated");
        let mut stale = binding.clone();
        stale.offered.stamp = terminal.frame().grid_stamp().unwrap();
        assert!(!binding.matches(&stale, 4));
        let mut attachments = Attachments::default();
        for (kind, text) in [
            (AiContextKind::Selection, "selected"),
            (AiContextKind::Visible, "visible"),
            (
                AiContextKind::Connection,
                "label fixture; user@host.invalid:22",
            ),
        ] {
            assert!(attachments.attach(owner, kind, text.into()));
        }
        let retained = ContextBlock::new(
            "主屏当前保留输出（截取尾部）".into(),
            "retained-tail".into(),
        )
        .unwrap();
        assert!(attachments.attach_block(owner, AiContextKind::Retained, retained));
        assert!(!attachments.attach(owner, AiContextKind::Retained, "duplicate".into()));
        for format in [ApiFormat::OpenaiCompatible, ApiFormat::Anthropic] {
            let raw = Raw {
                format,
                endpoint: "https://fixture.invalid/v1".into(),
                model: "fixture".into(),
                question: "question".into(),
                context: "manual fixture".into(),
                attachments: attachments.clone(),
            };
            let prepared = raw.prepare().unwrap();
            let current = prepared.current_user_content().unwrap();
            let blocks = current
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect::<Vec<_>>();
            assert_eq!(blocks.len(), 5);
            assert_eq!(blocks[0]["content"], "manual fixture");
            assert_eq!(blocks[1]["content"], "selected");
            assert_eq!(blocks[2]["content"], "visible");
            assert_eq!(blocks[3]["title"], "主屏当前保留输出（截取尾部）");
            assert_eq!(blocks[3]["content"], "retained-tail");
            assert_eq!(blocks[4]["content"], "label fixture; user@host.invalid:22");
        }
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
            attachments: Attachments::default(),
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
