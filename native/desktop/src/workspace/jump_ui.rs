//! Ordinary single saved jump tab. Opening review is inert; launch happens
//! exclusively from a currently visible measured canvas and explicit review.
use super::{EPHEMERAL_PROXY_LAUNCH_PROVEN, RestoreScope, TerminalTab, Workspace};
use crate::ssh_view::SshView;
use gpui_kit::component::WindowExt;
use gpui_kit::*;
use session_core::profiles::{ProfileStore, ReviewedKeyJump, ReviewedSavedAdvanced};
use std::io;

impl Workspace {
    pub(crate) fn jump_scope(&self, owner: EntityId) -> Option<RestoreScope> {
        // No split, hidden/editor/file layout, or competing panel admission.
        let tab = self.active()?;
        if !self.profiles_visible()
            || tab.panes.len() != 1
            || !matches!(&tab.view, TerminalTab::One(pane) if pane.entity_id() == owner)
        {
            return None;
        }
        self.restored_scope(owner)
    }

    pub(crate) fn jump_store(&self, scope: RestoreScope) -> io::Result<&ProfileStore> {
        if self.jump_scope(scope.owner) != Some(scope) {
            return Err(io::Error::other("跳板窗格或布局已变化，请重新选择。"));
        }
        self.profiles.snapshot_profile_store()
    }

    pub(super) fn cancel_pending_jump_reviews(&self, cx: &mut Context<Self>) {
        for pane in self.panes() {
            pane.update(cx, |pane, cx| {
                pane.cancel_pending_jump(cx);
                pane.cancel_pending_advanced(cx);
                pane.cancel_pending_mixed_ui(cx);
                pane.cancel_pending_x11(cx);
            });
        }
    }

    pub(crate) fn open_saved_advanced_review(
        &mut self,
        review: ReviewedSavedAdvanced,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Never downgrade a runtime-only credential route to ordinary
        // saved selection.
        if review.is_ephemeral_proxy() {
            return;
        }
        self.install_advanced_review(review, window, cx);
    }

    /// Only the separate one-shot V6 draft can reach this entry.
    /// Installing the reviewed pane remains entirely inert.
    pub(crate) fn open_ephemeral_advanced_review(
        &mut self,
        review: ReviewedSavedAdvanced,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !EPHEMERAL_PROXY_LAUNCH_PROVEN
            || !review.is_ephemeral_proxy()
            || !window.is_window_active()
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || self
                .profiles
                .snapshot_profile_store()
                .and_then(|store| store.verify_ephemeral_advanced_proxy_review(&review))
                .is_err()
        {
            return false;
        }
        self.install_advanced_review(review, window, cx)
    }

    fn install_advanced_review(
        &mut self,
        review: ReviewedSavedAdvanced,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if (review.is_ephemeral_proxy() && !EPHEMERAL_PROXY_LAUNCH_PROVEN)
            || !window.is_window_active()
            || !self.profiles_visible()
            || !self.allows_open_connection()
            || !self.profiles.selection_idle()
        {
            return false;
        }
        self.cancel_pending_jump_reviews(cx);
        let target = review.target();
        let title = format!(
            "{} · SSH · {}",
            target.profile.label,
            review.options().encoding().label()
        );
        let initial = target.profile.initial_dir.clone();
        let workspace = cx.weak_entity();
        let pane = cx.new(|cx| SshView::new_parked_saved_advanced(review, workspace, window, cx));
        self.add(title, TerminalTab::One(pane.clone()), initial, window, cx);
        let scope = self.jump_scope(pane.entity_id());
        pane.update(cx, |pane, cx| pane.bind_advanced_scope(scope, cx));
        scope.is_some()
    }

    /// Clear the exact hidden or changed awaiting credential/connecting
    /// holder before rendering an alternate surface. No entity readback
    /// from inside the pane is required while Workspace is mutably held.
    pub(super) fn retire_hidden_ephemeral_proxy_attempts(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for pane in self.panes() {
            if !pane.read(cx).ephemeral_proxy_poll_needed() {
                continue;
            }
            let scope = self.jump_scope(pane.entity_id());
            pane.update(cx, |pane, cx| {
                pane.retire_ephemeral_proxy_if_scope_changed(scope, window, cx)
            });
        }
    }

    pub(crate) fn open_saved_jump_review(
        &mut self,
        review: ReviewedKeyJump,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !window.is_window_active()
            || !self.profiles_visible()
            || !self.allows_open_connection()
            || !self.profiles.selection_idle()
        {
            return;
        }
        self.cancel_pending_jump_reviews(cx);
        let target = review.target();
        let title = format!("{} · SSH 跳板", target.profile.label);
        let initial = target.profile.initial_dir.clone();
        let workspace = cx.weak_entity();
        let pane = cx.new(|cx| SshView::new_parked_saved_jump(review, workspace, window, cx));
        self.add(title, TerminalTab::One(pane.clone()), initial, window, cx);
        // Scope is captured after the ordinary tab has an actual stable ID
        // and owner. No background polling or fallback starts a worker.
        let scope = self.jump_scope(pane.entity_id());
        pane.update(cx, |pane, cx| pane.bind_jump_scope(scope, cx));
    }
}
