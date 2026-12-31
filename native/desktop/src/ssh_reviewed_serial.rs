//! Saved serial template launch: exact single pane + measured layout, no
//! automatic device opening or fallback to the ordinary serial poll path.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::{
    profiles::protocol_templates::{PreparedProtocolTemplate, ProtocolDraft},
    serial::SerialConfig,
};
use ssh_jump::JumpLayout;
use ssh_restore::{LayoutStamp, RestoreProof};

pub(crate) fn reviewed_serial_summary(config: &SerialConfig) -> String {
    format!(
        "{} · {} baud · 数据位 {:?} · 校验 {:?} · 停止位 {:?} · 流控 {:?} · 退格 {:?}",
        config.port,
        config.baud_rate,
        config.data_bits,
        config.parity,
        config.stop_bits,
        config.flow_control,
        config.backspace
    )
}
pub(super) struct SerialReviewLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    layout: JumpLayout,
    label: String,
    prepared: Option<PreparedProtocolTemplate>,
    scope: FocusHandle,
    _focus_leave: Subscription,
}
impl SerialReviewLink {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        label: String,
        prepared: PreparedProtocolTemplate,
        cx: &mut Context<SshView>,
    ) -> Self {
        let scope = cx.focus_handle();
        let leave = cx.on_focus_out(&scope, window, |pane: &mut SshView, _, _, cx| {
            pane.cancel_pending_reviewed_serial(cx)
        });
        scope.focus(window, cx);
        Self {
            workspace,
            window: window.window_handle().window_id(),
            layout: Default::default(),
            label,
            prepared: Some(prepared),
            scope,
            _focus_leave: leave,
        }
    }
}
fn confirm_saved_serial(
    prepared: PreparedProtocolTemplate,
    expected: &SerialConfig,
) -> Option<SerialConfig> {
    match prepared.confirm_current().ok()? {
        ProtocolDraft::Serial(config) if &config == expected => Some(config),
        _ => None,
    }
}
impl SshView {
    pub(super) fn reviewed_serial_focus_scope(&self) -> Option<FocusHandle> {
        self.session.pending_reviewed_serial_review()?;
        Some(self.reviewed_serial.as_ref()?.scope.clone())
    }

    pub(crate) fn bind_reviewed_serial_scope(
        &mut self,
        scope: Option<RestoreScope>,
        cx: &mut Context<Self>,
    ) {
        if self.session.pending_reviewed_serial_review().is_some()
            && self
                .reviewed_serial
                .as_mut()
                .is_some_and(|link| link.layout.bind(scope))
        {
            cx.notify();
        } else {
            self.cancel_pending_reviewed_serial(cx);
        }
    }
    pub(crate) fn cancel_pending_reviewed_serial(&mut self, cx: &mut Context<Self>) {
        if self.session.cancel_pending_reviewed_serial() {
            if let Some(link) = self.reviewed_serial.as_mut() {
                link.layout.retire();
                link.prepared = None;
            }
            self.notice = Some("串口模板审核已取消或布局失效；未打开设备。");
            cx.notify();
        }
    }
    fn current_reviewed_serial_scope(
        &self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreScope> {
        let link = self.reviewed_serial.as_ref()?;
        if !w.is_window_active()
            || w.window_handle().window_id() != link.window
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.quick_search_allowed()
        {
            return None;
        }
        link.workspace
            .upgrade()?
            .read(cx)
            .jump_scope(cx.entity_id())
    }
    pub(super) fn reviewed_serial_render(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        self.session.pending_reviewed_serial_review()?;
        let current = self.current_reviewed_serial_scope(w, cx);
        let proof = self.reviewed_serial.as_mut()?.layout.render(current);
        if proof.is_none() {
            self.cancel_pending_reviewed_serial(cx);
        }
        proof
    }
    pub(super) fn reviewed_serial_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.reviewed_serial.as_ref()?.layout.stamp.clone(), proof?))
    }
    pub(super) fn start_reviewed_serial(
        &mut self,
        generation: u64,
        review_id: u128,
        proof: Option<RestoreProof>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation
            || self.session.pending_reviewed_serial_review() != Some(review_id)
        {
            return;
        }
        let current = self.current_reviewed_serial_scope(w, cx);
        let viewport = self
            .reviewed_serial
            .as_ref()
            .and_then(|link| link.layout.viewport(current, proof?));
        if viewport.is_none()
            || !self.focus.is_rendered(w)
            || !self
                .reviewed_serial
                .as_ref()
                .is_some_and(|link| link.scope.contains_focused(w, cx))
        {
            self.cancel_pending_reviewed_serial(cx);
            return;
        }
        let Some(expected) = self.session.reviewed_serial_config().cloned() else {
            self.cancel_pending_reviewed_serial(cx);
            return;
        };
        let Some(link) = self.reviewed_serial.as_mut() else {
            self.cancel_pending_reviewed_serial(cx);
            return;
        };
        let Some(config) = link
            .prepared
            .take()
            .and_then(|prepared| confirm_saved_serial(prepared, &expected))
        else {
            self.cancel_pending_reviewed_serial(cx);
            self.notice = Some("本机串口模板已变化或无法核对；未打开设备，请重新选择。");
            cx.notify();
            return;
        };
        link.layout.retire();
        if current.is_none()
            || current != self.current_reviewed_serial_scope(w, cx)
            || !self
                .reviewed_serial
                .as_ref()
                .is_some_and(|link| link.scope.contains_focused(w, cx))
        {
            self.cancel_pending_reviewed_serial(cx);
            return;
        }
        // Explicit click is the sole acknowledgment. Core snapshots the exact
        // immutable config and measured viewport; worker re-enumerates exact
        // port before actual open. A matching name is not hardware identity.
        if self
            .session
            .admit_reviewed_serial(generation, review_id, viewport, &config, true)
        {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(w, cx);
            self.start_polling(w, cx);
        } else {
            self.notice = Some("串口模板审核未获准；未自动重试。");
        }
        cx.notify();
    }
    pub(super) fn reviewed_serial_review_panel(&self) -> Option<Div> {
        self.session.pending_reviewed_serial_review()?;
        let config = self.session.reviewed_serial_config()?;
        let link = self.reviewed_serial.as_ref()?;
        Some(div().flex().flex_col().gap_1().p_1().text_xs()
            .child(format!("模板：{} · {}",link.label,reviewed_serial_summary(config)))
            .child("请确认实际接入的设备；相同串口名不保证是同一硬件。打开可能使设备复位。点击确认前不会打开串口；模板变化需重新选择。"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::protocol_templates::{ProtocolInput, ProtocolStore};
    #[::core::prelude::v1::test]
    fn exact_serial_template_confirm_rejects_catalog_edit_and_wrong_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        let config = SerialConfig {
            port: if cfg!(windows) {
                "COM42"
            } else {
                "/dev/ttyNexaSynthetic42"
            }
            .into(),
            baud_rate: 115200,
            ..Default::default()
        };
        let row = store
            .create(ProtocolInput::serial("Synthetic", &config).unwrap())
            .unwrap();
        let mut wrong = config.clone();
        wrong.baud_rate = 9600;
        assert!(confirm_saved_serial(store.prepare(&row).unwrap(), &wrong).is_none());
        assert_eq!(
            confirm_saved_serial(store.prepare(&row).unwrap(), &config),
            Some(config.clone())
        );
        let stale = store.prepare(&row).unwrap();
        store
            .replace(&row, ProtocolInput::serial("Synthetic", &wrong).unwrap())
            .unwrap();
        assert!(confirm_saved_serial(stale, &config).is_none());
    }
}
