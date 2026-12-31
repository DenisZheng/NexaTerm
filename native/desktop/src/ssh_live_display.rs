//! Same-grid transient appearance. Worker frame, not GUI guesses, is authoritative.
use super::*;
use crate::{
    localization::{self as i18n, UiMessage as M, tr},
    workspace::PaneModalToken,
};
use gpui_kit::component::{WindowExt, dialog::DialogId};
use session_core::live_display::{Receipt, Task as DisplayTask};
use terminal_runtime::display::{CursorMode, Scheme, VisualSettings, process_display};

pub(super) struct Pending {
    task: DisplayTask,
    receipt: Option<Receipt>,
}
fn cursor_label(c: CursorMode) -> &'static str {
    match c {
        CursorMode::Block => "方块",
        CursorMode::Bar => "竖线",
        CursorMode::Underline => "下划线",
    }
}
fn scheme_label(s: Scheme) -> &'static str {
    match s {
        Scheme::Native => "原生默认",
        Scheme::NexaTerm => "NexaTerm",
    }
}
fn current_review(current: Option<&Rc<Cell<bool>>>, token: &Rc<Cell<bool>>) -> bool {
    !token.get() && current.is_some_and(|r| Rc::ptr_eq(r, token))
}
fn matches_receipt(generation: u64, frame: &terminal_runtime::Frame, receipt: Receipt) -> bool {
    generation == receipt.generation
        && frame.display_revision == receipt.revision
        && frame.display.visual() == receipt.visual
}
impl SshView {
    pub(super) fn live_display_ready(&self, generation: u64) -> bool {
        self.pending_display.is_none()
            && !self.remote_drag
            && self.selection.as_ref().is_none_or(|s| !s.dragging)
            && self.quick_search_allowed()
            && self.session.live_display_ready(generation)
    }
    pub(crate) fn invalidate_display_review(&mut self) {
        if let Some(r) = self.display_review.take() {
            r.set(true);
        }
    }
    pub(super) fn poll_live_display(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.pending_display.as_mut() else {
            return;
        };
        let generation = self.session.generation();
        if generation != p.task.generation() {
            self.pending_display = None;
            self.display_notice = Some("原连接已退役；新连接未应用旧显示审核。");
            cx.notify();
            return;
        }
        if p.receipt.is_none() {
            match p.task.poll() {
                Some(Ok(receipt)) => p.receipt = Some(receipt),
                Some(Err(_)) => {
                    self.pending_display = None;
                    self.display_notice = Some("未获得准确显示应用回执；不会重试。");
                    cx.notify();
                    return;
                }
                None => return,
            }
        }
        if let Some(receipt) = p.receipt {
            if matches_receipt(generation, self.session.frame(), receipt) {
                self.pending_display = None;
                self.selection = None;
                self.display_notice =
                    Some("已应用本窗格显示；未调整尺寸或重连，程序显式颜色/光标优先。");
                cx.notify();
            } else if self.session.status() != &PaneStatus::Connected {
                self.pending_display = None;
                self.display_notice = Some("原连接结束，未观察到准确显示画面。");
                cx.notify();
            }
        }
    }
    fn apply_live_display(
        &mut self,
        token: &Rc<Cell<bool>>,
        generation: u64,
        expected: u64,
        visual: VisualSettings,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !current_review(self.display_review.as_ref(), token)
            || !self.live_display_ready(generation)
            || self.session.frame().display_revision != expected
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
        {
            return false;
        }
        self.invalidate_display_review();
        match self
            .session
            .request_live_display(generation, expected, visual)
        {
            Ok(task) => {
                self.selection = None;
                self.pending_display = Some(Pending {
                    task,
                    receipt: None,
                });
                self.display_notice = Some("等待本窗格实际显示画面…");
                cx.notify();
                true
            }
            Err(_) => {
                self.display_notice = Some("显示请求未获准。请重新打开审核。");
                cx.notify();
                false
            }
        }
    }
    pub(super) fn open_live_display(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.live_display_ready(generation)
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(modal) = self.begin_pane_modal(window, cx) else {
            return;
        };
        self.invalidate_display_review();
        self.abandon_ime();
        let token = Rc::new(Cell::new(false));
        self.display_review = Some(token.clone());
        let frame = self.session.frame();
        let current = frame.display.visual();
        let expected = frame.display_revision;
        let owner = cx.entity();
        let weak = owner.downgrade();
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let blur = cx.on_focus_out(&scope, window, |d: &mut Review, _, _, cx| {
                d.token.set(true);
                cx.notify();
            });
            let inactive = cx.observe_window_activation(window, |d: &mut Review, w, cx| {
                if !w.is_window_active() {
                    d.token.set(true);
                    cx.notify();
                }
            });
            let changed = cx.observe(&owner, |_: &mut Review, _, cx| cx.notify());
            Review {
                owner: weak,
                generation,
                expected,
                current,
                draft: current,
                token: token.clone(),
                modal: modal.clone(),
                scope,
                dialog: None,
                _subscriptions: [blur, inactive, changed],
            }
        });
        let rendered = child.clone();
        let closed = token.clone();
        let id = window.open_dialog(cx, move |dialog, window, _| {
            let token = closed.clone();
            let modal = modal.clone();
            dialog
                .title("本次终端窗格显示")
                .width((window.viewport_size().width - px(48.)).clamp(px(340.), px(590.)))
                .child(rendered.clone())
                .on_close(move |_, _, _| {
                    token.set(true);
                    modal.close();
                })
        });
        child.update(cx, |d, cx| {
            d.dialog = Some(id);
            d.scope.focus(window, cx);
            cx.notify();
        });
        cx.notify();
    }
}
struct Review {
    owner: WeakEntity<SshView>,
    generation: u64,
    expected: u64,
    current: VisualSettings,
    draft: VisualSettings,
    token: Rc<Cell<bool>>,
    modal: PaneModalToken,
    scope: FocusHandle,
    dialog: Option<DialogId>,
    _subscriptions: [Subscription; 3],
}
impl Review {
    fn live(&self, w: &Window, cx: &App) -> bool {
        !self.modal.is_closed()
            && w.is_window_active()
            && self.scope.contains_focused(w, cx)
            && self.owner.upgrade().is_some_and(|p| {
                if !self
                    .modal
                    .matches(p.entity_id(), w.window_handle().window_id())
                {
                    return false;
                }
                let p = p.read(cx);
                p.focus.is_rendered(w)
                    && p.live_display_ready(self.generation)
                    && p.session.frame().display_revision == self.expected
                    && current_review(p.display_review.as_ref(), &self.token)
            })
    }
    fn close(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.token.set(true);
        if let Some(id) = self.dialog.take() {
            w.close_dialog_by_id(id, cx);
        }
        self.modal.close();
        cx.notify();
    }
    fn apply(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.live(w, cx) || self.current == self.draft {
            return;
        }
        let _ = self.owner.update(cx, |p, cx| {
            p.apply_live_display(
                &self.token,
                self.generation,
                self.expected,
                self.draft,
                w,
                cx,
            )
        });
        self.close(w, cx);
    }
}
impl Render for Review {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.live(w, cx);
        div()
            .track_focus(&self.scope)
            .flex()
            .flex_col()
            .gap_2()
            .child(tr(cx, M::DisplayPaneBlinkPolicy))
            .child(format!(
                "连接代次 {}，显示修订 {}",
                self.generation, self.expected
            ))
            .child(
                div().flex().gap_1().children(
                    [Scheme::Native, Scheme::NexaTerm]
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| {
                            Button::new(("pane-scheme", i))
                                .small()
                                .label(format!(
                                    "{} {}",
                                    if self.draft.scheme == v { "✓" } else { "□" },
                                    scheme_label(v)
                                ))
                                .disabled(!live)
                                .on_click(cx.listener(move |d, _, w, cx| {
                                    if d.live(w, cx) {
                                        d.draft.scheme = v;
                                        cx.notify();
                                    }
                                }))
                        }),
                ),
            )
            .child(
                div().flex().gap_1().children(
                    [CursorMode::Block, CursorMode::Bar, CursorMode::Underline]
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| {
                            Button::new(("pane-cursor", i))
                                .small()
                                .label(format!(
                                    "{} {}",
                                    if self.draft.cursor == v { "✓" } else { "□" },
                                    cursor_label(v)
                                ))
                                .disabled(!live)
                                .on_click(cx.listener(move |d, _, w, cx| {
                                    if d.live(w, cx) {
                                        d.draft.cursor = v;
                                        cx.notify();
                                    }
                                }))
                        }),
                ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children([false, true].into_iter().enumerate().map(|(i, enabled)| {
                        let label = (if enabled {
                            M::DisplayBlinkOn
                        } else {
                            M::DisplayBlinkOff
                        })
                        .text(i18n::active(cx).effective);
                        Button::new(("pane-cursor-blink", i))
                            .small()
                            .label(format!(
                                "{} {}",
                                if self.draft.cursor_blink == enabled {
                                    "✓"
                                } else {
                                    "□"
                                },
                                label
                            ))
                            .disabled(!live)
                            .on_click(cx.listener(move |d, _, w, cx| {
                                if d.live(w, cx) {
                                    d.draft.cursor_blink = enabled;
                                    cx.notify();
                                }
                            }))
                    })),
            )
            .child(
                Button::new("pane-display-default")
                    .small()
                    .label("恢复本次启动全局默认")
                    .disabled(!live)
                    .on_click(cx.listener(|d, _, w, cx| {
                        if d.live(w, cx) {
                            d.draft = process_display().visual();
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("pane-display-apply")
                    .label("应用本窗格显示")
                    .disabled(!live || self.current == self.draft)
                    .on_click(cx.listener(|d, _, w, cx| d.apply(w, cx))),
            )
            .child(
                Button::new("pane-display-cancel")
                    .label("取消")
                    .on_click(cx.listener(|d, _, w, cx| d.close(w, cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn exact_display_frame_revision_and_review_owner_are_required() {
        let first = Rc::new(Cell::new(false));
        let other = Rc::new(Cell::new(false));
        assert!(current_review(Some(&first), &first));
        assert!(!current_review(Some(&other), &first));
        first.set(true);
        assert!(!current_review(Some(&first), &first));
        let mut terminal = terminal_runtime::Terminal::new(Viewport::new(20, 4));
        let visual = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        let receipt = Receipt {
            generation: 7,
            revision: 1,
            visual,
        };
        assert!(!matches_receipt(7, &terminal.frame(), receipt));
        assert_eq!(terminal.set_visual(0, visual), Some(1));
        assert!(matches_receipt(7, &terminal.frame(), receipt));
        assert!(!matches_receipt(8, &terminal.frame(), receipt));
    }
}
