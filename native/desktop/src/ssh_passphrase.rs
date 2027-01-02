//! 单个窗格的临时认证输入框。配置与日志均不持有口令或密码。

use gpui_kit::{
    component::{
        Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
    },
    *,
};
use session_core::{AttemptInputs, KeyPassphrase, PaneStatus, SshPassword, proxy::ProxyCredential};

use super::{
    SshView, ssh_advanced_ui::AdvancedAuthReview, ssh_mixed_ui::MixedAuthReview,
    ssh_restore::RestoreProof,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct PromptTicket {
    generation: u64,
    input: u64,
}

pub(super) struct AuthPrompt {
    proxy_user: Option<Entity<InputState>>,
    proxy_password: Option<Entity<InputState>>,
    ssh_field: Option<Entity<InputState>>,
    scope: FocusHandle,
    ticket: PromptTicket,
    advanced: Option<AdvancedAuthReview>,
    mixed: Option<MixedAuthReview>,
    _lifecycle: Vec<Subscription>,
}
impl AuthPrompt {
    fn fields(&self) -> impl Iterator<Item = &Entity<InputState>> {
        self.proxy_user
            .iter()
            .chain(self.proxy_password.iter())
            .chain(self.ssh_field.iter())
    }
}
fn proxy_only(state: &PaneStatus) -> bool {
    matches!(
        state,
        PaneStatus::ProxyCredentialRequired | PaneStatus::ProxyCredentialRejected
    )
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
            || ((self.live_search.is_some() || self.full_selection.is_some())
                && self.search_scope.contains_focused(window, cx))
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
        if self.mixed.is_none()
            && self.session.is_restore_controlled()
            && self.verified_restore_viewport(proof, window, cx).is_none()
        {
            return;
        }
        let advanced = if self.mixed.is_none() && self.session.is_saved_advanced() {
            let Some(review) = self.advanced_auth_review(proof, window, cx) else {
                self.retire_ephemeral_proxy_attempt(window, cx);
                self.notice = Some(crate::localization::tr(
                    cx,
                    crate::localization::UiMessage::AdvancedSshReviewRefused,
                ));
                cx.notify();
                return;
            };
            Some(review)
        } else {
            None
        };
        let password = is_password(self.session.status());
        let needs_proxy = self.session.requires_proxy_credential();
        let only_proxy = proxy_only(self.session.status());
        if only_proxy && !needs_proxy {
            return;
        }
        let mixed = if self.mixed.is_some() {
            if needs_proxy || only_proxy {
                return;
            }
            let Some(review) = self.mixed_auth_review(proof, window, cx) else {
                self.notice = Some(crate::localization::tr(
                    cx,
                    crate::localization::UiMessage::AdvancedSshReviewRefused,
                ));
                cx.notify();
                return;
            };
            Some(review)
        } else {
            None
        };
        let proxy_user = needs_proxy.then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("本次代理用户名")
                    .context_menu(false)
            })
        });
        let proxy_password = needs_proxy.then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("本次代理密码")
                    .masked(true)
                    .context_menu(false)
            })
        });
        let ssh_field = (!only_proxy).then(|| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(if password {
                        "本次 SSH 登录密码"
                    } else {
                        "本地私钥口令"
                    })
                    .masked(true)
                    .context_menu(false)
            })
        });
        let first = proxy_user
            .as_ref()
            .or(ssh_field.as_ref())
            .expect("one prompt field")
            .clone();
        let scope = cx.focus_handle();
        let ticket = PromptTicket {
            generation,
            input: first.entity_id().as_u64(),
        };
        let focus_out = cx.on_focus_out(&scope, window, move |pane, _, window, cx| {
            pane.dismiss_matching_prompt(ticket, window, cx);
        });
        let inactive = cx.observe_window_activation(window, move |pane, window, cx| {
            if !window.is_window_active() {
                pane.dismiss_matching_prompt(ticket, window, cx);
            }
        });
        let mut lifecycle = vec![focus_out, inactive];
        for field in proxy_user
            .iter()
            .chain(proxy_password.iter())
            .chain(ssh_field.iter())
        {
            lifecycle.push(cx.subscribe(field, move |pane, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && pane
                        .auth_prompt
                        .as_ref()
                        .is_some_and(|p| p.ticket == ticket)
                {
                    cx.notify();
                }
            }));
        }
        window.invalidate_interaction_scope();
        self.revoke_mcp_monitor();
        self.notice = None;
        self.auth_prompt = Some(AuthPrompt {
            proxy_user,
            proxy_password,
            ssh_field,
            scope,
            ticket,
            advanced,
            mixed,
            _lifecycle: lifecycle,
        });
        first.focus_handle(cx).focus(window, cx);
        if self.mixed.is_some() {
            self.start_polling(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn clear_auth_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.auth_prompt.is_some() {
            window.invalidate_interaction_scope();
            self.revoke_mcp_monitor();
        }
        if let Some(prompt) = self.auth_prompt.take() {
            if prompt.mixed.is_some() {
                self.cancel_pending_mixed_ui(cx);
            }
            // set_value 重置撤销历史和输入法暂存；replace_all 会保留历史。
            for field in prompt.fields() {
                field.update(cx, |input, cx| input.set_value("", window, cx));
            }
            cx.notify();
        }
    }

    pub(super) fn poll_mixed_auth_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(review) = self.auth_prompt.as_ref().and_then(|prompt| prompt.mixed)
            && !self.mixed_auth_lifetime_current(review, window, cx)
        {
            self.clear_auth_prompt(window, cx);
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
            if self.session.is_ephemeral_advanced_proxy() {
                self.retire_ephemeral_proxy_attempt(window, cx);
            } else {
                self.clear_auth_prompt(window, cx);
            }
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
        let restored = if self.mixed.is_none() && self.session.is_restore_controlled() {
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
        if self.mixed.is_some()
            && !prompt
                .mixed
                .is_some_and(|review| self.mixed_auth_scope_current(review, proof, window, cx))
        {
            self.clear_auth_prompt(window, cx);
            self.notice = Some(crate::localization::tr(
                cx,
                crate::localization::UiMessage::AdvancedSshReviewRefused,
            ));
            cx.notify();
            return;
        }
        if self.mixed.is_none()
            && self.session.is_saved_advanced()
            && !prompt
                .advanced
                .as_ref()
                .is_some_and(|review| self.advanced_auth_scope_current(review, proof, window, cx))
        {
            self.clear_auth_prompt(window, cx);
            self.retire_ephemeral_proxy_attempt(window, cx);
            self.notice = Some(crate::localization::tr(
                cx,
                crate::localization::UiMessage::AdvancedSshReviewRefused,
            ));
            cx.notify();
            return;
        }
        // Never consume an unfinished IME composition. On the initial
        // proxy prompt the SSH field does not exist, so no SSH secret can
        // be supplied before a successful host-key verification.
        if prompt.fields().any(|field| field.read(cx).is_composing()) {
            return;
        }
        // Capture the opaque, non-rearming GPUI epoch before reading
        // any secret. This is only revocation evidence, never authorization.
        // The current prompt reset/focus transition invalidates this strict
        // witness; therefore the production entry remains hard disabled
        // until a transaction-specific self-transition bridge is proven.
        let transfer = if self.session.is_ephemeral_advanced_proxy() {
            if !crate::workspace::EPHEMERAL_PROXY_LAUNCH_PROVEN {
                self.retire_ephemeral_proxy_attempt(window, cx);
                return;
            }
            let Some(witness) = window.interaction_scope_witness(cx) else {
                self.retire_ephemeral_proxy_attempt(window, cx);
                return;
            };
            if !witness.is_current() {
                self.retire_ephemeral_proxy_attempt(window, cx);
                return;
            }
            Some(
                session_core::ephemeral_proxy_transfer::EphemeralProxyTransfer::new(move || {
                    witness.is_current()
                }),
            )
        } else {
            None
        };
        let mut inputs = AttemptInputs::new();
        if let (Some(user), Some(password)) = (&prompt.proxy_user, &prompt.proxy_password) {
            let username = user.read(cx).text().to_string();
            let password = password.read(cx).text().to_string();
            let Ok(credential) = ProxyCredential::new(username, password) else {
                self.clear_auth_prompt(window, cx);
                self.notice = Some("代理用户名及密码必须为 1–255 字节且不含控制字符。");
                self.focus.focus(window, cx);
                cx.notify();
                return;
            };
            inputs = inputs.with_proxy(credential);
        }
        if let Some(field) = &prompt.ssh_field {
            let value = field.read(cx).text().to_string();
            if is_password(self.session.status()) {
                let Some(password) = SshPassword::new(value) else {
                    self.clear_auth_prompt(window, cx);
                    self.notice = Some("SSH 密码不能为空或超过 4096 字节。");
                    self.focus.focus(window, cx);
                    cx.notify();
                    return;
                };
                inputs = inputs.with_password(password);
            } else {
                let Some(phrase) = KeyPassphrase::new(value) else {
                    self.clear_auth_prompt(window, cx);
                    self.notice = Some("私钥口令不能为空或超过 4096 字节。");
                    self.focus.focus(window, cx);
                    cx.notify();
                    return;
                };
                inputs = inputs.with_passphrase(phrase);
            }
        }
        let advanced = self
            .auth_prompt
            .as_mut()
            .and_then(|prompt| prompt.advanced.take());
        let mixed = self
            .auth_prompt
            .as_mut()
            .and_then(|prompt| prompt.mixed.take());
        self.clear_auth_prompt(window, cx);
        let started = if self.mixed.is_some() {
            mixed.is_some_and(|review| self.retry_mixed_ui(review, proof, window, cx, inputs))
        } else if self.session.is_saved_advanced() {
            advanced.is_some_and(|review| {
                self.retry_advanced_ui(
                    ticket.generation,
                    review,
                    proof,
                    window,
                    cx,
                    inputs,
                    transfer,
                )
            })
        } else if let Some((gate, viewport)) = &restored {
            self.session.retry_restored_with_inputs(
                ticket.generation,
                gate,
                Some(*viewport),
                inputs,
            )
        } else {
            self.session.retry_with_inputs(ticket.generation, inputs)
        };
        if !started {
            self.retire_ephemeral_proxy_attempt(window, cx);
            self.notice = Some("认证方式、代理凭据或窗格已变化，未发送；请重新核对。");
            self.focus.focus(window, cx);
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
        let only_proxy = proxy_only(self.session.status());
        let empty = prompt
            .fields()
            .any(|field| field.read(cx).text().len() == 0 || field.read(cx).is_composing());
        Some(
            div()
                .id((
                    if only_proxy { "ssh-proxy-credentials" } else if password { "ssh-password" } else { "ssh-key-passphrase" },
                    cx.entity_id(),
                ))
                .track_focus(&prompt.scope)
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .py_1()
                .children(prompt.proxy_user.as_ref().map(|user| {
                    div().flex().flex_col().gap_1().child(div().text_xs().whitespace_normal().child(
                        if only_proxy {
                            "代理用户名/密码在代理链路中明文发送；只使用可信代理。此步骤不提供 SSH 凭据。"
                        } else {
                            "前次代理凭据已消费；新尝试须重新输入代理与 SSH 凭据。SSH 指纹重新核验后才使用 SSH 凭据。"
                        }
                    )).child(Input::new(user).small())
                }))
                .children(prompt.proxy_password.as_ref().map(|field| Input::new(field).small()))
                .children(prompt.ssh_field.as_ref().map(|field| {
                    div().flex().flex_col().gap_1().child(div().text_xs().whitespace_normal().child(if password {
                        "密码仅用于本次 SSH 登录，重连重新核验主机指纹。切离输入区将清空。"
                    } else {
                        "口令仅用于这次本地解锁。切离输入区将清空。"
                    })).child(Input::new(field).small())
                }))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new(if only_proxy { "ssh-connect-proxy" } else if password { "ssh-connect-password" } else { "ssh-unlock-key" })
                            .label(if only_proxy { "通过代理连接" } else if password { "使用密码连接" } else { "解锁并连接" })
                            .small()
                            .primary()
                            .disabled(empty || (self.session.is_saved_advanced() && proof.is_none()))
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
