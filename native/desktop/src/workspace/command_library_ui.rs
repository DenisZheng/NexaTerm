//! User-authored local snippets. Copy or explicit reviewed single-pane queue
//! admission only; no capture, broadcast, automatic shell action or replay.
use super::multi_exec::{SingleCommandTarget, receipt_label};
use super::*;
mod history;
use gpui_kit::component::{
    WindowExt,
    dialog::{DialogEntrance, DialogId},
    input::{Input, InputEvent, Textarea, TextareaState},
};
use history::HistoryPanel;
use session_core::{
    command_library::{CommandLibrary, SavedSnippet, SnippetGroupPlan, SnippetInput},
    multi_exec::{CommandText, QueueReceipt},
};
use std::{cell::Cell, rc::Rc};

pub(super) struct CommandPanel {
    view: Entity<LibraryView>,
    dialog: DialogId,
    closed: Rc<Cell<bool>>,
    reopen_announced: bool,
}

#[derive(Clone, Eq, PartialEq)]
enum Confirm {
    Row(SavedSnippet),
    Group(SnippetGroupPlan),
    Rename(SnippetGroupPlan, String),
    Copy(SavedSnippet),
    Send(SavedSnippet, SingleCommandTarget, bool),
}

struct SendReceipt {
    target: String,
    title: String,
    byte_count: usize,
    append_enter: bool,
    queue: QueueReceipt,
    usage_saved: Option<bool>,
    history: Option<&'static str>,
}

fn record_queued_usage(
    store: &mut CommandLibrary,
    row: &SavedSnippet,
    queue: QueueReceipt,
) -> Option<bool> {
    (queue == QueueReceipt::Queued).then(|| store.mark_used(row).is_ok())
}

fn row_is_current(store: &CommandLibrary, row: &SavedSnippet) -> bool {
    store.get(row.id()) == Some(row)
}

// GPUI's platform clipboard write API returns no OS write receipt.
fn operation_notice(copy_requested: bool, completed: bool) -> &'static str {
    match (copy_requested, completed) {
        (_, false) => "操作未完成；请重新读取后再审核。",
        (true, true) => "已请求复制；请先核对粘贴内容，未更新时重新确认复制。不执行命令。",
        (false, true) => "操作成功。",
    }
}

struct Editor {
    expected: Option<SavedSnippet>,
    conflict: bool,
    favorite: bool,
    original_command: Option<(String, String)>,
}

// Widget normalization (e.g. CRLF) must not rewrite a saved command when
// only its metadata changes. Once text differs, use the explicit draft.
fn command_text(current: String, original: Option<&(String, String)>) -> String {
    original
        .filter(|(shown, _)| shown == &current)
        .map_or(current, |(_, raw)| raw.clone())
}

pub(super) struct LibraryView {
    owner: WeakEntity<Workspace>,
    send_target: Option<SingleCommandTarget>,
    last_send: Option<SendReceipt>,
    store: Option<CommandLibrary>,
    history: Option<HistoryPanel>,
    scope: FocusHandle,
    search: Entity<InputState>,
    title: Entity<InputState>,
    command: Entity<TextareaState>,
    description: Entity<TextareaState>,
    group: Entity<InputState>,
    tags: Entity<TextareaState>,
    rename: Entity<InputState>,
    filter: Option<String>,
    favorites: bool,
    editor: Option<Editor>,
    confirm: Option<Confirm>,
    notice: Option<&'static str>,
    discard_review: bool,
    close_requested: bool,
    presented: Rc<Cell<bool>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub(super) fn can_open_command_library(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        if self.launcher_panel_open()
            || self.ai_ui.panel_open()
            || self.vault_ui.panel_open()
            || self.display_settings.panel_open()
        {
            return false;
        }
        if let Some(panel) = &self.command_panel {
            // Recover the existing local draft even if an unrelated terminal
            // has changed state while its modal was dismissed. No new session
            // is opened and no terminal bytes are read or written here.
            return panel.closed.get()
                && self.closing.is_none()
                && window.is_window_active()
                && !window.has_active_dialog(cx)
                && !cx.has_active_drag();
        }
        self.closing.is_none()
            && self.close_notice.is_none()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && !self.choosing_transfer_path
            && self.quick_search.is_none()
            && self.multi_exec.is_none()
            && self.profiles.selection_idle()
            && self.serial.is_none()
            && !self.wsl_selecting()
            && self.grow.is_none()
            && self.moving.is_none()
            && self.snapshot_panel.is_none()
            && self.monitor_panel.is_none()
            && !self.forwarding.panel_open()
            && !self.group_connect.preview_open()
            && !self.group_connect.has_active_attempt()
            && window.is_window_active()
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && !self.profiles.search_composing(cx)
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
    }
    pub(super) fn open_command_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_command_library(window, cx) {
            return;
        }
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let owner = cx.weak_entity();
        let target = self.active_single_command_target(cx);
        let view = self
            .command_panel
            .take()
            .map(|p| p.view)
            .unwrap_or_else(|| cx.new(|cx| LibraryView::new(owner, window, cx)));
        let closed = Rc::new(Cell::new(false));
        view.update(cx, |v, cx| {
            v.presented = closed.clone();
            v.send_target = target;
            v.changed(cx);
        });
        let on_closed = closed.clone();
        let initial = Cell::new(true);
        let child = view.clone();
        let dialog = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                let v = child.read(cx);
                let field = if v.editor.is_some() {
                    &v.title
                } else {
                    &v.search
                };
                field.read(cx).focus_handle(cx).focus(window, cx);
            }
            let on_closed = on_closed.clone();
            dialog
                .title("命令库 · 本地片段")
                .width(px(720.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(div().h(px(520.)).child(child.clone()))
                .on_close(move |_, _, _| on_closed.set(true))
        });
        self.command_panel = Some(CommandPanel {
            view,
            dialog,
            closed,
            reopen_announced: false,
        });
        cx.notify();
    }
    pub(super) fn poll_command_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .command_panel
            .as_ref()
            .is_some_and(|p| p.view.read(cx).close_requested)
        {
            let p = self.command_panel.take().unwrap();
            if !p.closed.get() {
                window.close_dialog_by_id(p.dialog, cx);
            }
            window.blur(cx);
            cx.notify();
        } else if let Some(p) = self.command_panel.as_mut()
            && p.closed.get()
            && !p.reopen_announced
        {
            p.reopen_announced = true;
            p.view.update(cx, |v, cx| {
                v.changed(cx);
                v.notice = Some("命令库已隐藏，草稿仍保留；请从工具栏重新打开。");
                cx.notify();
            });
            cx.notify();
        }
    }
    /// The reading LibraryView is currently mutably borrowed. Check modal
    /// identity and presentation token without reading it again.
    fn queue_library_send(
        &mut self,
        source: EntityId,
        presented: &Rc<Cell<bool>>,
        target: &SingleCommandTarget,
        command: &CommandText,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> QueueReceipt {
        if self.closing.is_some()
            || self.close_notice.is_some()
            || self.shown_editor.is_some()
            || self.pending_editor.is_some()
            || self.multi_exec.is_some()
            || self.group_connect.has_active_attempt()
            || self.quick_search.is_some()
            || !window.is_window_active()
            || cx.has_active_drag()
            || self.command_panel.as_ref().is_none_or(|p| {
                p.view.entity_id() != source || !Rc::ptr_eq(&p.closed, presented) || p.closed.get()
            })
        {
            return QueueReceipt::Stale;
        }
        self.queue_single_command(target, command, cx)
    }

    pub(super) fn invalidate_command_review(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &self.command_panel {
            p.view.update(cx, |v, cx| v.changed(cx));
        }
    }
    pub(super) fn guard_command_library_close(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(p) = &self.command_panel else {
            return true;
        };
        p.view.update(cx, |v, cx| {
            v.changed(cx);
            v.notice = Some("请先保存或明确放弃草稿，再关闭命令库和窗口。");
            cx.notify();
        });
        cx.notify();
        false
    }
}

impl LibraryView {
    fn new(owner: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx
            .new(|cx| InputState::new(window, cx).placeholder("搜索名称、命令、说明、分组、标签"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("名称"));
        let command = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(5)
                .placeholder("命令文本")
        });
        let description = cx.new(|cx| TextareaState::new(window, cx).rows(2).placeholder("说明"));
        let group = cx.new(|cx| InputState::new(window, cx).placeholder("分组（空为未分组）"));
        let tags = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(2)
                .placeholder("标签，每行一个")
        });
        let rename = cx.new(|cx| InputState::new(window, cx).placeholder("组的新名称"));
        let scope = cx.focus_handle();
        let mut subscriptions = Vec::new();
        for field in [&search, &title, &group, &rename] {
            subscriptions.push(
                cx.subscribe(field, |this: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.changed(cx);
                    }
                }),
            );
        }
        for field in [&command, &description, &tags] {
            subscriptions.push(
                cx.subscribe(field, |this: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.changed(cx);
                    }
                }),
            );
        }
        subscriptions
            .push(cx.on_focus_out(&scope, window, |this: &mut Self, _, _, cx| this.changed(cx)));
        subscriptions.push(
            cx.observe_window_activation(window, |this: &mut Self, window, cx| {
                if !window.is_window_active() {
                    this.changed(cx);
                }
            }),
        );
        let store = CommandLibrary::open().ok();
        let notice = store
            .is_none()
            .then_some("读取失败，原文件已保留。请修复后重新读取。");
        Self {
            owner,
            send_target: None,
            last_send: None,
            store,
            history: None,
            scope,
            search,
            title,
            command,
            description,
            group,
            tags,
            rename,
            filter: None,
            favorites: false,
            editor: None,
            confirm: None,
            notice,
            discard_review: false,
            close_requested: false,
            presented: Rc::new(Cell::new(false)),
            _subscriptions: subscriptions,
        }
    }
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.confirm = None;
        self.history = None;
        self.discard_review = false;
        cx.notify();
    }
    fn live(&self, window: &Window, cx: &App) -> bool {
        !self.close_requested
            && !self.presented.get()
            && window.is_window_active()
            && !cx.has_active_drag()
            && self.scope.contains_focused(window, cx)
            && [&self.search, &self.title, &self.group, &self.rename]
                .iter()
                .all(|i| !i.read(cx).is_composing())
            && [&self.command, &self.description, &self.tags]
                .iter()
                .all(|i| !i.read(cx).is_composing())
    }
    fn edit(&mut self, row: Option<SavedSnippet>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(window, cx)
            || self.editor.is_some()
            || self.store.is_none()
            || row
                .as_ref()
                .is_some_and(|r| self.store.as_ref().and_then(|s| s.get(r.id())) != Some(r))
        {
            return;
        }
        let c = row.as_ref().map(SavedSnippet::content);
        self.title.update(cx, |i, cx| {
            i.set_value(c.map_or("", |v| v.title.as_str()), window, cx)
        });
        self.command.update(cx, |i, cx| {
            i.set_value(c.map_or("", |v| v.command.as_str()), window, cx)
        });
        self.description.update(cx, |i, cx| {
            i.set_value(
                c.and_then(|v| v.description.as_deref()).unwrap_or(""),
                window,
                cx,
            )
        });
        self.group.update(cx, |i, cx| {
            i.set_value(
                c.map_or(self.filter.as_deref().unwrap_or(""), |v| v.group.as_str()),
                window,
                cx,
            )
        });
        self.tags.update(cx, |i, cx| {
            i.set_value(c.map_or(String::new(), |v| v.tags.join("\n")), window, cx)
        });
        let favorite = c.is_some_and(|v| v.favorite);
        let original_command =
            c.map(|v| (self.command.read(cx).value().to_string(), v.command.clone()));
        self.editor = Some(Editor {
            expected: row,
            favorite,
            conflict: false,
            original_command,
        });
        self.title.read(cx).focus_handle(cx).focus(window, cx);
        self.changed(cx);
    }
    fn input(&self, cx: &App) -> Option<SnippetInput> {
        let editor = self.editor.as_ref()?;
        Some(SnippetInput {
            title: self.title.read(cx).value().to_string(),
            command: command_text(
                self.command.read(cx).value().to_string(),
                editor.original_command.as_ref(),
            ),
            description: Some(self.description.read(cx).value().to_string()),
            group: self.group.read(cx).value().to_string(),
            tags: self
                .tags
                .read(cx)
                .value()
                .lines()
                .map(str::to_owned)
                .collect(),
            favorite: editor.favorite,
        })
    }
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.confirm = None;
        self.discard_review = false;
        let loaded = match &mut self.store {
            Some(s) => s.reload(),
            None => CommandLibrary::open().map(|s| self.store = Some(s)),
        };
        if let Some(e) = &mut self.editor {
            e.conflict = loaded.is_err()
                || e.expected
                    .as_ref()
                    .is_some_and(|r| self.store.as_ref().and_then(|s| s.get(r.id())) != Some(r));
        }
        self.notice = Some(if loaded.is_ok() {
            "已重新读取；草稿仍保留。"
        } else {
            "重新读取失败；原文件和草稿仍保留。"
        });
        cx.notify();
    }
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(window, cx) || self.editor.as_ref().is_none_or(|e| e.conflict) {
            return;
        }
        let Some(input) = self.input(cx) else {
            return;
        };
        let Some(store) = &mut self.store else {
            return;
        };
        let result = match &self.editor.as_ref().unwrap().expected {
            Some(row) => store.update(row, input),
            None => store.create(input),
        };
        if result.is_ok() {
            self.scope.focus(window, cx);
            self.editor = None;
            self.notice = Some("已保存。");
        } else {
            self.notice = Some("保存失败；草稿保留。请检查内容、容量或重新读取外部修改。");
        }
        self.changed(cx);
    }
    fn prepare_send(
        &mut self,
        row: &SavedSnippet,
        append_enter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.live(window, cx)
            && self.editor.is_none()
            && CommandText::new(&row.content().command, append_enter).is_some()
            && let Some(target) = self.send_target.clone()
        {
            self.scope.focus(window, cx);
            self.confirm = Some(Confirm::Send(row.clone(), target, append_enter));
            cx.notify();
        }
    }

    fn execute_send(
        &mut self,
        row: &SavedSnippet,
        target: &SingleCommandTarget,
        append_enter: bool,
        record: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.send_target.as_ref() != Some(target) {
            self.notice = Some("发送目标已变化，未入队。");
            return;
        }
        let Some(command) = CommandText::new(&row.content().command, append_enter) else {
            self.notice =
                Some("只允许不含控制字符的单行 UTF-8 命令，最多4096字节；此片段只能复制。");
            return;
        };
        let Some(store) = self.store.as_mut() else {
            return;
        };
        if store.reload().is_err() || !row_is_current(store, row) {
            self.notice = Some("原片段已变化，未入队。请重新读取后审核。");
            return;
        }
        let source = cx.entity_id();
        let presented = self.presented.clone();
        let (queue, history) = self
            .owner
            .upgrade()
            .map_or((QueueReceipt::Stale, None), |owner| {
                owner.update(cx, |workspace, cx| {
                    let queue = workspace
                        .queue_library_send(source, &presented, target, &command, window, cx);
                    let history = target.record_history(
                        &workspace.command_history_stamp,
                        record,
                        &row.content().command,
                        append_enter,
                        queue,
                    );
                    (queue, history)
                })
            });
        let usage_saved = record_queued_usage(store, row, queue);
        self.last_send = Some(SendReceipt {
            target: target.label().into(),
            title: row.content().title.clone(),
            byte_count: row.content().command.len() + usize::from(append_enter),
            append_enter,
            queue,
            usage_saved,
            history,
        });
        self.notice = None;
    }

    fn execute(
        &mut self,
        expected: &Confirm,
        record: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live(window, cx)
            || self.editor.is_some()
            || self.history.is_some()
            || self.confirm.as_ref() != Some(expected)
        {
            return;
        }
        // Consume the reviewed action before a possible queue operation;
        // duplicate callbacks cannot send twice.
        self.confirm = None;
        if let Confirm::Send(row, target, append_enter) = expected {
            self.execute_send(row, target, *append_enter, record, window, cx);
            cx.notify();
            return;
        }
        let Some(s) = &mut self.store else {
            return;
        };
        let result = match expected {
            Confirm::Row(r) => s.delete(r),
            Confirm::Group(p) => s.delete_group(p),
            Confirm::Rename(p, n) => s.rename_group(p, n),
            Confirm::Copy(r) => s.reload().and_then(|()| {
                if !row_is_current(s, r) {
                    return Err(std::io::Error::other("changed"));
                }
                cx.write_to_clipboard(ClipboardItem::new_string(r.content().command.clone()));
                Ok(())
            }),
            Confirm::Send(..) => unreachable!("handled before ordinary store actions"),
        };
        if result.is_ok() && matches!(expected, Confirm::Group(_) | Confirm::Rename(_, _)) {
            self.filter = None;
        }
        self.notice = Some(operation_notice(
            matches!(expected, Confirm::Copy(_)),
            result.is_ok(),
        ));
        cx.notify();
    }
}

impl Render for LibraryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let editing = self.editor.is_some();
        let groups = self
            .store
            .as_ref()
            .map(|s| {
                s.groups()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let rows = self
            .store
            .as_ref()
            .and_then(|s| {
                s.search(
                    &self.search.read(cx).value(),
                    self.filter.as_deref(),
                    self.favorites,
                )
                .ok()
            })
            .map(|v| v.into_iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let plan = self
            .filter
            .as_ref()
            .and_then(|g| self.store.as_ref()?.plan_group(g).ok());
        div().size_full().flex().flex_col().gap_2().track_focus(&self.scope)
            .child(div().text_xs().child("仅保存主动录入的普通文本（本地明文 JSON）；不要保存口令。复制或明确审核后仅向固定 SSH 窗格发送一次；不会自动执行、广播或采集终端历史。"))
            .children(self.notice.map(|n|div().text_sm().child(n)))
            .child(div().flex().gap_2()
                .child(Button::new("cmd-reload").small().label("重新读取").on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx){this.reload(cx);}})))
                .child(Button::new("cmd-history").small().label(if self.history.is_some() {"返回命令库"} else {"本地发送历史"}).disabled(editing)
                    .on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx)&&this.editor.is_none(){
                        let opening=this.history.is_none();this.scope.focus(w,cx);this.changed(cx);
                        if opening{ this.history=Some(HistoryPanel::open()); } cx.notify();
                    }})))
                .child(Button::new("cmd-close").small().label("关闭命令库").disabled(editing).on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx)&&this.editor.is_none(){this.close_requested=true;cx.notify();}}))))
            .children(self.send_target.as_ref().map(|t| div().text_xs().child(format!("已固定发送目标（切换/重连后须重新打开）：{}",t.label()))))
            .children(self.last_send.as_ref().map(|r| div().flex().flex_col().gap_1()
                .child(div().text_xs().child(format!("片段 {} · {} · {} 字节 · {}",r.title.escape_debug(),r.target,r.byte_count,if r.append_enter {"末尾追加 CR"} else {"不追加 CR"})))
                .child(div().text_xs().child(receipt_label(r.queue)))
                .children(r.usage_saved.map(|ok| div().text_xs().child(if ok {"使用次数已更新。"} else {"已入队；使用次数保存失败，绝不重发。"})))
                .children(r.history.map(|notice| div().text_xs().child(notice)))))

            .child(if let Some(panel)=&self.history {
                panel.render(cx).into_any_element()
            } else if let Some(editor)=&self.editor {
                div().id("command-editor-scroll").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_2()
                    .child(Input::new(&self.title)).child(Textarea::new(&self.command)).child(Textarea::new(&self.description))
                    .child(Input::new(&self.group)).child(Textarea::new(&self.tags))
                    .child(Button::new("cmd-fav-edit").small().selected(editor.favorite).label("收藏")
                        .on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx){if let Some(e)=&mut this.editor{e.favorite = !e.favorite;}this.changed(cx);}})))
                    .when(editor.conflict,|d|d.child("原记录已变更；草稿不能覆盖。请保留文本，或明确另存为新片段。")
                        .child(Button::new("cmd-save-as").small().label("转换为新片段草稿").on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx){if let Some(e)=&mut this.editor {e.expected=None;e.conflict=false;}this.changed(cx);}}))))
                    .child(Button::new("cmd-save").small().label("保存").disabled(editor.conflict).on_click(cx.listener(|this,_,w,cx|this.save(w,cx))))
                    .child(Button::new("cmd-discard").small().label(if self.discard_review{"确认放弃整份草稿"}else{"放弃草稿…"})
                        .on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx){if this.discard_review{this.scope.focus(w,cx);this.editor=None;}this.discard_review = !this.discard_review;cx.notify();}})))
                    .into_any_element()
            } else if let Some(confirm)=self.confirm.clone() {
                let text=match &confirm {
                    Confirm::Row(r)=>format!("删除：{}\n{}",r.content().title,r.content().command),
                    Confirm::Copy(r)=>format!("复制原样文本（以下转义显示）：{}\n{:?}",r.content().title,r.content().command),
                    Confirm::Send(r,t,enter)=>format!("明确发送一次到：{}\n片段：{}\n文本（转义显示）：{:?}\n{}\n注意：这是实际终端原始字节，即使不追加CR，远端程序也可能立即处理；入队不代表执行成功。",t.label(),r.content().title.escape_debug(),r.content().command,if *enter {"末尾追加一个 CR"} else {"不追加 CR"}),
                    Confirm::Group(p)|Confirm::Rename(p,_)=>format!("{} · {} 条\n{}",p.name(),p.members().len(),p.members().iter().map(|r|format!("{} (ID={})",r.content().title,r.id().as_str())).collect::<Vec<_>>().join("\n")),
                };
                let record_confirm=confirm.clone();
                let send=matches!(confirm,Confirm::Send(..));
                let label=match &confirm{Confirm::Copy(_)=>"确认复制",Confirm::Send(..)=>"确认仅向该窗格入队一次",Confirm::Rename(_,_)=>"确认重命名整组",_=>"确认删除"};
                div().flex_1().flex().flex_col().gap_2()
                    .children(match &confirm{Confirm::Rename(_,n)=>Some(div().child(format!("新组名：{n}"))),_=>None})
                    .child(div().id("cmd-review").flex_1().min_h(px(0.)).overflow_y_scroll().child(text))
                    .child(Button::new("cmd-accept").small().label(label).on_click(cx.listener(move |this,event:&ClickEvent,w,cx|{
                        if !send || !event.is_keyboard(){this.execute(&confirm,false,w,cx)}
                    })))
                    .when(send,|d|d.child(Button::new("cmd-accept-history").small().label("确认入队并保存本地明文历史")
                        .on_click(cx.listener(move |this,event:&ClickEvent,w,cx|{
                            if !event.is_keyboard(){ this.execute(&record_confirm,true,w,cx); }
                        })))
                        .child(div().text_xs().child("默认不记录；选择明文历史将保存命令和实际入队身份。不要保存密码或令牌。")))
                    .child(Button::new("cmd-cancel").small().label("取消").on_click(cx.listener(|this,_,_,cx|this.changed(cx))))
                    .into_any_element()
            } else {
                div().flex_1().min_h(px(0.)).flex().flex_col().gap_2()
                    .child(Input::new(&self.search))
                    .child(div().flex().gap_1()
                        .child(Button::new("cmd-new").small().label("新建片段").disabled(self.store.is_none()).on_click(cx.listener(|this,_,w,cx|this.edit(None,w,cx))))
                        .child(Button::new("cmd-favorites").small().selected(self.favorites).label("仅收藏").on_click(cx.listener(|this,_,w,cx|{if this.live(w,cx){this.favorites = !this.favorites;this.changed(cx);}}))))
                    .child(div().id("cmd-group-list").max_h(px(85.)).overflow_y_scroll().flex().flex_wrap().gap_1()
                        .children(std::iter::once(None).chain(std::iter::once(Some(String::new()))).chain(groups.into_iter().map(Some)).enumerate().map(|(idx,g)|{
                            let name=g.as_deref().map_or("全部",|v|if v.is_empty(){"未分组"}else{v});
                            Button::new(SharedString::from(format!("cmd-group-{idx}"))).small().selected(self.filter==g).label(name.to_owned())
                                .on_click(cx.listener(move|this,_,w,cx|{if this.live(w,cx){this.filter=g.clone();this.changed(cx);}}))
                        })))
                    .children(plan.map(|p|{
                        let delete=p.clone();
                        div().flex().gap_1().child(Input::new(&self.rename))
                            .child(Button::new("cmd-rename-group").small().label("重命名组…").on_click(cx.listener(move|this,_,w,cx|{if this.live(w,cx){this.scope.focus(w,cx);this.confirm=Some(Confirm::Rename(p.clone(),this.rename.read(cx).value().to_string()));cx.notify();}})))
                            .child(Button::new("cmd-delete-group").small().label("删除整组…").on_click(cx.listener(move|this,_,w,cx|{if this.live(w,cx){this.scope.focus(w,cx);this.confirm=Some(Confirm::Group(delete.clone()));cx.notify();}})))
                    }))
                    .child(div().id("cmd-list").flex_1().min_h(px(0.)).overflow_y_scroll().flex().flex_col().gap_1()
                        .children(rows.into_iter().map(|r|{
                            let id=r.id().as_str().to_owned();let c=r.content();let a=r.clone();let b=r.clone();let d=r.clone();let send=r.clone();let execute=r.clone();
                            let sendable=self.send_target.is_some()&&CommandText::new(&c.command,false).is_some();
                            div().border_b_1().border_color(cx.theme().border).p_1().flex().flex_col().gap_1()
                                .child(div().child(format!("{}{} · {}",if c.favorite{"★ "}else{""},c.title,if c.group.is_empty(){"未分组"}else{&c.group})))
                                .child(div().text_xs().truncate().child(c.command.clone()))
                                .child(div().flex().gap_1()
                                    .child(Button::new(SharedString::from(format!("cmd-edit-{id}"))).small().label("编辑").on_click(cx.listener(move|this,_,w,cx|this.edit(Some(a.clone()),w,cx))))
                                    .child(Button::new(SharedString::from(format!("cmd-copy-{id}"))).small().label("复制文本…").on_click(cx.listener(move|this,_,w,cx|{if this.live(w,cx){this.scope.focus(w,cx);this.confirm=Some(Confirm::Copy(b.clone()));cx.notify();}})))
                                    .child(Button::new(SharedString::from(format!("cmd-send-{id}"))).small().label("发送文本…").disabled(!sendable).on_click(cx.listener(move|this,_,w,cx|{this.prepare_send(&send,false,w,cx)})))
                                    .child(Button::new(SharedString::from(format!("cmd-send-enter-{id}"))).small().label("发送并回车…").disabled(!sendable).on_click(cx.listener(move|this,_,w,cx|{this.prepare_send(&execute,true,w,cx)})))
                                    .child(Button::new(SharedString::from(format!("cmd-delete-{id}"))).small().label("删除…").on_click(cx.listener(move|this,_,w,cx|{if this.live(w,cx){this.scope.focus(w,cx);this.confirm=Some(Confirm::Row(d.clone()));cx.notify();}}))))
                        })))
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{CommandLibrary, SnippetInput, row_is_current};
    #[test]
    fn clipboard_dispatch_is_not_a_confirmed_system_write() {
        assert_eq!(
            super::operation_notice(true, true),
            "已请求复制；请先核对粘贴内容，未更新时重新确认复制。不执行命令。"
        );
        assert_ne!(
            super::operation_notice(true, true),
            super::operation_notice(false, true)
        );
        assert_eq!(
            super::operation_notice(true, false),
            super::operation_notice(false, false)
        );
    }

    #[test]
    fn unchanged_widget_text_preserves_exact_original() {
        let original = ("  foo\n".to_owned(), "  foo\r\n".to_owned());
        assert_eq!(
            super::command_text(original.0.clone(), Some(&original)),
            original.1
        );
        assert_eq!(
            super::command_text("new\n".into(), Some(&original)),
            "new\n"
        );
    }
    #[test]
    fn reviewed_copy_rejects_an_external_revision_after_reload() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("command-snippets.json");
        let mut displayed = CommandLibrary::at(path.clone()).unwrap();
        let input = SnippetInput {
            title: "固定测试".into(),
            command: "  printf test\r\n".into(),
            description: None,
            group: "fixture".into(),
            tags: vec![],
            favorite: false,
        };
        let old = displayed.create(input.clone()).unwrap();
        assert!(row_is_current(&displayed, &old));
        let mut external = CommandLibrary::at(path).unwrap();
        let mut edited = input;
        edited.command = "printf updated".into();
        let new = external.update(&old, edited).unwrap();
        displayed.reload().unwrap();
        assert!(!row_is_current(&displayed, &old));
        assert!(row_is_current(&displayed, &new));
    }
    #[::core::prelude::v1::test]
    fn usage_metadata_only_counts_an_actual_queue_receipt_once() {
        use session_core::multi_exec::{CommandText, QueueReceipt};
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("command-snippets.json");
        let mut store = CommandLibrary::at(path.clone()).unwrap();
        let row = store
            .create(SnippetInput {
                title: "synthetic".into(),
                command: "  echo fixture  ".into(),
                description: None,
                group: "fixture".into(),
                tags: vec![],
                favorite: false,
            })
            .unwrap();
        for outcome in [
            QueueReceipt::Stale,
            QueueReceipt::NotConnected,
            QueueReceipt::Full,
            QueueReceipt::Closed,
            QueueReceipt::InputBusy,
        ] {
            assert_eq!(super::record_queued_usage(&mut store, &row, outcome), None);
            assert_eq!(store.get(row.id()).unwrap().use_count(), 0);
        }
        assert_eq!(
            super::record_queued_usage(&mut store, &row, QueueReceipt::Queued),
            Some(true)
        );
        assert_eq!(store.get(row.id()).unwrap().use_count(), 1);
        assert_eq!(
            super::record_queued_usage(&mut store, &row, QueueReceipt::Queued),
            Some(false)
        );
        assert_eq!(store.get(row.id()).unwrap().use_count(), 1);
        assert!(!row_is_current(&store, &row));
        let latest = store.get(row.id()).unwrap().clone();
        let mut external = CommandLibrary::at(path).unwrap();
        external.delete(&latest).unwrap();
        // The queue receipt already occurred; stale metadata update does not
        // resurrect or re-send the command, and remains visibly unrecorded.
        assert_eq!(
            super::record_queued_usage(&mut store, &latest, QueueReceipt::Queued),
            Some(false)
        );
        store.reload().unwrap();
        assert!(store.get(row.id()).is_none());
        assert!(CommandText::new("  echo fixture  ", false).is_some());
        assert!(CommandText::new("echo a\necho b", false).is_none());
        assert!(CommandText::new("echo a\r", true).is_none());
    }
}
