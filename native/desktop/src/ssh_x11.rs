//! One-shot X11 pane: exact currently visible layout, existing owner proof.
use super::*;
use ssh_restore::{LayoutStamp, RestoreProof};

#[cfg(target_os = "linux")]
use crate::workspace::{RestoreScope, Workspace};
#[cfg(target_os = "linux")]
use gpui_kit::component::WindowExt;
#[cfg(target_os = "linux")]
use session_core::profiles::{SavedProfile, x11_review::X11LocalMetadata};
#[cfg(target_os = "linux")]
use ssh_jump::JumpLayout;

#[cfg(target_os = "linux")]
pub(crate) const X11_TRUST_WARNING: &str = "仅信任此远端和本机 X server。X11 授权可能让远端应用读取其他窗口/截图、输入、剪贴板并操作本机桌面；这不是隔离沙箱。确认前不建立 SSH；失败不会自动回退。";

#[cfg(target_os = "linux")]
pub(crate) fn x11_metadata_view(m: &X11LocalMetadata) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().child(format!(
                "本机 hostname：{} · display {}",
                m.hostname
                    .iter()
                    .flat_map(|b| std::ascii::escape_default(*b))
                    .map(char::from)
                    .collect::<String>(),
                m.display.canonical()
            )))
        .child(div().text_xs().child(format!(
            "authority：{}",
            m.authority.to_string_lossy().escape_debug()
        )))
        .child(div().text_xs().child(format!(
            "Unix socket：{} · UID {}",
            m.socket.to_string_lossy().escape_debug(),
            m.socket_uid
        )))
}

#[cfg(target_os = "linux")]
pub(super) struct X11Link {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    metadata: Option<(SavedProfile, X11LocalMetadata)>,
    layout: JumpLayout,
}
#[cfg(target_os = "linux")]
impl X11Link {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        window: &Window,
        profile: SavedProfile,
        metadata: X11LocalMetadata,
    ) -> Self {
        Self {
            workspace,
            window: window.window_handle().window_id(),
            metadata: Some((profile, metadata)),
            layout: Default::default(),
        }
    }
}
#[cfg(target_os = "linux")]
impl SshView {
    pub(crate) fn bind_x11_scope(&mut self, scope: Option<RestoreScope>, cx: &mut Context<Self>) {
        if self.session.pending_saved_x11()
            && self.x11.as_mut().is_some_and(|x| x.layout.bind(scope))
        {
            cx.notify();
        } else {
            self.cancel_pending_x11(cx);
        }
    }
    pub(crate) fn cancel_pending_x11(&mut self, cx: &mut Context<Self>) {
        let removed = self.x11.as_mut().is_some_and(|x| {
            let removed = x.metadata.take().is_some();
            if removed {
                x.layout.retire();
            }
            removed
        });
        let cancelled = self.session.cancel_pending_saved_x11();
        if removed || cancelled {
            self.notice = Some("X11 审核已取消或布局失效；未连接。");
            cx.notify();
        }
    }
    fn current_x11_scope(&self, w: &mut Window, cx: &mut Context<Self>) -> Option<RestoreScope> {
        let x = self.x11.as_ref()?;
        if !w.is_window_active()
            || w.window_handle().window_id() != x.window
            || w.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.quick_search_allowed()
        {
            return None;
        }
        x.workspace.upgrade()?.read(cx).jump_scope(cx.entity_id())
    }
    pub(super) fn x11_render(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        if !self.session.pending_saved_x11() {
            return None;
        }
        let current = self.current_x11_scope(w, cx);
        let proof = self.x11.as_mut()?.layout.render(current);
        if proof.is_none() {
            self.cancel_pending_x11(cx);
        }
        proof
    }
    pub(super) fn x11_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.x11.as_ref()?.layout.stamp.clone(), proof?))
    }
    fn start_reviewed_x11(
        &mut self,
        generation: u64,
        proof: Option<RestoreProof>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation || !self.session.pending_saved_x11() {
            return;
        }
        let current = self.current_x11_scope(w, cx);
        let admission = (|| {
            let x = self.x11.as_ref()?;
            let scope = x.layout.scope?;
            let viewport = x.layout.viewport(current, proof?)?;
            Some((x.workspace.upgrade()?, scope, viewport))
        })();
        let Some((workspace, scope, viewport)) = admission else {
            self.cancel_pending_x11(cx);
            return;
        };
        let Some(_) = self.x11.as_mut().and_then(|x| {
            x.layout.retire();
            x.metadata.take()
        }) else {
            self.session.cancel_pending_saved_x11();
            return;
        };
        let admitted = match workspace.read(cx).jump_store(scope) {
            Ok(store) => self
                .session
                .admit_saved_x11(generation, store, Some(viewport)),
            Err(_) => {
                self.session.cancel_pending_saved_x11();
                false
            }
        };
        if admitted {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(w, cx);
            self.start_polling(w, cx);
        } else {
            self.notice = Some("X11 审核未通过；不会直连或自动重试。");
        }
        cx.notify();
    }
    pub(super) fn x11_connect_button(
        &self,
        proof: Option<RestoreProof>,
        cx: &Context<Self>,
    ) -> Option<Button> {
        if !self.session.pending_saved_x11() {
            return None;
        }
        let generation = self.session.generation();
        Some(
            Button::new("ssh-x11-connect")
                .label("确认连接（X11）")
                .disabled(proof.is_none())
                .on_click(cx.listener(move |pane, _, w, cx| {
                    pane.start_reviewed_x11(generation, proof, w, cx)
                })),
        )
    }
    pub(super) fn x11_cancel_button(&self, cx: &Context<Self>) -> Option<Button> {
        self.session.pending_saved_x11().then(|| {
            Button::new("ssh-x11-cancel")
                .label("取消审核")
                .xsmall()
                .compact()
                .flex_none()
                .on_click(cx.listener(|pane, _, _, cx| pane.cancel_pending_x11(cx)))
        })
    }
    pub(super) fn x11_review_panel(&self) -> Option<Div> {
        let (row, metadata) = self.x11.as_ref()?.metadata.as_ref()?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .child(div().text_xs().child(X11_TRUST_WARNING))
                .child(div().text_xs().child(format!(
                    "{} · {}@{} · ID {}",
                    row.profile.label.escape_debug(),
                    row.profile.user.escape_debug(),
                    row.profile.address.escape_debug(),
                    row.id.as_str()
                )))
                .child(div().text_xs().child(format!(
                    "可信 SSH 指纹：{} · 无口令私钥",
                    row.profile.host_key
                )))
                .child(x11_metadata_view(metadata)),
        )
    }
}
#[cfg(not(target_os = "linux"))]
impl SshView {
    pub(crate) fn cancel_pending_x11(&mut self, _cx: &mut Context<Self>) {}
    pub(super) fn x11_render(
        &mut self,
        _w: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        None
    }
    pub(super) fn x11_canvas(
        &self,
        _proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        None
    }
    pub(super) fn x11_connect_button(
        &self,
        _proof: Option<RestoreProof>,
        _cx: &Context<Self>,
    ) -> Option<Button> {
        None
    }
    pub(super) fn x11_cancel_button(&self, _cx: &Context<Self>) -> Option<Button> {
        None
    }
    pub(super) fn x11_review_panel(&self) -> Option<Div> {
        None
    }
}
