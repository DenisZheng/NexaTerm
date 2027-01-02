//! User-authored local snippets. Copy or explicit reviewed single-pane queue
//! admission only; no capture, broadcast, automatic shell action or replay.
use super::multi_exec::{SingleCommandTarget, receipt_label};
use super::*;
use crate::localization::{self as i18n, UiMessage as M, tr};
use session_core::profiles::ui_preferences::Locale;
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
fn operation_notice(copy_requested: bool, completed: bool) -> M {
    match (copy_requested, completed) {
        (_, false) => M::CommandOperationIncomplete,
        (true, true) => M::CommandCopyRequested,
        (false, true) => M::CommandOperationSuccess,
    }
}

struct Editor {
    expected: Option<SavedSnippet>,
    conflict: bool,
    favorite: bool,
    original_command: Option<(String, String)>,
    ai_origin: bool,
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
    // Remains inert even if this exact modal is hidden and re-presented.
    ai_seeded: bool,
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
        self.invalidate_owner_transition(window);
        self.advance_files_context();
        self.profiles.invalidate_organizer_drag();
        let owner = cx.weak_entity();
        let target = self.active_single_command_target(cx);
        let view = self
            .command_panel
            .take()
            .map(|p| p.view)
            .unwrap_or_else(|| cx.new(|cx| LibraryView::new(owner, window, cx)));
        let _ = self.present_command_library(view, target, false, window, cx);
    }

    /// Only a newly prepared local editor may accept the reviewed AI text.
    /// Opening a hidden ordinary library draft is not an AI handoff.
    pub(super) fn open_ai_snippet_draft(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.command_panel.is_some()
            || !self.can_open_command_library(window, cx)
            || !CommandLibrary::ai_draft_eligible(&text)
        {
            return false;
        }
        let owner = cx.weak_entity();
        let view = cx.new(|cx| LibraryView::new(owner, window, cx));
        let seeded = view.update(cx, |v, cx| v.seed_ai(text, window, cx));
        if !seeded || !self.can_open_command_library(window, cx) {
            return false;
        }
        // The AI caller retires Files context only after actual presentation
        // and successful clearing of the old receipt. Failure leaves the
        // prior owner/revision intact.
        self.present_command_library(view, None, true, window, cx)
    }

    pub(super) fn discard_uncommitted_ai_snippet_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .command_panel
            .as_ref()
            .is_some_and(|p| p.view.read(cx).ai_seeded)
            && let Some(p) = self.command_panel.take()
            && !p.closed.get()
        {
            window.close_dialog_by_id(p.dialog, cx);
        }
    }

    fn present_command_library(
        &mut self,
        view: Entity<LibraryView>,
        target: Option<SingleCommandTarget>,
        new_ai: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let closed = Rc::new(Cell::new(false));
        view.update(cx, |v, cx| {
            v.presented = closed.clone();
            v.send_target = if v.ai_seeded { None } else { target };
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
                .title(tr(cx, M::CommandLibraryTitle))
                .width(px(720.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(div().h(px(520.)).child(child.clone()))
                .on_close(move |_, _, _| on_closed.set(true))
        });
        if new_ai
            && (closed.get()
                || !window.is_window_active()
                || !window.has_active_dialog(cx)
                || cx.has_active_drag())
        {
            if !closed.get() {
                window.close_dialog_by_id(dialog, cx);
            }
            return false;
        }
        self.command_panel = Some(CommandPanel {
            view,
            dialog,
            closed,
            reopen_announced: false,
        });
        cx.notify();
        true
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
                v.notice = Some(tr(cx, M::CommandHiddenDraft));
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
            v.notice = Some(tr(cx, M::CommandCloseDraft));
            cx.notify();
        });
        cx.notify();
        false
    }
}

impl LibraryView {
    fn new(owner: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::CommandSearch)));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::Name)));
        let command = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(5)
                .placeholder(tr(cx, M::CommandText))
        });
        let description = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(2)
                .placeholder(tr(cx, M::CommandDescription))
        });
        let group =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::CommandGroupField)));
        let tags = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(2)
                .placeholder(tr(cx, M::CommandTags))
        });
        let rename =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::CommandNewGroupName)));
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
        let notice = store.is_none().then_some(tr(cx, M::CommandReadFailed));
        Self {
            owner,
            send_target: None,
            ai_seeded: false,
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
            ai_origin: false,
        });
        self.title.read(cx).focus_handle(cx).focus(window, cx);
        self.changed(cx);
    }
    /// The history panel has already consumed its exact current reveal and
    /// re-read the row. This creates a new unsaved snippet, not a send or
    /// clipboard action. Leave old target/admission metadata in history.
    fn seed_history_snippet(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(window, cx)
            || self.editor.is_some()
            || self.ai_seeded
            || self.store.is_none()
            || text.chars().count() > session_core::command_library::MAX_COMMAND_CHARS
            || CommandText::new(&text, false).is_none()
        {
            return;
        }
        self.edit(None, window, cx);
        if self.editor.is_none() {
            return;
        }
        // Do not carry an old sender target into a conversion flow. A
        // future send needs a new ordinary reviewed library presentation.
        self.send_target = None;
        self.command
            .update(cx, |state, cx| state.set_value(text.as_str(), window, cx));
        self.group
            .update(cx, |state, cx| state.set_value("", window, cx));
        let shown = self.command.read(cx).value().to_string();
        if let Some(editor) = self.editor.as_mut() {
            editor.original_command = Some((shown, text));
        }
        self.notice = Some(tr(cx, M::HistoryNewSnippetPolicy));
        self.changed(cx);
    }

    fn seed_ai(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.editor.is_some()
            || self.store.is_none()
            || !CommandLibrary::ai_draft_eligible(&text)
        {
            return false;
        }
        self.command
            .update(cx, |i, cx| i.set_value(text.as_str(), window, cx));
        // All other fields come from a fresh view, never from model text,
        // existing metadata, selected group, provider or terminal history.
        if self.command.read(cx).value() != text
            || !self.title.read(cx).value().is_empty()
            || !self.description.read(cx).value().is_empty()
            || !self.group.read(cx).value().is_empty()
            || !self.tags.read(cx).value().is_empty()
        {
            return false;
        }
        self.ai_seeded = true;
        self.editor = Some(Editor {
            expected: None,
            conflict: false,
            favorite: false,
            original_command: None,
            ai_origin: true,
        });
        self.changed(cx);
        true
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
            tr(cx, M::CommandReloaded)
        } else {
            tr(cx, M::CommandReloadFailed)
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
        let editor = self.editor.as_ref().unwrap();
        let result = if editor.ai_origin {
            if editor.expected.is_some() || !CommandLibrary::ai_draft_eligible(&input.command) {
                self.notice = Some(tr(cx, M::AiSuggestionSnippetInvalid));
                self.changed(cx);
                return;
            }
            store.create_ai_reviewed(input)
        } else {
            match &editor.expected {
                Some(row) => store.update(row, input),
                None => store.create(input),
            }
        };
        if result.is_ok() {
            self.scope.focus(window, cx);
            self.editor = None;
            self.notice = Some(tr(cx, M::CommandSaved));
        } else {
            self.notice = Some(tr(cx, M::CommandSaveFailed));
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
            && !self.ai_seeded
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
        if self.ai_seeded || self.send_target.as_ref() != Some(target) {
            self.notice = Some(tr(cx, M::CommandTargetChanged));
            return;
        }
        let Some(command) = CommandText::new(&row.content().command, append_enter) else {
            self.notice = Some(tr(cx, M::CommandSingleLineOnly));
            return;
        };
        let Some(store) = self.store.as_mut() else {
            return;
        };
        if store.reload().is_err() || !row_is_current(store, row) {
            self.notice = Some(tr(cx, M::CommandSnippetChanged));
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
        self.notice = Some(tr(
            cx,
            operation_notice(matches!(expected, Confirm::Copy(_)), result.is_ok()),
        ));
        cx.notify();
    }
}

fn localized_queue_receipt(receipt: QueueReceipt, locale: Locale) -> &'static str {
    if locale == Locale::SimplifiedChinese {
        return receipt_label(receipt);
    }
    match receipt {
        QueueReceipt::Queued => "Queued (remote result unknown)",
        QueueReceipt::Stale => "Not queued: connection generation changed",
        QueueReceipt::NotConnected => "Not queued: connection unavailable",
        QueueReceipt::Full => "Not queued: send queue full",
        QueueReceipt::Closed => "Not queued: transport closed",
        QueueReceipt::InputBusy => "Not queued: input or authentication in progress",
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
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .track_focus(&self.scope)
            .child(div().text_xs().child(tr(cx, M::CommandLibraryPolicy)))
            .children(self.notice.map(|n| div().text_sm().child(n)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("cmd-reload")
                            .small()
                            .label(tr(cx, M::CommandReload))
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.live(w, cx) {
                                    this.reload(cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("cmd-history")
                            .small()
                            .label(if self.history.is_some() {
                                tr(cx, M::CommandReturnLibrary)
                            } else {
                                tr(cx, M::CommandHistory)
                            })
                            .disabled(editing || self.ai_seeded)
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.live(w, cx) && this.editor.is_none() && !this.ai_seeded {
                                    let opening = this.history.is_none();
                                    this.scope.focus(w, cx);
                                    this.changed(cx);
                                    if opening {
                                        this.history = Some(HistoryPanel::open());
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("cmd-close")
                            .small()
                            .label(tr(cx, M::CommandClose))
                            .disabled(editing)
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.live(w, cx) && this.editor.is_none() {
                                    this.close_requested = true;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(self.send_target.as_ref().map(|t| {
                div()
                    .text_xs()
                    .child(format!("{}: {}", tr(cx, M::CommandTargetFrozen), t.label()))
            }))
            .children(self.last_send.as_ref().map(|r| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().child(format!(
                        "{} {} · {} · {} {} · {}",
                        tr(cx, M::CommandSnippet),
                        r.title.escape_debug(),
                        r.target,
                        r.byte_count,
                        tr(cx, M::CommandBytes),
                        if r.append_enter {
                            tr(cx, M::CommandAppendCr)
                        } else {
                            tr(cx, M::CommandNoCr)
                        }
                    )))
                    .child(
                        div()
                            .text_xs()
                            .child(localized_queue_receipt(r.queue, i18n::active(cx).effective)),
                    )
                    .children(r.usage_saved.map(|ok| {
                        div().text_xs().child(if ok {
                            tr(cx, M::CommandUsageUpdated)
                        } else {
                            tr(cx, M::CommandUsageFailed)
                        })
                    }))
                    .children(r.history.map(|notice| div().text_xs().child(notice)))
            }))
            .child(if let Some(panel) = &self.history {
                panel.render(cx).into_any_element()
            } else if let Some(editor) = &self.editor {
                div()
                    .id("command-editor-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(editor.ai_origin, |d| {
                        d.child(div().text_xs().child(tr(cx, M::AiSuggestionSnippetEditor)))
                    })
                    .child(Input::new(&self.title))
                    .child(Textarea::new(&self.command))
                    .child(Textarea::new(&self.description))
                    .child(Input::new(&self.group))
                    .child(Textarea::new(&self.tags))
                    .child(
                        Button::new("cmd-fav-edit")
                            .small()
                            .selected(editor.favorite)
                            .label(tr(cx, M::Favorite))
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.live(w, cx) {
                                    if let Some(e) = &mut this.editor {
                                        e.favorite = !e.favorite;
                                    }
                                    this.changed(cx);
                                }
                            })),
                    )
                    .when(editor.conflict, |d| {
                        d.child(tr(cx, M::CommandConflict)).child(
                            Button::new("cmd-save-as")
                                .small()
                                .label(tr(cx, M::CommandNewDraft))
                                .on_click(cx.listener(|this, _, w, cx| {
                                    if this.live(w, cx) {
                                        if let Some(e) = &mut this.editor {
                                            e.expected = None;
                                            e.conflict = false;
                                        }
                                        this.changed(cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("cmd-save")
                            .small()
                            .label(tr(cx, M::Save))
                            .disabled(editor.conflict)
                            .on_click(cx.listener(|this, _, w, cx| this.save(w, cx))),
                    )
                    .child(
                        Button::new("cmd-discard")
                            .small()
                            .label(if self.discard_review {
                                tr(cx, M::CommandConfirmDiscard)
                            } else {
                                tr(cx, M::CommandDiscard)
                            })
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.live(w, cx) {
                                    if this.discard_review {
                                        this.scope.focus(w, cx);
                                        this.editor = None;
                                    }
                                    this.discard_review = !this.discard_review;
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element()
            } else if let Some(confirm) = self.confirm.clone() {
                let text = match &confirm {
                    Confirm::Row(r) => format!(
                        "{}: {}\n{}",
                        tr(cx, M::Delete),
                        r.content().title,
                        r.content().command
                    ),
                    Confirm::Copy(r) => format!(
                        "{}: {}\n{:?}",
                        tr(cx, M::CommandCopyExact),
                        r.content().title,
                        r.content().command
                    ),
                    Confirm::Send(r, t, enter) => format!(
                        "{}: {}\n{}: {}\n{}: {:?}\n{}\n{}",
                        tr(cx, M::CommandActualSendOnce),
                        t.label(),
                        tr(cx, M::CommandSnippet),
                        r.content().title.escape_debug(),
                        tr(cx, M::CommandEscapedText),
                        r.content().command,
                        if *enter {
                            tr(cx, M::CommandAppendOneCr)
                        } else {
                            tr(cx, M::CommandNoCr)
                        },
                        tr(cx, M::CommandSendOnceWarning)
                    ),
                    Confirm::Group(p) | Confirm::Rename(p, _) => format!(
                        "{} · {} {}\n{}",
                        p.name(),
                        p.members().len(),
                        tr(cx, M::CommandGroupRecords),
                        p.members()
                            .iter()
                            .map(|r| format!("{} (ID={})", r.content().title, r.id().as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ),
                };
                let record_confirm = confirm.clone();
                let send = matches!(confirm, Confirm::Send(..));
                let label = match &confirm {
                    Confirm::Copy(_) => tr(cx, M::CommandConfirmCopy),
                    Confirm::Send(..) => tr(cx, M::CommandConfirmSend),
                    Confirm::Rename(_, _) => tr(cx, M::CommandConfirmGroupRename),
                    _ => tr(cx, M::ConfirmDelete),
                };
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(match &confirm {
                        Confirm::Rename(_, n) => {
                            Some(div().child(format!("{}: {n}", tr(cx, M::CommandNewGroup))))
                        }
                        _ => None,
                    })
                    .child(
                        div()
                            .id("cmd-review")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .child(text),
                    )
                    .child(
                        Button::new("cmd-accept")
                            .small()
                            .label(label)
                            .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                                if !send || !event.is_keyboard() {
                                    this.execute(&confirm, false, w, cx)
                                }
                            })),
                    )
                    .when(send, |d| {
                        d.child(
                            Button::new("cmd-accept-history")
                                .small()
                                .label(tr(cx, M::CommandRecordHistory))
                                .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                                    if !event.is_keyboard() {
                                        this.execute(&record_confirm, true, w, cx);
                                    }
                                })),
                        )
                        .child(div().text_xs().child(tr(cx, M::CommandHistoryWarning)))
                    })
                    .child(
                        Button::new("cmd-cancel")
                            .small()
                            .label(tr(cx, M::Cancel))
                            .on_click(cx.listener(|this, _, _, cx| this.changed(cx))),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(Input::new(&self.search))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                Button::new("cmd-new")
                                    .small()
                                    .label(tr(cx, M::CommandNewSnippet))
                                    .disabled(self.store.is_none())
                                    .on_click(cx.listener(|this, _, w, cx| this.edit(None, w, cx))),
                            )
                            .child(
                                Button::new("cmd-favorites")
                                    .small()
                                    .selected(self.favorites)
                                    .label(tr(cx, M::CommandFavoritesOnly))
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        if this.live(w, cx) {
                                            this.favorites = !this.favorites;
                                            this.changed(cx);
                                        }
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("cmd-group-list")
                            .max_h(px(85.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(
                                std::iter::once(None)
                                    .chain(std::iter::once(Some(String::new())))
                                    .chain(groups.into_iter().map(Some))
                                    .enumerate()
                                    .map(|(idx, g)| {
                                        let name =
                                            g.as_deref().map_or(tr(cx, M::CommandAll), |v| {
                                                if v.is_empty() {
                                                    tr(cx, M::Ungrouped)
                                                } else {
                                                    v
                                                }
                                            });
                                        Button::new(SharedString::from(format!("cmd-group-{idx}")))
                                            .small()
                                            .selected(self.filter == g)
                                            .label(name.to_owned())
                                            .on_click(cx.listener(move |this, _, w, cx| {
                                                if this.live(w, cx) {
                                                    this.filter = g.clone();
                                                    this.changed(cx);
                                                }
                                            }))
                                    }),
                            ),
                    )
                    .children(plan.map(|p| {
                        let delete = p.clone();
                        div()
                            .flex()
                            .gap_1()
                            .child(Input::new(&self.rename))
                            .child(
                                Button::new("cmd-rename-group")
                                    .small()
                                    .label(tr(cx, M::CommandRenameGroup))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.live(w, cx) {
                                            this.scope.focus(w, cx);
                                            this.confirm = Some(Confirm::Rename(
                                                p.clone(),
                                                this.rename.read(cx).value().to_string(),
                                            ));
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("cmd-delete-group")
                                    .small()
                                    .label(tr(cx, M::CommandDeleteGroup))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        if this.live(w, cx) {
                                            this.scope.focus(w, cx);
                                            this.confirm = Some(Confirm::Group(delete.clone()));
                                            cx.notify();
                                        }
                                    })),
                            )
                    }))
                    .child(
                        div()
                            .id("cmd-list")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(rows.into_iter().map(|r| {
                                let id = r.id().as_str().to_owned();
                                let c = r.content();
                                let a = r.clone();
                                let b = r.clone();
                                let d = r.clone();
                                let send = r.clone();
                                let execute = r.clone();
                                let sendable = self.send_target.is_some()
                                    && CommandText::new(&c.command, false).is_some();
                                div()
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .p_1()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().child(format!(
                                        "{}{} · {}",
                                        if c.favorite { "★ " } else { "" },
                                        c.title,
                                        if c.group.is_empty() {
                                            tr(cx, M::Ungrouped)
                                        } else {
                                            &c.group
                                        }
                                    )))
                                    .child(div().text_xs().truncate().child(c.command.clone()))
                                    .child(
                                        div()
                                            .flex()
                                            .gap_1()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "cmd-edit-{id}"
                                                )))
                                                .small()
                                                .label(tr(cx, M::Edit))
                                                .on_click(cx.listener(move |this, _, w, cx| {
                                                    this.edit(Some(a.clone()), w, cx)
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "cmd-copy-{id}"
                                                )))
                                                .small()
                                                .label(tr(cx, M::CommandCopyText))
                                                .on_click(cx.listener(move |this, _, w, cx| {
                                                    if this.live(w, cx) {
                                                        this.scope.focus(w, cx);
                                                        this.confirm =
                                                            Some(Confirm::Copy(b.clone()));
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "cmd-send-{id}"
                                                )))
                                                .small()
                                                .label(tr(cx, M::CommandSendText))
                                                .disabled(!sendable)
                                                .on_click(cx.listener(move |this, _, w, cx| {
                                                    this.prepare_send(&send, false, w, cx)
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "cmd-send-enter-{id}"
                                                )))
                                                .small()
                                                .label(tr(cx, M::CommandSendEnter))
                                                .disabled(!sendable)
                                                .on_click(cx.listener(move |this, _, w, cx| {
                                                    this.prepare_send(&execute, true, w, cx)
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "cmd-delete-{id}"
                                                )))
                                                .small()
                                                .label(tr(cx, M::DeleteEllipsis))
                                                .on_click(cx.listener(move |this, _, w, cx| {
                                                    if this.live(w, cx) {
                                                        this.scope.focus(w, cx);
                                                        this.confirm =
                                                            Some(Confirm::Row(d.clone()));
                                                        cx.notify();
                                                    }
                                                })),
                                            ),
                                    )
                            })),
                    )
                    .into_any_element()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CommandLibrary, Locale, QueueReceipt, SnippetInput, localized_queue_receipt, row_is_current,
    };
    #[test]
    fn english_queue_receipt_remains_unknown_not_success() {
        assert_eq!(
            localized_queue_receipt(QueueReceipt::Queued, Locale::English),
            "Queued (remote result unknown)"
        );
        for failed in [
            QueueReceipt::Stale,
            QueueReceipt::NotConnected,
            QueueReceipt::Full,
            QueueReceipt::Closed,
            QueueReceipt::InputBusy,
        ] {
            assert!(localized_queue_receipt(failed, Locale::English).starts_with("Not queued"));
        }
    }
    #[test]
    fn clipboard_dispatch_is_not_a_confirmed_system_write() {
        assert_eq!(
            super::operation_notice(true, true).text(Locale::SimplifiedChinese),
            "已请求复制；请先核对粘贴内容，未更新时重新确认复制。不执行命令。"
        );
        assert_eq!(
            super::operation_notice(true, true).text(Locale::English),
            "Copy requested; verify pasted text, and confirm copy again if unchanged. No command is executed."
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
