//! Selected local Shell starts only from its own fresh measured parked pane.
//! No default fallback, saved SSH origin, or background paint-triggered launch.
use super::*;
use crate::localization::{ShellPaneText, UiMessage, active};
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    local_profiles::{EnvironmentOverrides, ReviewedShell, ShellReview},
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

    pub(crate) fn with_environment(self, environment: EnvironmentOverrides) -> Self {
        match self {
            Self::Selected(review) => Self::Selected(review.with_environment(environment)),
            Self::Saved(review) => Self::Saved(review.with_environment(environment)),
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
pub(crate) fn local_review_preview(
    plan: &LocalReviewPlan,
    environment_visible: bool,
    locale: Locale,
) -> Div {
    let review = plan.review();
    div()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .child(ShellPaneText::Kind([review.kind().label().to_string()]).text(locale))
        .child(ShellPaneText::Source([review.source().display().to_string()]).text(locale))
        .child(ShellPaneText::Executable([review.executable().display().to_string()]).text(locale))
        .child(ShellPaneText::Cwd([review.cwd().display().to_string()]).text(locale))
        .child(ShellPaneText::ArgCount([review.args().len().to_string()]).text(locale))
        .children(
            review
                .args()
                .iter()
                .enumerate()
                .map(|(i, arg)| div().child(format!("[{}] {:?}", i + 1, arg))),
        )
        .child(ShellPaneText::EnvCount([review.environment().len().to_string()]).text(locale))
        .children(review.environment().entries().map(|(key, value)| {
            // Only a focused, explicitly revealed exact review passes true.
            // Never expose these values in a list, status, log or receipt.
            if environment_visible {
                div().child(format!("{key} = {value:?}"))
            } else {
                div().child(ShellPaneText::HiddenEnv([key.to_string()]).text(locale))
            }
        }))
        .child(UiMessage::ShellPaneWarning.text(locale))
}

pub(super) struct LocalReviewLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    layout: JumpLayout,
    plan: Option<LocalReviewPlan>,
    env_scope: Option<FocusHandle>,
    env_revealed: bool,
    _env_leave: Option<Subscription>,
}

impl SshView {
    pub(crate) fn new_parked_reviewed_local(
        plan: LocalReviewPlan,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let has_environment = !plan.review().environment().is_empty();
        let mut view = Self::build(
            PaneSession::new_parked_reviewed_local(),
            "",
            true,
            Default::default(),
            window,
            cx,
        );
        // Only this pending selected environment review owns the outer
        // focus scope. Ordinary Shell/grid and other pane routes are unchanged.
        let env_scope = has_environment.then(|| cx.focus_handle());
        let env_leave = env_scope.as_ref().map(|scope| {
            cx.on_focus_out(scope, window, |pane: &mut SshView, _, _, cx| {
                pane.cancel_pending_reviewed_local(cx);
            })
        });
        if let Some(scope) = &env_scope {
            scope.focus(window, cx);
        }
        view.reviewed_local = Some(Box::new(LocalReviewLink {
            workspace,
            window: window.window_handle().window_id(),
            layout: Default::default(),
            plan: Some(plan),
            env_scope,
            env_revealed: false,
            _env_leave: env_leave,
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
        let locale = active(cx).effective;
        let removed = self.reviewed_local.as_mut().is_some_and(|link| {
            let removed = link.plan.take().is_some();
            if removed {
                link.layout.retire();
                link.env_revealed = false;
            }
            removed
        });
        let cancelled = self.session.cancel_pending_reviewed_local();
        if removed || cancelled {
            self.notice = Some(UiMessage::ShellPaneReviewCancelled.text(locale));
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

    pub(super) fn reviewed_local_focus_scope(&self) -> Option<FocusHandle> {
        self.session.pending_reviewed_local_review()?;
        self.reviewed_local.as_ref()?.env_scope.clone()
    }

    fn env_review_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        window.is_window_active()
            && self
                .reviewed_local
                .as_ref()
                .and_then(|link| link.env_scope.as_ref())
                .is_some_and(|scope| scope.contains_focused(window, cx))
    }

    pub(super) fn reviewed_local_environment_ready(
        &self,
        window: &Window,
        cx: &Context<Self>,
        proof: Option<RestoreProof>,
    ) -> bool {
        let Some(link) = self.reviewed_local.as_ref() else {
            return false;
        };
        let Some(plan) = link.plan.as_ref() else {
            return false;
        };
        let empty = plan.review().environment().is_empty();
        final_env_review_ready(
            empty,
            link.env_revealed,
            self.env_review_focused(window, cx),
            proof.is_some(),
        )
    }

    fn reveal_reviewed_local_environment(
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
        if viewport.is_none()
            || !self.focus.is_rendered(window)
            || !self.env_review_focused(window, cx)
        {
            self.cancel_pending_reviewed_local(cx);
            return;
        }
        if let Some(link) = self.reviewed_local.as_mut().filter(|link| {
            link.plan
                .as_ref()
                .is_some_and(|plan| !plan.review().environment().is_empty())
        }) {
            link.env_revealed = true;
            cx.notify();
        }
    }

    pub(super) fn start_reviewed_local(
        &mut self,
        generation: u64,
        review_id: u128,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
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
        if !self.reviewed_local_environment_ready(window, cx, proof) {
            self.notice = Some(UiMessage::ShellPaneEnvReviewRequired.text(locale));
            cx.notify();
            return;
        }
        let Some(link) = self.reviewed_local.as_mut() else {
            self.cancel_pending_reviewed_local(cx);
            return;
        };
        let has_environment = link
            .plan
            .as_ref()
            .is_some_and(|plan| !plan.review().environment().is_empty());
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
                self.notice = Some(UiMessage::ShellPaneTemplateChanged.text(locale));
                cx.notify();
                return;
            }
        };
        if current.is_none()
            || current != self.current_reviewed_local_scope(window, cx)
            || (has_environment && !self.env_review_focused(window, cx))
        {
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
            self.notice = Some(UiMessage::ShellPaneReviewRejected.text(locale));
        }
        cx.notify();
    }

    pub(super) fn reviewed_local_review_panel(
        &self,
        window: &Window,
        cx: &Context<Self>,
        proof: Option<RestoreProof>,
    ) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let review_id = self.session.pending_reviewed_local_review()?;
        let link = self.reviewed_local.as_ref()?;
        let plan = link.plan.as_ref()?;
        let has_environment = !plan.review().environment().is_empty();
        let focused = has_environment && proof.is_some() && self.env_review_focused(window, cx);
        let visible = focused && link.env_revealed;
        let generation = self.session.generation();
        Some(
            div()
                .id("reviewed-local-pane-preview")
                .max_h(px(150.))
                .overflow_y_scroll()
                .p_1()
                .child(UiMessage::ShellPaneReviewPrompt.text(locale))
                .children((has_environment && !link.env_revealed).then(|| {
                    Button::new("local-env-final-reveal")
                        .xsmall()
                        .label(UiMessage::ShellPaneRevealEnvironment.text(locale))
                        .disabled(!focused)
                        .on_click(cx.listener(move |pane, _, window, cx| {
                            pane.reveal_reviewed_local_environment(
                                generation, review_id, proof, window, cx,
                            )
                        }))
                }))
                .child(local_review_preview(plan, visible, locale))
                .into_any_element(),
        )
    }
}

fn final_env_review_ready(empty: bool, revealed: bool, focused: bool, measured: bool) -> bool {
    measured && (empty || (revealed && focused))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn localized_review_shows_raw_path_and_hides_environment_values() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let path = "/fixture/程序 with spaces";
            let key = "TEST_KEY";
            let actual = ShellPaneText::Executable([path.into()]).text(locale);
            let hidden = ShellPaneText::HiddenEnv([key.into()]).text(locale);
            assert!(actual.contains(path));
            assert!(hidden.contains(key));
            assert!(!hidden.contains("fixture-environment-value"));
            assert_ne!(
                UiMessage::ShellPaneReviewRejected.text(locale),
                UiMessage::ShellPaneTemplateChanged.text(locale)
            );
        }
        assert!(
            ShellPaneText::HiddenEnv(["KEY".into()])
                .text(Locale::English)
                .contains("value hidden")
        );
        assert!(
            UiMessage::ShellPaneWarning
                .text(Locale::English)
                .contains("Do not enter passwords")
        );
    }
    #[::core::prelude::v1::test]
    fn final_environment_launch_requires_its_own_reveal_focus_and_measured_proof() {
        assert!(final_env_review_ready(true, false, false, true));
        assert!(!final_env_review_ready(true, false, false, false));
        assert!(final_env_review_ready(false, true, true, true));
        assert!(!final_env_review_ready(false, false, true, true));
        assert!(!final_env_review_ready(false, true, false, true));
        assert!(!final_env_review_ready(false, true, true, false));
    }
}
