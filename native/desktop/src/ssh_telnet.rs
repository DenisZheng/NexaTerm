//! Plaintext Telnet review bound to a specific pane/window/actual layout.
//! Reuses the exact one-shot layout proof used by SSH jump and vault lanes.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::profiles::protocol_templates::{PreparedProtocolTemplate, ProtocolDraft};
use session_core::telnet_protocol::{BackspaceMode, EnterMode};
use ssh_jump::JumpLayout;
use ssh_restore::{LayoutStamp, RestoreProof};

pub(super) struct TelnetLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    layout: JumpLayout,
    template_bound: bool,
    template: Option<PreparedProtocolTemplate>,
}
impl TelnetLink {
    pub(super) fn new(workspace: WeakEntity<Workspace>, window: &Window) -> Self {
        Self {
            workspace,
            window: window.window_handle().window_id(),
            layout: Default::default(),
            template_bound: false,
            template: None,
        }
    }
}
pub(super) fn enter_label(mode: EnterMode) -> &'static str {
    match mode {
        EnterMode::Cr => "CR",
        EnterMode::Lf => "LF",
        EnterMode::CrLf => "CRLF",
    }
}
pub(super) fn backspace_label(mode: BackspaceMode) -> &'static str {
    match mode {
        BackspaceMode::Del => "DEL",
        BackspaceMode::CtrlH => "Ctrl+H",
    }
}
impl SshView {
    pub(crate) fn bind_telnet_template(&mut self, prepared: Option<PreparedProtocolTemplate>) {
        if let Some(link) = self.telnet.as_mut() {
            link.template_bound = prepared.is_some();
            link.template = prepared;
        }
    }
    pub(crate) fn bind_telnet_scope(
        &mut self,
        scope: Option<RestoreScope>,
        cx: &mut Context<Self>,
    ) {
        if self.session.pending_telnet_review().is_some()
            && self.telnet.as_mut().is_some_and(|t| t.layout.bind(scope))
        {
            cx.notify();
        } else {
            self.cancel_pending_telnet(cx);
        }
    }
    pub(crate) fn cancel_pending_telnet(&mut self, cx: &mut Context<Self>) {
        if self.session.cancel_pending_telnet() {
            if let Some(link) = self.telnet.as_mut() {
                link.layout.retire();
                link.template = None;
            }
            self.notice = Some("Telnet 审核已取消或布局失效；未连接。");
            cx.notify();
        }
    }
    fn current_telnet_scope(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreScope> {
        let link = self.telnet.as_ref()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.quick_search_allowed()
        {
            return None;
        }
        // Same exact active single-pane visibility/ownership gate as Jump.
        link.workspace
            .upgrade()?
            .read(cx)
            .jump_scope(cx.entity_id())
    }
    pub(super) fn telnet_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        self.session.pending_telnet_review()?;
        let current = self.current_telnet_scope(window, cx);
        let proof = self.telnet.as_mut()?.layout.render(current);
        if proof.is_none() {
            self.cancel_pending_telnet(cx);
        }
        proof
    }
    pub(super) fn telnet_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.telnet.as_ref()?.layout.stamp.clone(), proof?))
    }
    pub(super) fn start_reviewed_telnet(
        &mut self,
        generation: u64,
        review_id: u64,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation
            || self.session.pending_telnet_review() != Some(review_id)
        {
            // Stale button must not retire a new review in the same pane.
            return;
        }
        let current = self.current_telnet_scope(window, cx);
        let viewport = self
            .telnet
            .as_ref()
            .and_then(|t| t.layout.viewport(current, proof?));
        if viewport.is_none() {
            self.cancel_pending_telnet(cx);
            return;
        }
        if let Some(link) = self.telnet.as_mut() {
            if link.template_bound {
                let current = link
                    .template
                    .take()
                    .and_then(|guard| guard.confirm_current().ok());
                if !matches!(current,Some(ProtocolDraft::Telnet(ref config)) if Some(config)==self.session.telnet_config())
                {
                    self.cancel_pending_telnet(cx);
                    self.notice = Some("本机模板已变化或审核已失效；请从目录重新选择，未连接。");
                    cx.notify();
                    return;
                }
            }
            link.layout.retire();
        }
        // The sole explicit plaintext confirmation action. Core review
        // freezes the actual measured viewport and original config.
        if self
            .session
            .admit_telnet(generation, review_id, viewport, true)
        {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            self.notice = Some("Telnet 审核未获准；未自动重试。");
        }
        cx.notify();
    }
    pub(super) fn reopen_telnet_review(
        &mut self,
        generation: u64,
        previous: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.telnet.as_ref().is_some_and(|link| link.template_bound) {
            self.notice = Some("模板连接，请重新从本机目录选择；未自动重连。");
            cx.notify();
            return;
        }
        let Some(scope) = self.current_telnet_scope(window, cx) else {
            return;
        };
        if !self.session.reopen_telnet_review(generation, previous) {
            return;
        }
        let Some(link) = self.telnet.as_mut() else {
            self.cancel_pending_telnet(cx);
            return;
        };
        // Fresh one-shot stamp and nonce; render/measure/confirm anew.
        link.layout = JumpLayout::default();
        if !link.layout.bind(Some(scope)) {
            self.cancel_pending_telnet(cx);
            return;
        }
        self.notice = None;
        self.focus.focus(window, cx);
        cx.notify();
    }
    pub(super) fn telnet_review_panel(&self) -> Option<Div> {
        self.session.pending_telnet_review()?;
        let config = self.session.telnet_config()?;
        Some(div().flex().flex_col().gap_1().p_1()
            .child(div().text_xs().child("实验性 Telnet：直接明文 TCP，无加密、主机身份校验或 SSH 凭据保护。请勿发送敏感数据；确认前无网络请求，失败不自动重连。"))
            .child(div().text_xs().child(format!("目标 {} · Enter {} · Backspace {}",config.authority(),enter_label(config.enter()),backspace_label(config.backspace())))))
    }
}
