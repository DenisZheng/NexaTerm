//! Optional one-launch environment fields. Values stay masked in the draft,
//! are moved into the typed plan only after exact path/owner review, and are
//! never persisted, populated from ambient values or shown in template lists.
use super::*;
use crate::localization::{UiMessage, active};
use session_core::local_profiles::{EnvironmentOverrides, ProfileError};

const MAX_ROWS: usize = 32;
struct Row {
    id: u64,
    key: Entity<InputState>,
    value: Entity<InputState>,
    subscriptions: Vec<Subscription>,
}
impl Row {
    fn clear(self, window: &mut Window, cx: &mut Context<Workspace>) {
        // Unsubscribe first; a blank operation must not invalidate a fresh
        // review or act as a stale field callback.
        drop(self.subscriptions);
        self.key
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.value
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}
pub(super) struct EnvironmentDraft {
    rows: Vec<Row>,
    next: u64,
    revision: Rc<()>,
}
impl Default for EnvironmentDraft {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            next: 0,
            revision: Rc::new(()),
        }
    }
}
impl EnvironmentDraft {
    pub(super) fn revision(&self) -> Rc<()> {
        self.revision.clone()
    }
    pub(super) fn matches(&self, revision: &Rc<()>) -> bool {
        Rc::ptr_eq(&self.revision, revision)
    }
    fn changed(&mut self) {
        self.revision = Rc::new(());
    }
    pub(super) fn composing(&self, cx: &App) -> bool {
        self.rows
            .iter()
            .any(|row| row.key.read(cx).is_composing() || row.value.read(cx).is_composing())
    }
    pub(super) fn review(&self, cx: &App) -> Result<EnvironmentOverrides, ProfileError> {
        // Only explicitly entered fields. The core validates and zeroizes
        // owned values; input widget and child/OS copies cannot promise wipe.
        EnvironmentOverrides::new(
            self.rows
                .iter()
                .map(|row| {
                    (
                        row.key.read(cx).value().to_string(),
                        row.value.read(cx).value().to_string(),
                    )
                })
                .collect(),
        )
    }
    pub(super) fn clear(&mut self, w: &mut Window, cx: &mut Context<Workspace>) {
        self.changed();
        for row in std::mem::take(&mut self.rows) {
            row.clear(w, cx);
        }
    }
}

impl Workspace {
    pub(in crate::workspace) fn retire_local_profiles_setup(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.local_profiles_setup.is_some() {
            self.invalidate_owner_transition(w);
        }
        if let Some(mut panel) = self.local_profiles_setup.take() {
            panel.environment.clear(w, cx);
            cx.notify();
        }
    }
    pub(super) fn clear_local_environment_draft(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = self.local_profiles_setup.as_mut() {
            panel.environment.clear(w, cx);
        }
    }

    fn add_environment_row(&mut self, panel: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        if p.editor.is_some()
            || p.review.is_some()
            || p.selected.is_none()
            || p.environment.rows.len() >= MAX_ROWS
        {
            return;
        }
        let id = p.environment.next;
        let Some(next) = id.checked_add(1) else {
            return;
        };
        let key = cx.new(|cx| {
            InputState::new(w, cx).placeholder(UiMessage::ShellEnvKeyPlaceholder.text(locale))
        });
        let value = cx.new(|cx| {
            InputState::new(w, cx)
                .masked(true)
                .context_menu(false)
                .placeholder(UiMessage::ShellEnvValuePlaceholder.text(locale))
        });
        let mut subscriptions = Vec::new();
        for field in [&key, &value] {
            let token = panel.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && let Some(p) = this.local_profiles_setup.as_mut().filter(|p| {
                        Rc::ptr_eq(&p.ticket, &token)
                            && p.environment.rows.iter().any(|row| row.id == id)
                    })
                {
                    p.environment.changed();
                    this.invalidate_local_profiles_review(cx);
                    cx.notify();
                }
            }));
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        p.environment.next = next;
        p.environment.rows.push(Row {
            id,
            key,
            value,
            subscriptions,
        });
        p.environment.changed();
        self.invalidate_local_profiles_review(cx);
        cx.notify();
    }

    fn remove_environment_row(
        &mut self,
        panel: &Rc<()>,
        id: u64,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        if p.editor.is_some() || p.review.is_some() {
            return;
        }
        let Some(index) = p.environment.rows.iter().position(|row| row.id == id) else {
            return;
        };
        let row = p.environment.rows.remove(index);
        p.environment.changed();
        p.scope.focus(w, cx);
        row.clear(w, cx);
        self.invalidate_local_profiles_review(cx);
        cx.notify();
    }

    pub(super) fn reveal_setup_environment(
        &mut self,
        panel: &Rc<()>,
        review: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_ref() else {
            return;
        };
        let Some(plan) = p.review.as_ref() else {
            return;
        };
        if !review_matches(review, &plan.ticket, &plan.raw, &p.raw(cx), p.composing(cx))
            || !p.environment.matches(&plan.environment_revision)
            || plan.plan.review().environment().is_empty()
        {
            return;
        }
        if let Some(plan) = self
            .local_profiles_setup
            .as_mut()
            .and_then(|p| p.review.as_mut())
        {
            plan.environment_revealed = true;
            cx.notify();
        }
    }

    pub(super) fn render_environment_draft(
        &self,
        p: &LocalProfilesSetup,
        cx: &Context<Self>,
    ) -> Div {
        let locale = active(cx).effective;
        let panel = p.ticket.clone();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().child(UiMessage::ShellEnvIntro.text(locale)))
            .child(
                div()
                    .text_xs()
                    .child(UiMessage::ShellEnvWarning.text(locale)),
            )
            .children(p.environment.rows.iter().map(|row| {
                let panel = panel.clone();
                let id = row.id;
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(Input::new(&row.key))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().min_w(px(0.)).flex_1().child(Input::new(&row.value)))
                            .child(
                                Button::new(("local-env-remove", id))
                                    .small()
                                    .label(UiMessage::ShellEnvRemove.text(locale))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.remove_environment_row(&panel, id, w, cx)
                                    })),
                            ),
                    )
            }))
            .child(
                Button::new("local-env-add")
                    .small()
                    .label(UiMessage::ShellEnvAdd.text(locale))
                    .disabled(p.environment.rows.len() >= MAX_ROWS)
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.add_environment_row(&panel, w, cx)),
                    ),
            )
    }
}

/// Nonempty overrides must be explicitly revealed under the exact available
/// review; an old reveal boolean or changed revision cannot approve a launch.
pub(super) fn environment_review_ready(empty: bool, revealed: bool, current: bool) -> bool {
    current && (empty || revealed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn environment_revision_invalidates_old_review_even_without_rows() {
        let mut draft = EnvironmentDraft::default();
        let first = draft.revision();
        assert!(draft.matches(&first));
        draft.changed();
        assert!(!draft.matches(&first));
        let second = draft.revision();
        assert!(draft.matches(&second));
        assert!(!draft.matches(&first));
    }
    #[::core::prelude::v1::test]
    fn nonempty_requires_explicit_current_reveal_and_stale_never_authorizes() {
        assert!(!environment_review_ready(false, false, true));
        assert!(environment_review_ready(false, true, true));
        assert!(environment_review_ready(true, false, true));
        assert!(!environment_review_ready(false, true, false));
        assert!(!environment_review_ready(true, true, false));
    }
}
