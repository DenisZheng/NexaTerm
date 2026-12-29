//! 单个窗格的临时认证输入框。配置与日志均不持有口令或密码。

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    *,
};
use session_core::{KeyPassphrase, PaneStatus, SshPassword};

use super::{SshView, ssh_restore::RestoreProof};

#[derive(Clone, Copy, PartialEq, Eq)]
struct PromptTicket {
    generation: u64,
    input: u64,
}

pub(super) struct AuthPrompt {
    field: Entity<InputState>,
    scope: FocusHandle,
    ticket: PromptTicket,
    _lifecycle: [Subscription; 3],
}

fn is_password(state: &PaneStatus) -> bool {
    matches!(
        state,
        PaneStatus::PasswordRequired | PaneStatus::PasswordRejected
    )
}

fn keeps_prompt(open: PromptTicket, event: PromptTicket, generation: u64, waiting: bool) -> bool {
    waiting && open == event && open.generation == generation
}

impl SshView {
    pub(crate) fn owns_keyboard_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.is_focused(window)
            || self
                .auth_prompt
                .as_ref()
                .is_some_and(|prompt| prompt.scope.contains_focused(window, cx))
    }

    pub(super) fn open_auth_prompt(
        &mut self,
        generation: u64,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.session.status().awaits_secret()
            || generation != self.session.generation()
            || self.auth_prompt.is_some()
        {
            return;
        }
        if self.session.is_restore_controlled()
            && self.verified_restore_viewport(proof, window, cx).is_none()
        {
            return;
        }
        let password = is_password(self.session.status());
        let field = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if password {
                    "本次 SSH 登录密码"
                } else {
                    "本地私钥口令"
                })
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
                    .auth_prompt
                    .as_ref()
                    .is_some_and(|p| p.ticket == ticket)
            {
                cx.notify();
            }
        });
        self.notice = None;
        self.auth_prompt = Some(AuthPrompt {
            field: field.clone(),
            scope,
            ticket,
            _lifecycle: [focus_out, inactive, edits],
        });
        field.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn clear_auth_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = self.auth_prompt.take() {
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
            .auth_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.ticket == ticket)
        {
            self.clear_auth_prompt(window, cx);
        }
    }

    fn submit_auth_prompt(
        &mut self,
        ticket: PromptTicket,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.auth_prompt.as_ref() else {
            return;
        };
        if !keeps_prompt(
            prompt.ticket,
            ticket,
            self.session.generation(),
            self.session.status().awaits_secret(),
        ) || !window.is_window_active()
            || !prompt.scope.contains_focused(window, cx)
        {
            self.dismiss_matching_prompt(ticket, window, cx);
            return;
        }
        let restored = if self.session.is_restore_controlled() {
            let Some(viewport) = self.verified_restore_viewport(proof, window, cx) else {
                self.clear_auth_prompt(window, cx);
                self.notice = Some("恢复窗格布局或连接配置已变化，未发送认证信息。");
                cx.notify();
                return;
            };
            let Some(gate) = self.restored_retry_gate() else {
                self.clear_auth_prompt(window, cx);
                return;
            };
            Some((gate, viewport))
        } else {
            None
        };
        // Rope 直接生成一份 String，不另建 SharedString 或修剪空格。
        let value = prompt.field.read(cx).text().to_string();
        let started = if is_password(self.session.status()) {
            let password = SshPassword::new(value);
            self.clear_auth_prompt(window, cx);
            password.map(|password| {
                if let Some((gate, viewport)) = &restored {
                    self.session.retry_restored_with_password(
                        ticket.generation,
                        gate,
                        Some(*viewport),
                        password,
                    )
                } else {
                    self.session
                        .retry_with_password(ticket.generation, password)
                }
            })
        } else {
            let phrase = KeyPassphrase::new(value);
            self.clear_auth_prompt(window, cx);
            phrase.map(|phrase| {
                if let Some((gate, viewport)) = &restored {
                    self.session.retry_restored_with_passphrase(
                        ticket.generation,
                        gate,
                        Some(*viewport),
                        phrase,
                    )
                } else {
                    self.session
                        .retry_with_passphrase(ticket.generation, phrase)
                }
            })
        };
        let Some(started) = started else {
            self.notice = Some("输入不能为空或超过 4096 字节，请重新输入。");
            self.focus.focus(window, cx);
            cx.notify();
            return;
        };
        if !started && restored.is_some() {
            self.notice = Some("认证未发送，请重新核对当前恢复窗格。");
        }
        if started {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_auth_prompt(
        &self,
        proof: Option<RestoreProof>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let prompt = self.auth_prompt.as_ref()?;
        if !keeps_prompt(
            prompt.ticket,
            prompt.ticket,
            self.session.generation(),
            self.session.status().awaits_secret(),
        ) {
            return None;
        }
        let ticket = prompt.ticket;
        let password = is_password(self.session.status());
        let empty = prompt.field.read(cx).text().len() == 0;
        Some(
            div()
                .id((
                    if password {
                        "ssh-password"
                    } else {
                        "ssh-key-passphrase"
                    },
                    cx.entity_id(),
                ))
                .track_focus(&prompt.scope)
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .py_1()
                .child(div().text_xs().whitespace_normal().child(if password {
                    "密码仅用于本次 SSH 登录，重连重新核验主机指纹。切离输入区将清空。"
                } else {
                    "口令仅用于这次本地解锁。切离输入区将清空。"
                }))
                .child(Input::new(&prompt.field).small())
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new(if password {
                                "ssh-connect-password"
                            } else {
                                "ssh-unlock-key"
                            })
                            .label(if password {
                                "使用密码连接"
                            } else {
                                "解锁并连接"
                            })
                            .small()
                            .primary()
                            .disabled(empty)
                            .on_click(cx.listener(
                                move |pane, _, window, cx| {
                                    pane.submit_auth_prompt(ticket, proof, window, cx)
                                },
                            )),
                        )
                        .child(
                            Button::new(if password {
                                "ssh-cancel-password"
                            } else {
                                "ssh-cancel-unlock"
                            })
                            .label("取消")
                            .small()
                            .ghost()
                            .on_click(cx.listener(
                                move |pane, _, window, cx| {
                                    if pane.auth_prompt.as_ref().is_some_and(|p| {
                                        keeps_prompt(
                                            p.ticket,
                                            ticket,
                                            pane.session.generation(),
                                            pane.session.status().awaits_secret(),
                                        )
                                    }) {
                                        pane.clear_auth_prompt(window, cx);
                                        pane.session.disconnect();
                                        pane.focus.focus(window, cx);
                                        cx.notify();
                                    }
                                },
                            )),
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
