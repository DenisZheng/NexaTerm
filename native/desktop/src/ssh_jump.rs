//! One-shot pane-local route approval, bound to an exact workspace/tab/owner
//! and a render's actual measured grid. No copied or fabricated viewport.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::profiles::SavedProfile;
use ssh_restore::{LayoutStamp, RestoreProof};

#[derive(Default)]
pub(super) struct JumpLayout {
    pub(super) scope: Option<RestoreScope>,
    pub(super) stamp: Rc<LayoutStamp>,
    retired: bool,
}
impl JumpLayout {
    pub(super) fn bind(&mut self, scope: Option<RestoreScope>) -> bool {
        if self.retired || self.scope.is_some() || scope.is_none() {
            self.retire();
            return false;
        }
        self.scope = scope;
        true
    }
    pub(super) fn render(&mut self, current: Option<RestoreScope>) -> Option<RestoreProof> {
        if self.retired || self.scope.is_none() || self.scope != current {
            self.retire();
            return None;
        }
        self.stamp.next(current)
    }
    pub(super) fn viewport(
        &self,
        current: Option<RestoreScope>,
        proof: RestoreProof,
    ) -> Option<Viewport> {
        if self.retired || self.scope.is_none() || self.scope != current {
            return None;
        }
        self.stamp.viewport(proof)
    }
    pub(super) fn retire(&mut self) {
        self.retired = true;
        self.stamp.next(None);
    }
}

pub(super) struct JumpLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    metadata: Option<(SavedProfile, SavedProfile)>,
    layout: JumpLayout,
}

impl JumpLink {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        parent: SavedProfile,
        target: SavedProfile,
        window: &Window,
    ) -> Self {
        Self {
            workspace,
            window: window.window_handle().window_id(),
            metadata: Some((parent, target)),
            layout: JumpLayout::default(),
        }
    }
}

impl SshView {
    pub(crate) fn bind_jump_scope(&mut self, scope: Option<RestoreScope>, cx: &mut Context<Self>) {
        if let Some(link) = self.jump.as_mut() {
            if link.metadata.is_some() && link.layout.bind(scope) {
                cx.notify();
            } else {
                self.cancel_pending_jump(cx);
            }
        }
    }

    pub(crate) fn cancel_pending_jump(&mut self, cx: &mut Context<Self>) {
        let removed = self.jump.as_mut().is_some_and(|link| {
            let removed = link.metadata.take().is_some();
            if removed {
                link.layout.retire();
            }
            removed
        });
        let cancelled = self.session.cancel_pending_saved_jump();
        if removed || cancelled {
            self.notice = Some("审核已取消或布局变化，请重新选择保存连接。");
            cx.notify();
        }
    }

    pub(super) fn jump_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        let link = self.jump.as_ref()?;
        if link.metadata.is_none() || !self.session.pending_saved_jump() {
            return None;
        }
        let current = if window.is_window_active()
            && window.window_handle().window_id() == link.window
            && !window.has_active_dialog(cx)
            && !cx.has_active_drag()
        {
            link.workspace
                .upgrade()
                .and_then(|w| w.read(cx).jump_scope(cx.entity_id()))
        } else {
            None
        };
        let proof = self.jump.as_mut()?.layout.render(current);
        if proof.is_none() {
            self.cancel_pending_jump(cx);
        }
        proof
    }

    pub(super) fn jump_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.jump.as_ref()?.layout.stamp.clone(), proof?))
    }

    pub(super) fn start_reviewed_jump(
        &mut self,
        generation: u64,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.session.pending_saved_jump() {
            return;
        }
        let admission = (|| {
            let link = self.jump.as_ref()?;
            if self.session.generation() != generation
                || !window.is_window_active()
                || window.window_handle().window_id() != link.window
                || window.has_active_dialog(cx)
                || cx.has_active_drag()
            {
                return None;
            }
            let scope = link.layout.scope?;
            let workspace = link.workspace.upgrade()?;
            let current = workspace.read(cx).jump_scope(cx.entity_id());
            let size = link.layout.viewport(current, proof?)?;
            Some((workspace, scope, size))
        })();
        let Some((workspace, scope, size)) = admission else {
            self.cancel_pending_jump(cx);
            return;
        };
        // PaneSession owns the original opaque review; the view retains
        // only display metadata and cannot substitute even a fresh ticket.
        let Some(_) = self.jump.as_mut().and_then(|link| {
            link.layout.retire();
            link.metadata.take()
        }) else {
            self.session.cancel_pending_saved_jump();
            return;
        };
        let admitted = match workspace.read(cx).jump_store(scope) {
            Ok(store) => self
                .session
                .admit_saved_key_jump(generation, store, Some(size)),
            Err(_) => {
                self.session.cancel_pending_saved_jump();
                false
            }
        };
        if admitted {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            self.notice = Some("跳板审核未通过，不会直连或重试；请重新选择。");
        }
        cx.notify();
    }

    pub(super) fn jump_review_panel(&self) -> Option<Div> {
        let (p, t) = self.jump.as_ref()?.metadata.as_ref()?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .child(div().text_xs().child(
                    "单跳审核：仅无口令私钥；每节点先核验可信指纹。确认前无网络请求；失败不直连。",
                ))
                .child(div().text_xs().child(format!(
                    "跳板 {} · {}@{}",
                    p.profile.label.escape_debug(),
                    p.profile.user.escape_debug(),
                    p.profile.address.escape_debug()
                )))
                .child(
                    div()
                        .text_xs()
                        .child(format!("跳板指纹：{}", p.profile.host_key)),
                )
                .child(div().text_xs().child(format!(
                    "目标 {} · {}@{}",
                    t.profile.label.escape_debug(),
                    t.profile.user.escape_debug(),
                    t.profile.address.escape_debug()
                )))
                .child(
                    div()
                        .text_xs()
                        .child(format!("目标指纹：{}", t.profile.host_key)),
                )
                .child(
                    div()
                        .text_xs()
                        .child(format!("目标关联：保存跳板 ID {}", p.id.as_str())),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn jump_layout_requires_exact_scope_latest_measurement_and_never_rebinds_after_retire() {
        let a = RestoreScope::fixture(7, 11, 1);
        let switched = RestoreScope::fixture(7, 11, 2);
        let actual = Size::new(px(777.), px(333.));
        let mut layout = JumpLayout::default();
        assert!(layout.bind(Some(a)));
        let first = layout.render(Some(a)).unwrap();
        assert!(layout.viewport(Some(a), first).is_none());
        layout.stamp.measure(
            first,
            Size::new(px(0.), px(0.)),
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(layout.viewport(Some(a), first).is_none());
        layout.stamp.measure(
            first,
            actual,
            terminal_runtime::display::process_display().geometry(),
        );
        assert_eq!(layout.viewport(Some(a), first), grid_size(actual));
        let second = layout.render(Some(a)).unwrap();
        assert!(layout.viewport(Some(a), first).is_none());
        layout.stamp.measure(
            first,
            actual,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(layout.viewport(Some(a), second).is_none());
        layout.stamp.measure(
            second,
            actual,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(layout.viewport(Some(a), second).is_some());
        assert!(layout.viewport(Some(switched), second).is_none());
        assert!(layout.render(Some(switched)).is_none());
        layout.stamp.measure(
            second,
            actual,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(layout.viewport(Some(a), second).is_none());
        assert!(!layout.bind(Some(a)));
        assert!(layout.render(Some(a)).is_none());
    }

    #[::core::prelude::v1::test]
    fn jump_layout_cancel_or_missing_scope_never_admits_old_proof() {
        let a = RestoreScope::fixture(1, 2, 3);
        let mut absent = JumpLayout::default();
        assert!(!absent.bind(None));
        assert!(!absent.bind(Some(a)));
        let mut layout = JumpLayout::default();
        assert!(layout.bind(Some(a)));
        let proof = layout.render(Some(a)).unwrap();
        layout.stamp.measure(
            proof,
            Size::new(px(800.), px(400.)),
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(layout.viewport(Some(a), proof).is_some());
        layout.retire();
        assert!(layout.viewport(Some(a), proof).is_none());
        assert!(layout.render(Some(a)).is_none());
    }
}
