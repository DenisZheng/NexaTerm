//! 单个窗格的临时私钥口令编辑框。连接目标、配置与日志均不持有口令。

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    *,
};
use session_core::{KeyPassphrase, PaneStatus};

use super::SshView;

#[derive(Clone, Copy, PartialEq, Eq)]
struct PromptTicket {
    generation: u64,
    input: u64,
}

pub(super) struct PassphrasePrompt {
    field: Entity<InputState>,
    scope: FocusHandle,
    ticket: PromptTicket,
    _lifecycle: [Subscription; 3],
}

pub(super) fn awaits_passphrase(state: &PaneStatus) -> bool {
    matches!(
        state,
        PaneStatus::PassphraseRequired | PaneStatus::PassphraseRejected
    )
}

fn keeps_prompt(open: PromptTicket, event: PromptTicket, generation: u64, waiting: bool) -> bool {
    waiting && open == event && open.generation == generation
}

impl SshView {
    pub(super) fn open_passphrase(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !awaits_passphrase(self.session.status())
            || generation != self.session.generation()
            || self.passphrase_prompt.is_some()
        {
            return;
        }
        let field = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("本地私钥口令")
                .masked(true)
                .context_menu(false)
        });
        let scope = cx.focus_handle();
        let ticket = PromptTicket {
            generation,
            input: field.entity_id().as_u64(),
        };
        let focus_out = cx.on_focus_out(&scope, window, move |pane, _, window, cx| {
            pane.dismiss_matching_prompt(ticket, window, cx);
        });
        let inactive = cx.observe_window_activation(window, move |pane, window, cx| {
            if !window.is_window_active() {
                pane.dismiss_matching_prompt(ticket, window, cx);
            }
        });
        let edits = cx.subscribe(&field, move |pane, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && pane
                    .passphrase_prompt
                    .as_ref()
                    .is_some_and(|p| p.ticket == ticket)
            {
                cx.notify();
            }
        });
        self.notice = None;
        self.passphrase_prompt = Some(PassphrasePrompt {
            field: field.clone(),
            scope,
            ticket,
            _lifecycle: [focus_out, inactive, edits],
        });
        field.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn clear_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = self.passphrase_prompt.take() {
            // set_value 重置撤销历史和输入法暂存；replace_all 会保留历史。
            prompt
                .field
                .update(cx, |input, cx| input.set_value("", window, cx));
            cx.notify();
        }
    }

    fn dismiss_matching_prompt(
        &mut self,
        ticket: PromptTicket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .passphrase_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.ticket == ticket)
        {
            self.clear_passphrase(window, cx);
        }
    }

    fn submit_passphrase(
        &mut self,
        ticket: PromptTicket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.passphrase_prompt.as_ref() else {
            return;
        };
        if !keeps_prompt(
            prompt.ticket,
            ticket,
            self.session.generation(),
            awaits_passphrase(self.session.status()),
        ) || !window.is_window_active()
            || !prompt.scope.contains_focused(window, cx)
        {
            self.dismiss_matching_prompt(ticket, window, cx);
            return;
        }
        // Rope 直接生成一份 String，不再经过另一个级别的 SharedString。
        let passphrase = KeyPassphrase::new(prompt.field.read(cx).text().to_string());
        self.clear_passphrase(window, cx);
        let Some(passphrase) = passphrase else {
            self.notice = Some("口令不能为空或超过 4096 字节，请重新输入。");
            self.focus.focus(window, cx);
            cx.notify();
            return;
        };
        if self
            .session
            .retry_with_passphrase(ticket.generation, passphrase)
        {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_passphrase(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let prompt = self.passphrase_prompt.as_ref()?;
        if !keeps_prompt(
            prompt.ticket,
            prompt.ticket,
            self.session.generation(),
            awaits_passphrase(self.session.status()),
        ) {
            return None;
        }
        let ticket = prompt.ticket;
        let empty = prompt.field.read(cx).text().len() == 0;
        Some(
            div()
                .id(("ssh-key-passphrase", cx.entity_id()))
                .track_focus(&prompt.scope)
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .py_1()
                .child(
                    div()
                        .text_xs()
                        .whitespace_normal()
                        .child("口令仅用于这次本地解锁。切离输入区将清空。"),
                )
                .child(Input::new(&prompt.field).small())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new("ssh-unlock-key")
                                .label("解锁并连接")
                                .small()
                                .primary()
                                .disabled(empty)
                                .on_click(cx.listener(move |pane, _, window, cx| {
                                    pane.submit_passphrase(ticket, window, cx)
                                })),
                        )
                        .child(
                            Button::new("ssh-cancel-unlock")
                                .label("取消")
                                .small()
                                .ghost()
                                .on_click(cx.listener(move |pane, _, window, cx| {
                                    if pane.passphrase_prompt.as_ref().is_some_and(|p| {
                                        keeps_prompt(
                                            p.ticket,
                                            ticket,
                                            pane.session.generation(),
                                            awaits_passphrase(pane.session.status()),
                                        )
                                    }) {
                                        pane.clear_passphrase(window, cx);
                                        pane.session.disconnect();
                                        pane.focus.focus(window, cx);
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{PromptTicket, keeps_prompt};

    #[test]
    fn stale_prompt_event_cannot_target_reopened_input_or_next_generation() {
        let now = PromptTicket {
            generation: 7,
            input: 2,
        };
        assert!(keeps_prompt(now, now, 7, true));
        assert!(!keeps_prompt(
            now,
            PromptTicket { input: 1, ..now },
            7,
            true
        ));
        assert!(!keeps_prompt(now, now, 8, true));
        assert!(!keeps_prompt(now, now, 7, false));
    }
}
