//! Selected local Shell starts only from its own fresh measured parked pane.
//! No default fallback, saved SSH origin, or background paint-triggered launch.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::{
    local_profiles::{ReviewedShell, ShellReview},
    profiles::local_shell_templates::TemplateReview,
};
use ssh_jump::JumpLayout;
use ssh_restore::{LayoutStamp, RestoreProof};

/// Move-only setup review; saved templates additionally recheck their device
/// catalog at explicit pane confirmation. Neither variant starts a process.
pub(crate) enum LocalReviewPlan {
    Selected(ShellReview),
    Saved(TemplateReview),
}
impl LocalReviewPlan {
    pub(crate) fn review(&self) -> &ShellReview {
        match self {
            Self::Selected(review) => review,
            Self::Saved(review) => review.review(),
        }
    }

    fn confirm(self) -> Result<ReviewedShell, String> {
        match self {
            Self::Selected(review) => Ok(review.confirm()),
            Self::Saved(review) => review.confirm().map_err(|error| error.to_string()),
        }
    }
}

/// Every argv item is shown independently, preserving empty values, spaces
/// and punctuation. This is a display only, not a reconstructed command line.
pub(crate) fn local_review_preview(plan: &LocalReviewPlan) -> Div {
    let review = plan.review();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .child(format!("类型：{}", review.kind().label()))
        .child(format!("来源：{}", review.source().display()))
        .child(format!("实际程序：{}", review.executable().display()))
        .child(format!("工作目录：{}", review.cwd().display()))
        .child(format!("独立参数（{} 项）", review.args().len()))
        .children(
            review
                .args()
                .iter()
                .enumerate()
                .map(|(i, arg)| div().child(format!("[{}] {:?}", i + 1, arg))),
        )
        .child("程序可能执行参数中的指令、启动脚本或继承本机环境；不要在参数中填写密码或令牌。未校验程序签名。")
}

pub(super) struct LocalReviewLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    layout: JumpLayout,
    plan: Option<LocalReviewPlan>,
}

impl SshView {
    pub(crate) fn new_parked_reviewed_local(
        plan: LocalReviewPlan,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::build(
            PaneSession::new_parked_reviewed_local(),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        view.reviewed_local = Some(Box::new(LocalReviewLink {
            workspace,
            window: window.window_handle().window_id(),
            layout: Default::default(),
            plan: Some(plan),
        }));
        view
    }

    pub(crate) fn local_profile_launch_clear(&self) -> bool {
        self.quick_search_allowed() && self.live_search.is_none()
    }

    pub(crate) fn bind_reviewed_local_scope(
        &mut self,
        scope: Option<RestoreScope>,
        cx: &mut Context<Self>,
    ) {
        if self.session.pending_reviewed_local_review().is_some()
            && self
                .reviewed_local
                .as_mut()
                .is_some_and(|link| link.layout.bind(scope))
        {
            cx.notify();
        } else {
            self.cancel_pending_reviewed_local(cx);
        }
    }

    pub(crate) fn cancel_pending_reviewed_local(&mut self, cx: &mut Context<Self>) {
        let removed = self.reviewed_local.as_mut().is_some_and(|link| {
            let removed = link.plan.take().is_some();
            if removed {
                link.layout.retire();
            }
            removed
        });
        let cancelled = self.session.cancel_pending_reviewed_local();
        if removed || cancelled {
            self.notice = Some("本地 Shell 审核已取消或布局失效；未启动，请重新选择。");
            cx.notify();
        }
    }

    fn current_reviewed_local_scope(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreScope> {
        let link = self.reviewed_local.as_ref()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !self.local_profile_launch_clear()
        {
            return None;
        }
        link.workspace
            .upgrade()?
            .read(cx)
            .jump_scope(cx.entity_id())
    }

    pub(super) fn reviewed_local_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        self.session.pending_reviewed_local_review()?;
        let current = self.current_reviewed_local_scope(window, cx);
        let link = self.reviewed_local.as_mut()?;
        let proof = link.plan.as_ref().and_then(|_| link.layout.render(current));
        if proof.is_none() {
            self.cancel_pending_reviewed_local(cx);
        }
        proof
    }

    pub(super) fn reviewed_local_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.reviewed_local.as_ref()?.layout.stamp.clone(), proof?))
    }

    pub(super) fn start_reviewed_local(
        &mut self,
        generation: u64,
        review_id: u128,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation
            || self.session.pending_reviewed_local_review() != Some(review_id)
        {
            return;
        }
        let current = self.current_reviewed_local_scope(window, cx);
        let viewport = self
            .reviewed_local
            .as_ref()
            .and_then(|link| link.layout.viewport(current, proof?));
        if viewport.is_none() || !self.focus.is_rendered(window) {
            self.cancel_pending_reviewed_local(cx);
            return;
        }
        let Some(link) = self.reviewed_local.as_mut() else {
            self.cancel_pending_reviewed_local(cx);
            return;
        };
        link.layout.retire();
        let Some(plan) = link.plan.take() else {
            self.cancel_pending_reviewed_local(cx);
            return;
        };
        // Consumes both setup review and saved catalog guard. No program or
        // executable metadata has been launched; worker does the final check.
        let launch = match plan.confirm() {
            Ok(launch) => launch,
            Err(_) => {
                self.cancel_pending_reviewed_local(cx);
                self.notice = Some("保存模板已变化或无法核对；未启动，请重新选择。");
                cx.notify();
                return;
            }
        };
        if current.is_none() || current != self.current_reviewed_local_scope(window, cx) {
            self.cancel_pending_reviewed_local(cx);
            return;
        }
        if self
            .session
            .admit_reviewed_local(generation, review_id, viewport, launch)
        {
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            self.notice = Some("本地 Shell 审核未获准；未自动重试。");
        }
        cx.notify();
    }

    pub(super) fn reviewed_local_review_panel(&self) -> Option<AnyElement> {
        self.session.pending_reviewed_local_review()?;
        let plan = self.reviewed_local.as_ref()?.plan.as_ref()?;
        Some(
            div()
                .id("reviewed-local-pane-preview")
                .max_h(px(150.))
                .overflow_y_scroll()
                .p_1()
                .child("核对完整程序、目录与各参数后再明确启动当前窗格。")
                .child(local_review_preview(plan))
                .into_any_element(),
        )
    }
}
