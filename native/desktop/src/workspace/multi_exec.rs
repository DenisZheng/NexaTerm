//! One-shot command sender. Nothing hooks ordinary typing, paste or IME input.
//! The reviewed target set is actual pane entities + connection generations,
//! never saved-profile IDs, title strings or the currently focused target.
use super::*;
use crate::shortcut_runtime;
use gpui_kit::component::{
    WindowExt,
    dialog::{DialogEntrance, DialogId},
    input::{InputEvent, Textarea, TextareaState},
};
use session_core::profiles::ui_preferences::shortcuts::{ActionId, Focus, Invocation};
use session_core::{
    ai_suggestions::eligible_draft_text,
    multi_exec::{CommandText, MAX_COMMAND_BYTES, MAX_TARGETS, QueueReceipt},
    profiles::{
        ProfileId,
        command_history::{HistoryStore, SessionStamp, Source, Target},
    },
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Eq, PartialEq)]
struct Origin {
    tab: Option<TabId>,
    pane: Option<(EntityId, u64)>,
    files_context: u64,
    close_epoch: u64,
}

#[derive(Clone, Eq, PartialEq)]
struct TargetRow {
    tab: TabId,
    owner: EntityId,
    generation: u64,
    label: String,
    saved_profile: Option<ProfileId>,
}

/// One frozen active connected SSH pane. Command library never broadens this
/// into a roster or re-resolves by title/profile after review.
#[derive(Clone, Eq, PartialEq)]
pub(super) struct SingleCommandTarget {
    origin: Origin,
    row: TargetRow,
}
impl SingleCommandTarget {
    pub(super) fn label(&self) -> &str {
        &self.row.label
    }
    pub(super) fn record_history(
        &self,
        stamp: &SessionStamp,
        opt_in: bool,
        text: &str,
        append_enter: bool,
        receipt: QueueReceipt,
    ) -> Option<&'static str> {
        record_history(
            stamp,
            opt_in,
            Source::LibrarySnippet,
            text,
            append_enter,
            std::slice::from_ref(&(self.row.clone(), receipt)),
            HistoryStore::open,
        )
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Snapshot {
    revision: u64,
    text: String,
    targets: Vec<TargetRow>,
}

impl Snapshot {
    fn reviewable(&self, append_enter: bool) -> bool {
        !self.targets.is_empty()
            && self.targets.len() <= MAX_TARGETS
            && !self.targets.iter().enumerate().any(|(i, row)| {
                self.targets[..i]
                    .iter()
                    .any(|previous| previous.owner == row.owner)
            })
            && CommandText::new(&self.text, append_enter).is_some()
    }

    fn matches(&self, current: &Self, composing: bool) -> bool {
        !composing && self == current
    }

    fn targets_match(&self, roster: &[TargetRow], current: &[TargetRow]) -> bool {
        self.targets
            .iter()
            .all(|row| roster.contains(row) && current.contains(row))
    }
}

/// Initial local draft only; no reviewed target set, history, or queue
/// capability. The AI route never broadens to the full current roster.
struct SenderSeed {
    roster: Vec<TargetRow>,
    snapshot: Snapshot,
    ai_origin: bool,
}
impl SenderSeed {
    fn ordinary(roster: Vec<TargetRow>) -> Self {
        Self {
            roster,
            snapshot: Snapshot {
                revision: 0,
                text: String::new(),
                targets: Vec::new(),
            },
            ai_origin: false,
        }
    }
    fn ai(
        target: &SingleCommandTarget,
        current: Option<&SingleCommandTarget>,
        existing_receipt: bool,
        text: String,
    ) -> Option<Self> {
        if existing_receipt || current != Some(target) || !eligible_draft_text(&text) {
            return None;
        }
        Some(Self {
            roster: vec![target.row.clone()],
            snapshot: Snapshot {
                revision: 0,
                text,
                targets: Vec::new(),
            },
            ai_origin: true,
        })
    }
}
fn origin_policy(ai_origin: bool, record: bool, text: &str) -> bool {
    !ai_origin || (!record && eligible_draft_text(text))
}

#[derive(Clone)]
struct Review {
    snapshot: Snapshot,
    append_enter: bool,
    token: Rc<()>,
}

impl Review {
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.token, &other.token)
            && self.append_enter == other.append_enter
            && self.snapshot == other.snapshot
    }
}

pub(super) struct Receipt {
    deliveries: Vec<(TargetRow, QueueReceipt)>,
    byte_count: usize,
    append_enter: bool,
    history: Option<&'static str>,
}

pub(super) struct Draft {
    token: Rc<()>,
    origin: Origin,
    scope: FocusHandle,
    roster: Vec<TargetRow>,
    dialog: DialogId,
    closed: Rc<Cell<bool>>,
    retired: Rc<Cell<bool>>,
    child: Entity<SenderView>,
    ai_origin: bool,
}

struct SenderView {
    owner: WeakEntity<Workspace>,
    token: Rc<()>,
    input: Entity<TextareaState>,
    scope: FocusHandle,
    roster: Vec<TargetRow>,
    selected: Vec<TargetRow>,
    ai_origin: bool,
    revision: u64,
    review: Option<Review>,
    retired: Rc<Cell<bool>>,
    notice: Option<&'static str>,
    _lifecycle: [Subscription; 2],
}

fn record_history(
    stamp: &SessionStamp,
    opt_in: bool,
    source: Source,
    text: &str,
    append_enter: bool,
    deliveries: &[(TargetRow, QueueReceipt)],
    open: impl FnOnce() -> std::io::Result<HistoryStore>,
) -> Option<&'static str> {
    if !opt_in {
        return None;
    }
    if !deliveries.iter().any(|(_, r)| *r == QueueReceipt::Queued) {
        return Some("没有实际入队，未保存历史。");
    }
    let result = (|| {
        let mut store = open()?;
        let exact = deliveries
            .iter()
            .map(|(row, receipt)| {
                Target::new(
                    stamp,
                    row.tab.0,
                    row.owner.as_u64(),
                    row.generation,
                    row.saved_profile.clone(),
                )
                .map(|target| (target, *receipt))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        store.record(true, source, text.to_owned(), append_enter, exact)
    })();
    Some(match result {
        Ok(Some(_)) => "已保存本次实际入队的本地明文记录。",
        Ok(None) => "没有实际入队，未保存历史。",
        Err(_) => "入队回执有效；历史保存失败，绝不重新发送。",
    })
}

impl Workspace {
    fn multi_exec_origin(&self, cx: &App) -> Origin {
        Origin {
            tab: self.active_tab,
            pane: self
                .active_pane()
                .map(|p| (p.entity_id(), p.read(cx).quick_search_generation())),
            files_context: self.files_context,
            close_epoch: self.close_epoch,
        }
    }

    fn multi_exec_surface_clear(&self, cx: &App) -> bool {
        if self.macro_ui.panel_open() {
            return false;
        }
        self.profiles_visible()
            && self.profiles.selection_idle()
            && self.allows_open_connection()
            && self.shown_editor.is_none()
            && self.pending_editor.is_none()
            && self.close_notice.is_none()
            && !self.choosing_transfer_path
            && self.quick_search.is_none()
            && !self.profiles.search_composing(cx)
            && self
                .active_pane()
                .is_none_or(|p| p.read(cx).quick_search_allowed())
    }

    fn multi_exec_roster(&self, cx: &App) -> Vec<TargetRow> {
        self.tabs
            .iter()
            .flat_map(|tab| {
                tab.panes.iter().enumerate().filter_map(|(index, pane)| {
                    let (generation, user, address) = pane.read(cx).multi_exec_endpoint()?;
                    let slot = ['A', 'B', 'C', 'D'][tab.pane_slot(index)];
                    Some(TargetRow {
                        tab: tab.id,
                        owner: pane.entity_id(),
                        generation,
                        saved_profile: pane.read(cx).saved_origin().map(|row| row.id.clone()),
                        // Always distinguish same-profile panes and expose the
                        // actual authenticated endpoint, not just a friendly name.
                        label: format!(
                            "标签 {} · 窗格 {slot} · {} · {}@{} · 代次 {generation}",
                            tab.id.0,
                            tab.title.escape_debug(),
                            user.escape_debug(),
                            address.escape_debug()
                        ),
                    })
                })
            })
            .collect()
    }

    pub(super) fn active_single_command_target(&self, cx: &App) -> Option<SingleCommandTarget> {
        let origin = self.multi_exec_origin(cx);
        let tab = origin.tab?;
        let (owner, generation) = origin.pane?;
        let row = self
            .multi_exec_roster(cx)
            .into_iter()
            .find(|r| r.tab == tab && r.owner == owner && r.generation == generation)?;
        Some(SingleCommandTarget { origin, row })
    }

    /// Same queue admission used by MultiExec, but exactly the reviewed active
    /// live pane only. All higher-level dialog/row checks precede this call.
    pub(super) fn queue_single_command(
        &mut self,
        target: &SingleCommandTarget,
        command: &CommandText,
        cx: &mut Context<Self>,
    ) -> QueueReceipt {
        if self.active_single_command_target(cx).as_ref() != Some(target) {
            return QueueReceipt::Stale;
        }
        let Some(pane) = self.active_pane() else {
            return QueueReceipt::Stale;
        };
        if pane.entity_id() != target.row.owner {
            return QueueReceipt::Stale;
        }
        pane.update(cx, |pane, cx| {
            pane.queue_multi_exec(target.row.generation, command, cx)
        })
    }

    pub(super) fn can_open_multi_exec(&self, window: &mut Window, cx: &mut App) -> bool {
        self.multi_exec.is_none()
            && self.multi_exec_surface_clear(cx)
            && window.is_window_active()
            && !cx.has_active_drag()
            && !window.has_active_dialog(cx)
            && (self.multi_exec_receipt.is_some() || !self.multi_exec_roster(cx).is_empty())
    }

    pub(super) fn open_multi_exec(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_multi_exec(window, cx) {
            return;
        }
        let seed = SenderSeed::ordinary(self.multi_exec_roster(cx));
        let _ = self.present_multi_exec(seed, window, cx);
    }

    /// Explicit AI review hands off an inert local draft. Caller parks the
    /// AI panel only during this same synchronous presentation and restores
    /// it if admission fails. No existing draft or receipt is replaced.
    pub(super) fn open_ai_command_draft(
        &mut self,
        target: &SingleCommandTarget,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_open_multi_exec(window, cx) {
            return false;
        }
        let current = self.active_single_command_target(cx);
        let Some(seed) = SenderSeed::ai(
            target,
            current.as_ref(),
            self.multi_exec_receipt.is_some(),
            text,
        ) else {
            return false;
        };
        self.present_multi_exec(seed, window, cx)
    }

    fn present_multi_exec(
        &mut self,
        seed: SenderSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_open_multi_exec(window, cx) {
            return false;
        }
        let SenderSeed {
            roster,
            snapshot,
            ai_origin,
        } = seed;
        let origin = self.multi_exec_origin(cx);
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(2)
                .placeholder("输入单行命令文本")
        });
        if ai_origin {
            input.update(cx, |i, cx| i.set_value(snapshot.text.as_str(), window, cx));
            if input.read(cx).value() != snapshot.text {
                return false;
            }
        }
        self.profiles.invalidate_organizer_drag();
        let token = Rc::new(());
        let retired = Rc::new(Cell::new(false));
        let closed = Rc::new(Cell::new(false));
        let scope = cx.focus_handle();
        let owner = cx.weak_entity();
        let child = cx.new(|cx| {
            let subscription = cx.subscribe(
                &input,
                |this: &mut SenderView, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.changed();
                        cx.notify();
                    }
                },
            );
            // If focus leaves this actual modal (including another overlay),
            // returning later must not revive a previously reviewed action.
            let focus_out = cx.on_focus_out(&scope, window, |this: &mut SenderView, _, _, cx| {
                this.retired.set(true);
                this.review = None;
                cx.notify();
            });
            SenderView {
                owner,
                token: token.clone(),
                input: input.clone(),
                scope: scope.clone(),
                roster: roster.clone(),
                selected: snapshot.targets,
                ai_origin,
                revision: snapshot.revision,
                review: None,
                retired: retired.clone(),
                notice: None,
                _lifecycle: [subscription, focus_out],
            }
        });
        let on_closed = closed.clone();
        let initial = Cell::new(true);
        let child_for_dialog = child.clone();
        let input_for_dialog = input.clone();
        let scope_for_dialog = scope.clone();
        let receipt_open = self.multi_exec_receipt.is_some();
        self.invalidate_owner_transition(window);
        let dialog = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                if receipt_open {
                    scope_for_dialog.focus(window, cx);
                } else {
                    input_for_dialog.read(cx).focus_handle(cx).focus(window, cx);
                }
            }
            let on_closed = on_closed.clone();
            dialog
                .title("MultiExec · 单次发送")
                .width(px(650.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(div().h(px(490.)).child(child_for_dialog.clone()))
                .on_close(move |_, _, _| on_closed.set(true))
        });
        // An immediately dismissed/retired modal or source change is a
        // failed AI handoff, not a reason to discard the prior AI receipt.
        if ai_origin
            && (closed.get()
                || retired.get()
                || origin != self.multi_exec_origin(cx)
                || !roster
                    .iter()
                    .all(|row| self.multi_exec_roster(cx).contains(row)))
        {
            if !closed.get() {
                window.close_dialog_by_id(dialog, cx);
            }
            return false;
        }
        self.multi_exec = Some(Draft {
            token,
            origin,
            scope,
            roster,
            dialog,
            closed,
            retired,
            child,
            ai_origin,
        });
        cx.notify();
        true
    }

    pub(super) fn invalidate_multi_exec(&mut self, cx: &mut Context<Self>) {
        if let Some(draft) = self.multi_exec.as_ref()
            && !draft.retired.replace(true)
        {
            draft.child.update(cx, |this, cx| {
                this.review = None;
                cx.notify();
            });
            cx.notify();
        }
    }

    pub(super) fn poll_multi_exec(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.multi_exec.as_ref() else {
            return;
        };
        if draft.closed.get() {
            self.multi_exec = None;
            cx.notify();
        } else if !window.is_window_active()
            || draft.origin != self.multi_exec_origin(cx)
            || !self.multi_exec_surface_clear(cx)
            || {
                let selected = &draft.child.read(cx).selected;
                !selected.is_empty() && {
                    let current = self.multi_exec_roster(cx);
                    selected.iter().any(|row| !current.contains(row))
                }
            }
        {
            self.invalidate_multi_exec(cx);
        }
    }

    fn multi_exec_view(&self, token: &Rc<()>, window: &Window, cx: &App) -> Option<&Draft> {
        self.multi_exec.as_ref().filter(|draft| {
            Rc::ptr_eq(&draft.token, token)
                && !draft.closed.get()
                && window.is_window_active()
                && draft.scope.contains_focused(window, cx)
        })
    }

    fn multi_exec_presentation_live(&self, token: &Rc<()>, window: &Window, cx: &App) -> bool {
        self.multi_exec.as_ref().is_some_and(|draft| {
            Rc::ptr_eq(&draft.token, token)
                && !draft.closed.get()
                && !draft.retired.get()
                && window.is_window_active()
                && !cx.has_active_drag()
                && draft.origin == self.multi_exec_origin(cx)
                && self.multi_exec_surface_clear(cx)
        })
    }

    fn multi_exec_live(&self, token: &Rc<()>, window: &Window, cx: &App) -> Option<&Draft> {
        self.multi_exec_view(token, window, cx)
            .filter(|_| self.multi_exec_presentation_live(token, window, cx))
    }

    fn close_multi_exec(&mut self, token: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        // The exact modal may be retired and have lost its input focus. A
        // non-sending close must remain available (old token cannot close a
        // newly opened modal).
        if window.is_window_active()
            && self
                .multi_exec
                .as_ref()
                .is_some_and(|draft| Rc::ptr_eq(&draft.token, token) && !draft.closed.get())
        {
            self.close_multi_exec_on_window_close(window, cx);
        }
    }

    pub(super) fn close_multi_exec_on_window_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.multi_exec.is_some() {
            self.invalidate_owner_transition(window);
        }
        if let Some(draft) = self.multi_exec.take() {
            let restore = !draft.retired.replace(true)
                && draft.origin == self.multi_exec_origin(cx)
                && self.multi_exec_surface_clear(cx)
                && window.is_window_active();
            if !draft.closed.get() {
                window.close_dialog_by_id(draft.dialog, cx);
            }
            if !restore && !window.has_active_dialog(cx) {
                // Do not restore old terminal focus into a changed tab/pane.
                window.blur(cx);
            }
            cx.notify();
        }
    }

    fn acknowledge_multi_exec(
        &mut self,
        token: &Rc<()>,
        receipt: &Rc<Receipt>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.multi_exec_view(token, window, cx).is_none()
            || self
                .multi_exec_receipt
                .as_ref()
                .is_none_or(|current| !Rc::ptr_eq(current, receipt))
        {
            return false;
        }
        self.multi_exec_receipt = None;
        cx.notify();
        true
    }

    /// Entire selected set must still be identical before *any* queueing.
    /// Worker retirement between that preflight and try_send is a per-pane
    /// failure; the result records each actual admission, not remote delivery.
    fn send_multi_exec(
        &mut self,
        token: &Rc<()>,
        review: &Review,
        record: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(draft) = self.multi_exec_live(token, window, cx) else {
            return false;
        };
        if self.multi_exec_receipt.is_some()
            || !review.snapshot.reviewable(review.append_enter)
            || !origin_policy(draft.ai_origin, record, &review.snapshot.text)
        {
            return false;
        }
        let current = self.multi_exec_roster(cx);
        if !review.snapshot.targets_match(&draft.roster, &current) {
            return false;
        }
        let Some(command) = CommandText::new(&review.snapshot.text, review.append_enter) else {
            return false;
        };
        // Resolve exact entities rather than display names or saved profiles.
        let Some(panes) = review
            .snapshot
            .targets
            .iter()
            .map(|row| {
                self.tabs
                    .iter()
                    .find(|tab| tab.id == row.tab)?
                    .panes
                    .iter()
                    .find(|pane| pane.entity_id() == row.owner)
                    .cloned()
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let deliveries = review
            .snapshot
            .targets
            .iter()
            .cloned()
            .zip(panes)
            .map(|(row, pane)| {
                let result = pane.update(cx, |pane, cx| {
                    pane.queue_multi_exec(row.generation, &command, cx)
                });
                (row, result)
            })
            .collect::<Vec<_>>();
        let history = record_history(
            &self.command_history_stamp,
            record,
            Source::ExplicitSender,
            &review.snapshot.text,
            review.append_enter,
            &deliveries,
            HistoryStore::open,
        );
        self.multi_exec_receipt = Some(Rc::new(Receipt {
            deliveries,
            history,
            byte_count: review.snapshot.text.len() + usize::from(review.append_enter),
            append_enter: review.append_enter,
        }));
        cx.notify();
        true
    }
}

impl SenderView {
    fn changed(&mut self) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("MultiExec draft revision exhausted");
        self.review = None;
        self.notice = None;
    }

    fn snapshot(&self, cx: &App) -> Snapshot {
        let value = self.input.read(cx).value();
        Snapshot {
            revision: self.revision,
            text: if value.len() <= MAX_COMMAND_BYTES {
                value.to_string()
            } else {
                String::new()
            },
            targets: self.selected.clone(),
        }
    }

    fn live(&self, window: &Window, cx: &App) -> bool {
        !self.retired.get()
            && !self.input.read(cx).is_composing()
            && self.owner.upgrade().is_some_and(|owner| {
                owner
                    .read(cx)
                    .multi_exec_live(&self.token, window, cx)
                    .is_some()
                    && owner.read(cx).multi_exec_receipt.is_none()
            })
    }

    fn toggle_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.retired.get()
            || self.input.read(cx).is_composing()
            || !self.scope.contains_focused(window, cx)
        {
            return;
        }
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        // Same exact current dialog token and origin as the actual modal.
        // Closing a draft retires review; accepted queue receipts belong to
        // Workspace and are retained independently.
        if owner
            .read(cx)
            .multi_exec_live(&self.token, window, cx)
            .is_none()
        {
            return;
        }
        let invocation = shortcut_runtime::decide(
            cx,
            event,
            false,
            Focus::Workspace,
            &[ActionId::CommandSender],
        );
        match invocation {
            Some(Invocation::Run(ActionId::CommandSender)) => {
                cx.stop_propagation();
                let token = self.token.clone();
                owner.update(cx, |workspace, cx| {
                    workspace.close_multi_exec(&token, window, cx)
                });
            }
            Some(Invocation::Held(ActionId::CommandSender)) => cx.stop_propagation(),
            _ => {}
        }
    }

    fn toggle(
        &mut self,
        row: &TargetRow,
        displayed_revision: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.revision != displayed_revision
            || !self.live(window, cx)
            || !self.roster.contains(row)
        {
            return;
        }
        if let Some(index) = self.selected.iter().position(|target| target == row) {
            self.selected.remove(index);
        } else if self.selected.len() < MAX_TARGETS {
            self.selected.push(row.clone());
        } else {
            return;
        }
        self.changed();
        cx.notify();
    }

    fn prepare(
        &mut self,
        displayed: &Snapshot,
        append_enter: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live(window, cx)
            || !displayed.matches(&self.snapshot(cx), self.input.read(cx).is_composing())
            || !displayed.reviewable(append_enter)
            || !origin_policy(self.ai_origin, false, &displayed.text)
        {
            return;
        }
        self.review = Some(Review {
            snapshot: displayed.clone(),
            append_enter,
            token: Rc::new(()),
        });
        self.notice = None;
        cx.notify();
    }

    fn confirm(
        &mut self,
        displayed: &Review,
        record: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live(window, cx)
            || !origin_policy(self.ai_origin, record, &displayed.snapshot.text)
            || self
                .review
                .as_ref()
                .is_none_or(|review| !review.same(displayed))
            || !displayed
                .snapshot
                .matches(&self.snapshot(cx), self.input.read(cx).is_composing())
        {
            return;
        }
        // Consume before dispatch. There are no async completion callbacks
        // that could overwrite a later draft or receipt.
        self.changed();
        let accepted = self.owner.upgrade().is_some_and(|owner| {
            owner.update(cx, |workspace, cx| {
                workspace.send_multi_exec(&self.token, displayed, record, window, cx)
            })
        });
        if accepted {
            self.selected.clear();
            // Confirmation button disappears when receipt replaces the draft.
            // Keep the modal focus scope rather than focus a terminal.
            self.scope.focus(window, cx);
        } else {
            // An observed stale target must never silently rejoin, including
            // after a refresh/reconnect or a move to a different tab.
            self.retired.set(true);
            self.notice = Some("目标或工作区已变化，没有入队。请关闭后重新明确选择。");
        }
        // Keep the exact draft text until user changes/closes it; don't erase
        // or automatically send any residual text.
        cx.notify();
    }
}

pub(super) fn receipt_label(receipt: QueueReceipt) -> &'static str {
    match receipt {
        QueueReceipt::Queued => "已入队（远端结果未知）",
        QueueReceipt::Stale => "未入队：代次已变化",
        QueueReceipt::NotConnected => "未入队：连接不可用",
        QueueReceipt::Full => "未入队：发送队列已满",
        QueueReceipt::Closed => "未入队：传输已关闭",
        QueueReceipt::InputBusy => "未入队：正在输入或认证",
    }
}

impl Render for SenderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = self.owner.upgrade();
        let receipt = owner
            .as_ref()
            .and_then(|owner| owner.read(cx).multi_exec_receipt.clone());
        let scope_live = owner.as_ref().is_some_and(|owner| {
            owner
                .read(cx)
                .multi_exec_presentation_live(&self.token, window, cx)
        });
        let draft_live = scope_live && !self.retired.get();
        let snapshot = self.snapshot(cx);
        let ready = draft_live
            && !self.input.read(cx).is_composing()
            && snapshot.reviewable(false)
            && origin_policy(self.ai_origin, false, &snapshot.text);
        let revision = self.revision;
        let mut content = div().id("multi-exec-sender").size_full().flex().flex_col().gap_2().track_focus(&self.scope).capture_key_down(cx.listener(Self::toggle_shortcut))
            .child(div().text_xs().child("仅向明确选中的已连接 SSH 窗格发送一次。文本是原始终端输入；没有 shell 探针、括号粘贴包装或实时广播。"))
            .child(div().text_xs().child("请确认实际终端当前状态，勿输入密码。即使不添加回车，远端程序也可能立即处理输入。"));
        if self.ai_origin {
            content = content.child(div().text_xs().child(crate::localization::tr(
                cx,
                crate::localization::UiMessage::AiSenderDraftNotice,
            )));
        }
        if let Some(receipt) = receipt {
            let queued = receipt
                .deliveries
                .iter()
                .filter(|(_, result)| *result == QueueReceipt::Queued)
                .count();
            let total = receipt.deliveries.len();
            let exact = receipt.clone();
            content = content
                .child(div().text_sm().child(format!(
                    "本次入队：{queued}/{total} · 未入队 {} · {} 字节/目标 · {}",
                    total - queued,
                    receipt.byte_count,
                    if receipt.append_enter {
                        "末尾追加 CR"
                    } else {
                        "不追加 CR"
                    }
                )))
                .child(
                    div()
                        .text_xs()
                        .child("已入队不代表已经写到远端、命令已执行或执行成功。没有自动重试。"),
                )
                .children(receipt.history.map(|notice| div().text_xs().child(notice)))
                .child(
                    div()
                        .id("multi-exec-receipt-rows")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(receipt.deliveries.iter().map(|(row, result)| {
                            div()
                                .flex()
                                .flex_col()
                                .text_sm()
                                .child(row.label.clone())
                                .child(receipt_label(*result))
                        })),
                )
                .child(
                    Button::new("multi-exec-ack")
                        .small()
                        .label("已核对入队回执")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let accepted = this.owner.upgrade().is_some_and(|owner| {
                                owner.update(cx, |workspace, cx| {
                                    workspace.acknowledge_multi_exec(
                                        &this.token,
                                        &exact,
                                        window,
                                        cx,
                                    )
                                })
                            });
                            if accepted {
                                this.changed();
                                this.selected.clear();
                                // The editor is not mounted until the next
                                // render; retain focus inside the modal scope.
                                this.scope.focus(window, cx);
                                cx.notify();
                            }
                        })),
                );
        } else {
            let shown_no_enter = snapshot.clone();
            let shown_enter = snapshot.clone();
            content = content
                .child(div().text_sm().child(format!(
                    "选中 {} / 最多 {MAX_TARGETS} 个实际窗格（打开时的连接快照）",
                    self.selected.len()
                )))
                .child(
                    div()
                        .id("multi-exec-targets")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(self.roster.iter().map(|row| {
                            let target = row.clone();
                            let selected = self.selected.contains(row);
                            div().flex().items_center().gap_2()
                                .child(Button::new(("multi-exec-target", row.owner.as_u64()))
                                    .small().ghost().selected(selected).disabled(!draft_live)
                                    .label(if selected { "☑ 已选" } else { "☐ 选择" })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.toggle(&target, revision, window, cx)
                                    })))
                                .child(div().flex_1().min_w(px(0.)).text_xs().whitespace_normal()
                                    .child(row.label.clone()))
                        })),
                )
                .child(Textarea::new(&self.input).disabled(!draft_live))
                .child(div().text_xs().child(format!(
                    "单行 UTF-8，最多 {MAX_COMMAND_BYTES} 字节。多行/控制字符禁止发送；编辑区 Enter 不会发送。"
                )))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("multi-exec-prepare-text")
                                .small()
                                .label("检查文本发送")
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.prepare(&shown_no_enter, false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("multi-exec-prepare-enter")
                                .small()
                                .label("检查发送并回车")
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.prepare(&shown_enter, true, window, cx)
                                })),
                        ),
                );
            if let Some(review) = self.review.clone() {
                let exact = review.clone();
                let record_exact = review.clone();
                content =
                    content.child(
                        div()
                            .border_1()
                            .border_color(cx.theme().border)
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_sm().child(format!(
                                "确认 {} 个目标 · {} 字节/目标 · {}",
                                review.snapshot.targets.len(),
                                review.snapshot.text.len() + usize::from(review.append_enter),
                                if review.append_enter {
                                    "末尾追加一个 CR（回车）"
                                } else {
                                    "不追加 CR"
                                }
                            )))
                            .child(
                                div()
                                    .id("multi-exec-reviewed")
                                    .max_h(px(120.))
                                    .overflow_y_scroll()
                                    .flex()
                                    .flex_col()
                                    .text_xs()
                                    .child(
                                        div()
                                            .whitespace_normal()
                                            .child(format!("原文：{:?}", review.snapshot.text)),
                                    )
                                    .children(review.snapshot.targets.iter().map(|row| {
                                        div().whitespace_normal().child(row.label.clone())
                                    })),
                            )
                            .child(
                                Button::new("multi-exec-confirm")
                                    .small()
                                    .label("确认一次性入队")
                                    .disabled(!ready)
                                    .on_click(cx.listener(
                                        move |this, event: &ClickEvent, window, cx| {
                                            // Enter in the input, held shortcut or keyboard
                                            // activation cannot send. Require a fresh click.
                                            if !event.is_keyboard() {
                                                this.confirm(&exact, false, window, cx);
                                            }
                                        },
                                    )),
                            )
                            .child(Button::new("multi-exec-confirm-history").small()
                                .label("确认入队并保存本地明文历史")
                                .disabled(!ready || self.ai_origin)
                                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                    if !event.is_keyboard() { this.confirm(&record_exact, true, window, cx); }
                                })))
                            .child(div().text_xs().child("默认不记录。仅另选明文历史按钮保存命令和实际入队身份；不要保存密码、令牌。历史在命令库中管理。")),
                    );
            }
            if self.retired.get() || !scope_live {
                content = content.child(div().text_sm().child(
                    "当前发送视图已失效或未获焦点。失效后须关闭并重新选择；不会自动重连或补发。",
                ));
            }
        }
        content
            .children(self.notice.map(|message| div().text_sm().child(message)))
            .child(
                Button::new("multi-exec-close")
                    .small()
                    .ghost()
                    .label("关闭")
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(owner) = this.owner.upgrade() {
                            owner.update(cx, |workspace, cx| {
                                workspace.close_multi_exec(&this.token, window, cx)
                            });
                        }
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(owner: u64, tab: u64, generation: u64) -> TargetRow {
        TargetRow {
            tab: TabId(tab),
            owner: EntityId::from(owner),
            generation,
            label: "same profile / identical label".into(),
            saved_profile: None,
        }
    }

    #[::core::prelude::v1::test]
    fn ai_seed_is_exact_single_origin_inert_and_history_disabled() {
        let first = row(1, 2, 3);
        let origin = Origin {
            tab: Some(first.tab),
            pane: Some((first.owner, first.generation)),
            files_context: 7,
            close_epoch: 8,
        };
        let target = SingleCommandTarget {
            origin: origin.clone(),
            row: first.clone(),
        };
        let seed = SenderSeed::ai(&target, Some(&target), false, "ls 雪".into()).unwrap();
        assert!(seed.ai_origin);
        assert_eq!(seed.roster.len(), 1);
        assert!(seed.roster[0] == first);
        assert_eq!(seed.snapshot.text, "ls 雪");
        assert!(seed.snapshot.targets.is_empty());
        assert_eq!(seed.snapshot.revision, 0);
        assert!(!seed.snapshot.reviewable(false)); // no selected target
        let stale = SingleCommandTarget {
            origin: Origin {
                files_context: 9,
                ..origin
            },
            row: first,
        };
        assert!(SenderSeed::ai(&target, Some(&stale), false, "ls".into()).is_none());
        assert!(SenderSeed::ai(&target, None, false, "ls".into()).is_none());
        assert!(SenderSeed::ai(&target, Some(&target), true, "ls".into()).is_none());
        assert!(
            SenderSeed::ai(&target, Some(&target), false, "echo api_key=fixture".into()).is_none()
        );
        assert!(origin_policy(true, false, "ls"));
        assert!(!origin_policy(true, true, "ls"));
        assert!(!origin_policy(true, false, "echo password=fixture"));
        assert!(!origin_policy(true, false, "ls\necho extra"));
        assert!(origin_policy(false, true, "echo password=fixture")); // ordinary path unchanged
    }

    #[::core::prelude::v1::test]
    fn library_single_target_binds_active_pane_generation_and_origin() {
        let origin = Origin {
            tab: Some(TabId(4)),
            pane: Some((EntityId::from(1), 5)),
            files_context: 6,
            close_epoch: 7,
        };
        let target = SingleCommandTarget {
            origin: origin.clone(),
            row: row(1, 4, 5),
        };
        assert!(target == target.clone());
        assert!(
            target
                != SingleCommandTarget {
                    origin: Origin {
                        pane: Some((EntityId::from(2), 5)),
                        ..origin.clone()
                    },
                    row: row(2, 4, 5)
                }
        );
        assert!(
            target
                != SingleCommandTarget {
                    origin: Origin {
                        pane: Some((EntityId::from(1), 6)),
                        ..origin.clone()
                    },
                    row: row(1, 4, 6)
                }
        );
        assert!(
            target
                != SingleCommandTarget {
                    origin: Origin {
                        files_context: 8,
                        ..origin.clone()
                    },
                    row: row(1, 4, 5)
                }
        );
        assert!(
            target
                != SingleCommandTarget {
                    origin: Origin {
                        close_epoch: 8,
                        ..origin
                    },
                    row: row(1, 4, 5)
                }
        );
    }

    #[::core::prelude::v1::test]
    fn history_only_opens_on_explicit_click_and_actual_queued_receipt() {
        let stamp = SessionStamp::new();
        let results = [
            (row(1, 4, 6), QueueReceipt::Queued),
            (row(2, 4, 6), QueueReceipt::Stale),
        ];
        assert!(
            record_history(
                &stamp,
                false,
                Source::ExplicitSender,
                "echo a",
                false,
                &results,
                || panic!("disabled history opened store")
            )
            .is_none()
        );
        assert!(
            record_history(
                &stamp,
                true,
                Source::ExplicitSender,
                "echo a",
                false,
                &results[1..],
                || panic!("no queue opened store")
            )
            .is_some()
        );
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("explicit-command-history.json");
        assert_eq!(
            record_history(
                &stamp,
                true,
                Source::ExplicitSender,
                "echo a",
                true,
                &results,
                || HistoryStore::at(p.clone())
            ),
            Some("已保存本次实际入队的本地明文记录。")
        );
        let store = HistoryStore::at(p).unwrap();
        let entry = store.recent(1).next().unwrap();
        assert!(entry.append_enter);
        assert_eq!(entry.admitted.len(), 1);
        assert_eq!(entry.admitted[0].pane, results[0].0.owner.as_u64());
    }
    #[::core::prelude::v1::test]
    fn exact_set_accepts_same_profile_distinct_panes_but_never_retargets() {
        let a = row(1, 4, 0);
        let b = row(2, 4, 0);
        let c = row(3, 8, 0);
        let snapshot = Snapshot {
            revision: 12,
            text: "echo 雪".into(),
            targets: vec![a.clone(), b.clone()],
        };
        let roster = [a.clone(), b.clone(), c.clone()];
        assert!(snapshot.reviewable(true));
        assert!(snapshot.targets_match(&roster, &roster));
        // Focus or extra available pane C never changes the selected set.
        assert_eq!(snapshot.targets.len(), 2);
        assert!(!snapshot.targets_match(&roster, &[a.clone(), c.clone()]));
        assert!(!snapshot.targets_match(&roster, &[a.clone(), row(2, 4, 1), c.clone()]));
        assert!(!snapshot.targets_match(&roster, &[a.clone(), row(2, 8, 0), c.clone()]));
        assert!(!snapshot.targets_match(&[a, c], &roster));
        let duplicate = Snapshot {
            targets: vec![b.clone(), b],
            ..snapshot.clone()
        };
        assert!(!duplicate.reviewable(false));
        let over_limit = Snapshot {
            targets: (0..=MAX_TARGETS).map(|i| row(i as u64 + 1, 4, 0)).collect(),
            ..snapshot
        };
        assert!(!over_limit.reviewable(false));
    }

    #[::core::prelude::v1::test]
    fn review_binds_exact_text_targets_revision_and_one_shot_nonce() {
        let original = Snapshot {
            revision: 1,
            text: "echo A".into(),
            targets: vec![row(1, 4, 0)],
        };
        assert!(original.matches(&original, false));
        assert!(!original.matches(&original, true));
        let changed = Snapshot {
            revision: 2,
            text: "echo C".into(),
            ..original.clone()
        };
        assert!(!original.matches(&changed, false));
        // A → B → A still rejects a previously rendered button.
        let returned = Snapshot {
            revision: 3,
            ..original.clone()
        };
        assert!(!original.matches(&returned, false));
        let reselected = Snapshot {
            targets: vec![row(2, 4, 0)],
            ..original.clone()
        };
        assert!(!original.matches(&reselected, false));
        let review = Review {
            snapshot: original,
            append_enter: true,
            token: Rc::new(()),
        };
        assert!(review.same(&review.clone()));
        assert!(!review.same(&Review {
            token: Rc::new(()),
            ..review.clone()
        }));
        assert!(!review.same(&Review {
            append_enter: false,
            ..review.clone()
        }));
    }

    #[::core::prelude::v1::test]
    fn view_origin_distinguishes_tab_pane_reentry_generation_and_close_intent() {
        let origin = Origin {
            tab: Some(TabId(4)),
            pane: Some((EntityId::from(1), 0)),
            files_context: 5,
            close_epoch: 6,
        };
        assert!(origin == origin.clone());
        assert!(
            origin
                != Origin {
                    tab: Some(TabId(8)),
                    ..origin.clone()
                }
        );
        assert!(
            origin
                != Origin {
                    pane: Some((EntityId::from(2), 0)),
                    ..origin.clone()
                }
        );
        assert!(
            origin
                != Origin {
                    pane: Some((EntityId::from(1), 1)),
                    ..origin.clone()
                }
        );
        assert!(
            origin
                != Origin {
                    files_context: 7,
                    ..origin.clone()
                }
        );
        assert!(
            origin
                != Origin {
                    close_epoch: 7,
                    ..origin
                }
        );
    }

    #[::core::prelude::v1::test]
    fn queue_label_cannot_turn_partial_or_true_admission_into_execution_success() {
        assert_eq!(
            receipt_label(QueueReceipt::Queued),
            "已入队（远端结果未知）"
        );
        for receipt in [
            QueueReceipt::Stale,
            QueueReceipt::NotConnected,
            QueueReceipt::Full,
            QueueReceipt::Closed,
            QueueReceipt::InputBusy,
        ] {
            assert!(receipt_label(receipt).starts_with("未入队"));
        }
    }
}
