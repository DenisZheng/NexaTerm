//! Explicit select-all and separate verified copy. Never use the visible
//! frame as the clipboard text of the full retained active buffer.
use super::*;
use session_core::terminal_local::{SelectAllTask, VerifyCopyTask};
use terminal_runtime::{
    BufferKind, CopyCompleteness, CopyPartialReason, Frame, SelectAllText, search::GridStamp,
};

#[derive(Clone)]
pub(super) struct Binding {
    generation: u64,
    stamp: GridStamp,
    nonce: Rc<()>,
}
impl Binding {
    fn current(&self, generation: u64, frame: &Frame, nonce: &Rc<()>) -> bool {
        self.generation == generation
            && frame.grid_stamp() == Some(self.stamp)
            && Rc::ptr_eq(&self.nonce, nonce)
    }
}

pub(super) struct MenuProof {
    nonce: Rc<()>,
    focus: FocusHandle,
}
impl MenuProof {
    fn focused(&self, window: &Window, cx: &App) -> bool {
        self.focus.is_focused(window) || self.focus.contains_focused(window, cx)
    }
}

enum Phase {
    Selecting {
        task: SelectAllTask,
        deadline: Instant,
    },
    Ready(SelectAllText),
    Verifying {
        selection: SelectAllText,
        task: VerifyCopyTask,
        deadline: Instant,
    },
    Failed,
}
pub(super) struct FullSelection {
    binding: Binding,
    window: WindowId,
    menu: RefCell<Option<Rc<MenuProof>>>,
    phase: Phase,
    notice: Option<&'static str>,
}
impl FullSelection {
    fn menu_focused(&self, window: &Window, cx: &App) -> bool {
        self.menu.borrow().as_ref().is_some_and(|proof| {
            Rc::ptr_eq(&proof.nonce, &self.binding.nonce) && proof.focused(window, cx)
        })
    }
    fn focused(&self, scope: &FocusHandle, window: &Window, cx: &App) -> bool {
        scope.contains_focused(window, cx) || self.menu_focused(window, cx)
    }
    fn complete_selected(&self) -> bool {
        match &self.phase {
            Phase::Ready(s) | Phase::Verifying { selection: s, .. } => {
                s.completeness() == CopyCompleteness::Complete
            }
            _ => false,
        }
    }
    fn can_copy(&self) -> bool {
        matches!(&self.phase, Phase::Ready(s) if copyable(s))
    }
}
fn copyable(selection: &SelectAllText) -> bool {
    copy_allowed(selection.completeness(), !selection.as_str().is_empty())
}
fn copy_allowed(completeness: CopyCompleteness, nonempty: bool) -> bool {
    completeness == CopyCompleteness::Complete && nonempty
}
fn partial_reason(reason: CopyPartialReason) -> &'static str {
    match reason {
        CopyPartialReason::Cells => "网格单元上限",
        CopyPartialReason::Bytes => "文本容量上限",
        CopyPartialReason::Time => "处理时间上限",
    }
}

impl SshView {
    pub(crate) fn invalidate_select_all(&mut self) -> bool {
        self.full_selection.take().is_some()
    }
    pub(super) fn invalidate_select_all_on_focus_exit(
        &mut self,
        window: &Window,
        cx: &App,
    ) -> bool {
        if self
            .full_selection
            .as_ref()
            .is_some_and(|s| s.menu_focused(window, cx))
        {
            return false;
        }
        self.invalidate_select_all()
    }

    // ContextMenu builds the exact PopupMenu before moving focus. Keep only
    // this selection's own popup focus proof; no general menu exception.
    pub(super) fn register_select_all_menu(
        &self,
        popup: FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<Rc<MenuProof>> {
        let state = self.full_selection.as_ref()?;
        if !window.is_window_active()
            || state.window != window.window_handle().window_id()
            || self.connected_generation() != Some(state.binding.generation)
            || self.session.frame().grid_stamp() != Some(state.binding.stamp)
            || !state.focused(&self.search_scope, window, cx)
        {
            return None;
        }
        let proof = Rc::new(MenuProof {
            nonce: state.binding.nonce.clone(),
            focus: popup,
        });
        *state.menu.borrow_mut() = Some(proof.clone());
        Some(proof)
    }
    pub(super) fn select_all_copy_ready(&self) -> bool {
        self.full_selection
            .as_ref()
            .is_some_and(FullSelection::can_copy)
    }
    fn select_all_current(
        &self,
        nonce: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.live_search_scope(window, cx)
            && self.full_selection.as_ref().is_some_and(|s| {
                s.window == window.window_handle().window_id()
                    && s.binding
                        .current(self.session.generation(), self.session.frame(), nonce)
                    && s.focused(&self.search_scope, window, cx)
            })
    }

    pub(super) fn open_select_all_from_menu(
        &mut self,
        generation: u64,
        stamp: GridStamp,
        popup: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !(popup.is_focused(window) || popup.contains_focused(window, cx))
            || !self.live_search_scope(window, cx)
            || self.connected_generation() != Some(generation)
        {
            return;
        }
        if self.session.frame().grid_stamp() != Some(stamp) {
            self.notice = Some("终端画面已变化，请重新打开菜单全选。");
            cx.notify();
            return;
        }
        self.start_select_all(generation, stamp, window, cx);
    }
    fn start_select_all(
        &mut self,
        generation: u64,
        stamp: GridStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live_search_scope(window, cx)
            || self.connected_generation() != Some(generation)
            || self.session.frame().grid_stamp() != Some(stamp)
        {
            return;
        }
        self.invalidate_live_search();
        self.invalidate_select_all();
        self.selection = None;
        self.abandon_ime();
        self.reset_pointer();
        self.focus.focus(window, cx);
        let binding = Binding {
            generation,
            stamp,
            nonce: Rc::new(()),
        };
        let (phase, notice) = match self.session.request_select_all(generation, stamp) {
            Ok(task) => (
                Phase::Selecting {
                    task,
                    deadline: Instant::now() + Duration::from_secs(2),
                },
                None,
            ),
            Err(_) => (
                Phase::Failed,
                Some("终端查询繁忙或画面已变化；请重新全选。"),
            ),
        };
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.full_selection = Some(FullSelection {
            binding,
            window: window.window_handle().window_id(),
            menu: RefCell::new(None),
            phase,
            notice,
        });
        cx.notify();
    }
    fn retry_select_all(&mut self, nonce: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.select_all_current(nonce, window, cx) {
            return;
        }
        let Some(stamp) = self.session.frame().grid_stamp() else {
            return;
        };
        self.start_select_all(self.session.generation(), stamp, window, cx);
    }
    fn cancel_select_all(&mut self, nonce: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.select_all_current(nonce, window, cx) {
            return;
        }
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.invalidate_select_all();
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn copy_select_all_from_menu(
        &mut self,
        proof: &Rc<MenuProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !proof.focused(window, cx)
            || !self.full_selection.as_ref().is_some_and(|state| {
                state
                    .menu
                    .borrow()
                    .as_ref()
                    .is_some_and(|actual| Rc::ptr_eq(actual, proof))
            })
            || !self.select_all_current(&proof.nonce, window, cx)
        {
            return;
        }
        // The explicit copy action owns this popup. Restore only the
        // same grid so menu dismissal cannot retarget a pending receipt.
        self.focus.focus(window, cx);
        self.begin_select_all_copy(&proof.nonce, window, cx);
    }
    pub(super) fn copy_select_all_from_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        let Some(nonce) = self
            .full_selection
            .as_ref()
            .map(|s| s.binding.nonce.clone())
        else {
            return;
        };
        self.begin_select_all_copy(&nonce, window, cx);
    }
    fn begin_select_all_copy(
        &mut self,
        nonce: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.select_all_current(nonce, window, cx) {
            return;
        }
        let Some(state) = self.full_selection.as_mut() else {
            return;
        };
        if !state.can_copy() {
            return;
        }
        let Phase::Ready(selection) = std::mem::replace(&mut state.phase, Phase::Failed) else {
            return;
        };
        match self
            .session
            .request_verify_copy(state.binding.generation, &selection)
        {
            Ok(task) => {
                state.phase = Phase::Verifying {
                    selection,
                    task,
                    deadline: Instant::now() + Duration::from_secs(2),
                };
                state.notice = None;
            }
            Err(_) => {
                state.phase = Phase::Ready(selection);
                state.notice = Some("复制校验未获准，未写入剪贴板。");
            }
        }
        cx.notify();
    }

    pub(super) fn poll_select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.full_selection.as_ref() else {
            return;
        };
        let nonce = state.binding.nonce.clone();
        if !self.select_all_current(&nonce, window, cx) {
            if self.full_selection.as_ref().is_some_and(|s| {
                s.focused(&self.search_scope, window, cx)
                    && s.binding.generation == self.session.generation()
                    && self.session.frame().grid_stamp() != Some(s.binding.stamp)
            }) {
                self.notice = Some("终端内容已变化，已取消全选。");
            }
            self.invalidate_select_all();
            cx.notify();
            return;
        }
        let Some(mut state) = self.full_selection.take() else {
            return;
        };
        // All transitions consume an exact pending request; a new selection
        // nonce cannot inherit an old reply or a previous copy authorization.
        let mut changed = false;
        let phase = std::mem::replace(&mut state.phase, Phase::Failed);
        state.phase = match phase {
            Phase::Selecting { mut task, deadline } => {
                if task.generation() != state.binding.generation || Instant::now() >= deadline {
                    changed = true;
                    state.notice = Some("全选读取已中止；请重试。");
                    Phase::Failed
                } else {
                    match task.poll() {
                        None => Phase::Selecting { task, deadline },
                        Some(Ok(selection)) if selection.stamp() == state.binding.stamp => {
                            changed = true;
                            state.notice = None;
                            Phase::Ready(selection)
                        }
                        _ => {
                            changed = true;
                            state.notice = Some("全选已过期或中止；请重试。");
                            Phase::Failed
                        }
                    }
                }
            }
            Phase::Verifying {
                selection,
                mut task,
                deadline,
            } => {
                if task.generation() != state.binding.generation || Instant::now() >= deadline {
                    changed = true;
                    state.notice = Some("复制校验超时，未写入剪贴板。");
                    Phase::Ready(selection)
                } else {
                    match task.poll() {
                        None => Phase::Verifying {
                            selection,
                            task,
                            deadline,
                        },
                        Some(Ok(receipt))
                            if receipt.stamp() == state.binding.stamp
                                && copyable(&selection)
                                && state.binding.current(
                                    self.session.generation(),
                                    self.session.frame(),
                                    &nonce,
                                )
                                && self.live_search_scope(window, cx)
                                && state.focused(&self.search_scope, window, cx)
                                && !state.menu_focused(window, cx) =>
                        {
                            // One explicit Copy, one successful worker
                            // verification, same observed frame/nonce.
                            // The snapshot is never used as PTY input.
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                selection.as_str().to_owned(),
                            ));
                            self.notice = Some("已复制当前终端的完整保留缓冲区。");
                            cx.notify();
                            return;
                        }
                        _ => {
                            changed = true;
                            state.notice = Some("复制校验已过期，未写入剪贴板。");
                            Phase::Ready(selection)
                        }
                    }
                }
            }
            other => other,
        };
        self.full_selection = Some(state);
        if changed {
            cx.notify();
        }
    }

    pub(super) fn select_all_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Selection> {
        let state = self.full_selection.as_ref()?;
        if self.selection.is_some()
            || !state.complete_selected()
            || !self.select_all_current(&state.binding.nonce, window, cx)
        {
            return None;
        }
        // Visual only: current visible frame spans the complete selection.
        // Clipboard text is exclusively the worker-owned SelectAllText.
        let frame = self.session.snapshot();
        let (columns, rows) = frame.grid_dimensions();
        if rows == 0 || columns == 0 {
            return None;
        }
        let mut selection = Selection::new(frame, CellPoint { row: 0, col: 0 });
        selection.head = CellPoint {
            row: rows - 1,
            col: columns - 1,
        };
        selection.dragging = false;
        Some(selection)
    }

    pub(super) fn render_select_all_panel(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.full_selection.as_ref()?;
        if !self.select_all_current(&state.binding.nonce, window, cx) {
            return None;
        }
        let label = match &state.phase {
            Phase::Selecting { .. } => "正在读取当前保留缓冲区…".to_owned(),
            Phase::Failed => "未取得完整全选。".to_owned(),
            Phase::Ready(s) | Phase::Verifying { selection: s, .. } => {
                let buffer = match s.buffer() {
                    BufferKind::Primary => "主屏及滚动区",
                    BufferKind::Alternate => "当前备用屏",
                };
                match s.completeness() {
                    CopyCompleteness::Complete => {
                        format!("{buffer} · 全选 {} 字节", s.as_str().len())
                    }
                    CopyCompleteness::Partial(reason) => format!(
                        "{buffer} · 只读取 {} 字节（{}），不可作为完整全选复制。",
                        s.as_str().len(),
                        partial_reason(reason)
                    ),
                }
            }
        };
        let verifying = matches!(&state.phase, Phase::Verifying { .. });
        let retry = matches!(&state.phase, Phase::Failed | Phase::Ready(_));
        let token_copy = state.binding.nonce.clone();
        let token_retry = state.binding.nonce.clone();
        let token_cancel = state.binding.nonce.clone();
        Some(
            div()
                .id("select-all-confirm")
                .absolute()
                .top_0()
                .right_0()
                .w_full()
                .max_w(px(440.))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .bg(rgb(0x263241))
                .text_color(rgb(0xe5e7eb))
                .border_1()
                .border_color(rgb(0x64748b))
                .text_size(px(13.))
                .occlude()
                .child(div().whitespace_normal().child(label))
                .children(
                    state
                        .notice
                        .map(|n| div().text_xs().whitespace_normal().child(n)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("select-all-copy")
                                .xsmall()
                                .compact()
                                .label(if verifying {
                                    "校验复制…"
                                } else {
                                    "复制全部"
                                })
                                .disabled(!state.can_copy())
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.begin_select_all_copy(&token_copy, w, cx)
                                })),
                        )
                        .child(
                            Button::new("select-all-retry")
                                .xsmall()
                                .compact()
                                .label("重新全选")
                                .disabled(!retry)
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.retry_select_all(&token_retry, w, cx)
                                })),
                        )
                        .child(
                            Button::new("select-all-cancel")
                                .xsmall()
                                .compact()
                                .label("取消")
                                .on_click(cx.listener(move |p, _, w, cx| {
                                    p.cancel_select_all(&token_cancel, w, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::Terminal;

    #[::core::prelude::v1::test]
    fn complete_snapshot_binding_rejects_stale_nonce_generation_and_actual_owner() {
        let mut terminal = Terminal::new(Viewport::new(8, 2));
        terminal.feed(b"fixture");
        let stamp = terminal.grid_stamp().unwrap();
        let nonce = Rc::new(());
        let binding = Binding {
            generation: 1,
            stamp,
            nonce: nonce.clone(),
        };
        let snapshot = terminal.select_all(stamp).unwrap();
        assert!(copyable(&snapshot));
        assert!(binding.current(1, &terminal.frame(), &nonce));
        assert!(!binding.current(1, &terminal.frame(), &Rc::new(())));
        assert!(!binding.current(2, &terminal.frame(), &nonce));
        let mut other = Terminal::new(Viewport::new(8, 2));
        other.feed(b"fixture");
        assert!(!binding.current(1, &other.frame(), &nonce));
        terminal.feed(b"!");
        assert!(!binding.current(1, &terminal.frame(), &nonce));
    }
    #[::core::prelude::v1::test]
    fn partial_or_empty_selection_never_authorizes_copy() {
        assert!(copy_allowed(CopyCompleteness::Complete, true));
        assert!(!copy_allowed(CopyCompleteness::Complete, false));
        for reason in [
            CopyPartialReason::Cells,
            CopyPartialReason::Bytes,
            CopyPartialReason::Time,
        ] {
            assert!(!copy_allowed(CopyCompleteness::Partial(reason), true));
        }
    }
    #[::core::prelude::v1::test]
    fn ctrl_a_stays_terminal_byte_not_select_all() {
        let mut key = Keystroke {
            key: "a".into(),
            ..Default::default()
        };
        key.modifiers.control = true;
        assert_eq!(super::super::encode(&key), Some(Input::Bytes(vec![1])));
    }
}
