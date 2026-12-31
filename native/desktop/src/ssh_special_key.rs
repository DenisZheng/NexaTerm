//! Explicit control-byte review and exact pane-owned channel-write receipt.
//! Physical keyboard Ctrl and command/macro lanes are unchanged.
use super::*;
use crate::workspace::PaneModalToken;
use gpui_kit::component::{WindowExt, dialog::DialogId};
use session_core::{
    macro_protocol::WriteOutcome,
    reviewed_input::{Admission, SpecialKey, Task as KeyTask},
};
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyStatus {
    lane: u128,
    id: u64,
    generation: u64,
    pub(crate) key: SpecialKey,
    pub(crate) outcome: Option<WriteOutcome>,
}
pub(super) struct KeyAttempt {
    status: KeyStatus,
    endpoint: String,
    task: Option<KeyTask>,
}
fn label(key: SpecialKey) -> &'static str {
    match key {
        SpecialKey::Interrupt => "Ctrl+C / 0x03",
        SpecialKey::Suspend => "Ctrl+Z / 0x1A",
        SpecialKey::Eof => "Ctrl+D / 0x04",
    }
}
fn outcome_label(outcome: Option<WriteOutcome>) -> &'static str {
    match outcome {
        None => "等待原 SSH 通道写入回执",
        Some(WriteOutcome::ChannelAccepted) => "SSH 通道已接纳该字节；不代表远端命令效果",
        Some(WriteOutcome::NotAdmitted) => "未进入通道写入",
        Some(WriteOutcome::PotentiallyWritten | WriteOutcome::QueuedOnly) => {
            "结果未确认，可能已写入；不自动重试"
        }
    }
}
fn review_is_current(current: Option<&Rc<Cell<bool>>>, proposed: &Rc<Cell<bool>>) -> bool {
    !proposed.get() && current.is_some_and(|r| Rc::ptr_eq(r, proposed))
}
impl SshView {
    pub(crate) fn special_key_status(&self) -> Option<KeyStatus> {
        self.special_attempt.as_ref().map(|a| a.status)
    }
    pub(crate) fn special_key_description(&self, status: KeyStatus) -> String {
        let endpoint = self
            .special_attempt
            .as_ref()
            .filter(|a| a.status == status)
            .map_or("", |a| a.endpoint.as_str());
        format!(
            "{} · {} · 连接代次 {} · {}",
            endpoint,
            label(status.key),
            status.generation,
            outcome_label(status.outcome)
        )
    }
    pub(super) fn special_key_ready(&self, generation: u64) -> bool {
        self.special_attempt.is_none() && self.macro_input_ready(generation)
    }
    pub(crate) fn invalidate_special_review(&mut self) {
        if let Some(review) = self.special_review.take() {
            review.set(true);
        }
    }
    pub(super) fn poll_special_key(&mut self, cx: &mut Context<Self>) {
        let Some(a) = self.special_attempt.as_mut() else {
            return;
        };
        let Some(receipt) = a.task.as_mut().and_then(KeyTask::poll) else {
            return;
        };
        a.task = None;
        a.status.outcome = Some(
            if (receipt.lane, receipt.id, receipt.generation)
                == (a.status.lane, a.status.id, a.status.generation)
            {
                receipt.outcome
            } else {
                WriteOutcome::PotentiallyWritten
            },
        );
        cx.notify();
    }
    pub(crate) fn special_key_action(&mut self, status: KeyStatus, cx: &mut Context<Self>) {
        let Some(a) = self.special_attempt.as_ref().filter(|a| a.status == status) else {
            return;
        };
        if let Some(task) = &a.task {
            // Definitive receipt will say whether cancellation won before claim.
            task.cancel();
        } else {
            self.special_attempt = None;
        }
        cx.notify();
    }
    fn admit_special_key(
        &mut self,
        review: &Rc<Cell<bool>>,
        generation: u64,
        key: SpecialKey,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Result<(), Admission> {
        if !review_is_current(self.special_review.as_ref(), review)
            || !self.special_key_ready(generation)
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
        {
            return Err(Admission::Stale);
        }
        // Consume before any request. No second callback can issue another byte.
        self.invalidate_special_review();
        let (user, addr) = self.session.ssh_endpoint().ok_or(Admission::Unsupported)?;
        let endpoint = format!("{}{}@{}", self.label, user, addr);
        let task = self.session.reviewed_ssh_special_key(generation, key)?;
        let status = KeyStatus {
            lane: task.lane(),
            id: task.id(),
            generation: task.generation(),
            key,
            outcome: None,
        };
        self.special_attempt = Some(KeyAttempt {
            status,
            endpoint,
            task: Some(task),
        });
        self.selection = None;
        self.invalidate_select_all();
        cx.notify();
        Ok(())
    }
    pub(super) fn open_special_key(
        &mut self,
        generation: u64,
        key: SpecialKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.special_key_ready(generation)
            || !window.is_window_active()
            || !self.focus.is_rendered(window)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some((user, addr)) = self.session.ssh_endpoint() else {
            return;
        };
        let endpoint = format!("{}{}@{}", self.label, user, addr);
        // Do not leave a stale Files review alive behind this pane modal.
        let Some(modal) = self.begin_pane_modal(window, cx) else {
            return;
        };
        self.invalidate_special_review();
        self.abandon_ime();
        let token = Rc::new(Cell::new(false));
        self.special_review = Some(token.clone());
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
                key,
                endpoint,
                token: token.clone(),
                modal: modal.clone(),
                scope,
                dialog: None,
                notice: None,
                _subscriptions: [blur, inactive, changed],
            }
        });
        let child_render = child.clone();
        let token_closed = token.clone();
        let dialog = window.open_dialog(cx, move |dialog, window, _| {
            let token = token_closed.clone();
            let modal = modal.clone();
            dialog
                .title("明确发送 SSH 特殊键")
                .width((window.viewport_size().width - px(48.)).clamp(px(340.), px(590.)))
                .child(child_render.clone())
                .on_close(move |_, _, _| {
                    token.set(true);
                    modal.close();
                })
        });
        child.update(cx, |draft, cx| {
            draft.dialog = Some(dialog);
            draft.scope.focus(window, cx);
            cx.notify();
        });
        cx.notify();
    }
    pub(super) fn special_key_banner(&self, cx: &Context<Self>) -> Option<Div> {
        let status = self.special_key_status()?;
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .text_xs()
                .child(self.special_key_description(status))
                .child(
                    Button::new("special-key-receipt")
                        .xsmall()
                        .label(if status.outcome.is_none() {
                            "尝试取消未领取写入"
                        } else {
                            "确认已知悉回执"
                        })
                        .on_click(
                            cx.listener(move |pane, _, _, cx| pane.special_key_action(status, cx)),
                        ),
                ),
        )
    }
}
struct Review {
    owner: WeakEntity<SshView>,
    generation: u64,
    key: SpecialKey,
    endpoint: String,
    token: Rc<Cell<bool>>,
    modal: PaneModalToken,
    scope: FocusHandle,
    dialog: Option<DialogId>,
    notice: Option<&'static str>,
    _subscriptions: [Subscription; 3],
}
impl Review {
    fn live(&self, window: &Window, cx: &App) -> bool {
        !self.token.get()
            && !self.modal.is_closed()
            && window.is_window_active()
            && self.scope.contains_focused(window, cx)
            && self.owner.upgrade().is_some_and(|p| {
                if !self
                    .modal
                    .matches(p.entity_id(), window.window_handle().window_id())
                {
                    return false;
                }
                let p = p.read(cx);
                p.focus.is_rendered(window)
                    && p.special_key_ready(self.generation)
                    && review_is_current(p.special_review.as_ref(), &self.token)
            })
    }
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.token.set(true);
        if let Some(id) = self.dialog.take() {
            window.close_dialog_by_id(id, cx);
        }
        self.modal.close();
        cx.notify();
    }
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(window, cx) {
            return;
        }
        let result = self.owner.update(cx, |p, cx| {
            p.admit_special_key(&self.token, self.generation, self.key, window, cx)
        });
        if matches!(result, Ok(Ok(()))) {
            self.close(window, cx);
        } else {
            self.token.set(true);
            self.notice = Some("未获新写入任务，连接或审核已失效/忙；请关闭并核对，不自动重试。");
            cx.notify();
        }
    }
}
impl Render for Review {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.live(window, cx);
        div().track_focus(&self.scope).flex().flex_col().gap_2()
            .child(format!("目标：{}；原连接代次 {}",self.endpoint,self.generation))
            .child(format!("只发送一次 {} 单字节。",label(self.key)))
            .child("远端终端模式决定实际效果，可能中断、挂起进程或结束输入。不会广播、记录宏、追加回车或自动重试。")
            .children(self.notice.map(|notice| div().text_xs().child(notice)))
            .child(Button::new("special-confirm").label("确认发送上述特殊键").disabled(!live).on_click(cx.listener(|d,_,w,cx|d.confirm(w,cx))))
            .child(Button::new("special-cancel").label("取消／关闭审核").on_click(cx.listener(|d,_,w,cx|d.close(w,cx))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn review_identity_consumed_and_stale_callback_never_revives() {
        let first = Rc::new(Cell::new(false));
        let sibling = Rc::new(Cell::new(false));
        assert!(review_is_current(Some(&first), &first));
        assert!(!review_is_current(Some(&sibling), &first));
        first.set(true);
        assert!(!review_is_current(Some(&first), &first));
        assert!(!review_is_current(None, &sibling));
        assert!(review_is_current(Some(&sibling), &sibling));
    }
    #[::core::prelude::v1::test]
    fn receipts_never_claim_remote_effect_or_retry() {
        assert!(outcome_label(Some(WriteOutcome::ChannelAccepted)).contains("不代表"));
        assert!(outcome_label(Some(WriteOutcome::PotentiallyWritten)).contains("可能"));
        assert_eq!(
            outcome_label(Some(WriteOutcome::QueuedOnly)),
            outcome_label(Some(WriteOutcome::PotentiallyWritten))
        );
    }
}
