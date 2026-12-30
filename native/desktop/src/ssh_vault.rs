//! Inert, one-shot vault-reviewed terminal, scoped to the measured pane.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::{profiles::SavedProfile, vault::SecretMetadata};
use ssh_jump::JumpLayout;
use ssh_restore::{LayoutStamp, RestoreProof};

pub(super) struct VaultLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    panel: Rc<()>,
    epoch: u64,
    started: Rc<Cell<bool>>,
    metadata: Option<(SavedProfile, SecretMetadata)>,
    layout: JumpLayout,
}
impl VaultLink {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        context: (Rc<()>, u64, Rc<Cell<bool>>),
        saved: SavedProfile,
        metadata: SecretMetadata,
        window: &Window,
    ) -> Self {
        let (panel, epoch, started) = context;
        Self {
            workspace,
            window: window.window_handle().window_id(),
            panel,
            epoch,
            started,
            metadata: Some((saved, metadata)),
            layout: Default::default(),
        }
    }
}
impl SshView {
    pub(crate) fn bind_vault_scope(&mut self, scope: Option<RestoreScope>, cx: &mut Context<Self>) {
        if self
            .vault
            .as_mut()
            .is_some_and(|link| link.layout.bind(scope))
        {
            cx.notify();
        } else {
            self.retire_vault_launch(cx);
        }
    }
    pub(crate) fn vault_launch_pending(&self) -> bool {
        self.session.vault_launch_pending()
    }
    pub(crate) fn vault_shell_admitted(&self) -> bool {
        self.session.vault_shell_admitted()
    }
    pub(crate) fn is_saved_vault(&self) -> bool {
        self.session.is_saved_vault()
    }
    pub(crate) fn retire_vault_launch(&mut self, cx: &mut Context<Self>) {
        if let Some(link) = self.vault.as_mut() {
            link.metadata = None;
            link.layout.retire();
        }
        if self.session.retire_vault_launch() {
            cx.notify();
        }
    }
    fn current_vault_scope(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreScope> {
        let link = self.vault.as_ref()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            return None;
        }
        link.workspace
            .upgrade()?
            .read(cx)
            .vault_scope(cx.entity_id(), &link.panel, link.epoch)
    }
    pub(super) fn vault_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        if !self.session.pending_saved_vault() {
            return None;
        }
        let current = self.current_vault_scope(window, cx);
        let proof = self.vault.as_mut()?.layout.render(current);
        if proof.is_none() {
            self.retire_vault_launch(cx);
        }
        proof
    }
    pub(super) fn vault_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.vault.as_ref()?.layout.stamp.clone(), proof?))
    }
    pub(super) fn start_reviewed_vault(
        &mut self,
        generation: u64,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.session.pending_saved_vault() {
            return;
        }
        let current = self.current_vault_scope(window, cx);
        let viewport = self
            .vault
            .as_ref()
            .and_then(|link| link.layout.viewport(current, proof?));
        if self.session.generation() != generation || viewport.is_none() {
            self.retire_vault_launch(cx);
            return;
        }
        let Some(link) = self.vault.as_mut() else {
            return;
        };
        if link.metadata.take().is_none() {
            self.retire_vault_launch(cx);
            return;
        }
        link.layout.retire();
        if link.started.replace(true) {
            self.retire_vault_launch(cx);
            return;
        }
        if self.session.admit_saved_vault(generation, viewport) {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            self.notice = Some("本次凭据审核未获准；不会改用普通密码或重试。");
        }
        cx.notify();
    }
    pub(super) fn vault_review_panel(&self) -> Option<Div> {
        let (profile, metadata) = self.vault.as_ref()?.metadata.as_ref()?;
        Some(div().flex().flex_col().gap_1().p_1()
            .child(div().text_xs().child("单次原生凭据库密码登录；可信主机指纹先于凭据取用。确认前不连接，不保存绑定或自动重试。"))
            .child(div().text_xs().child(format!("{} · {}@{}",profile.profile.label.escape_debug(),profile.profile.user.escape_debug(),profile.profile.address.escape_debug())))
            .child(div().text_xs().child(format!("可信指纹：{}",profile.profile.host_key)))
            .child(div().text_xs().child(format!("凭据：{} · ID {} · 修订 {}",metadata.label.escape_debug(),metadata.reference.id_hex(),metadata.reference.revision()))))
    }
}
