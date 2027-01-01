//! Explicit, typed advanced SSH profile edit. Draft strings are not
//! a Profile and cannot launch a worker; only a validated Apply changes it.
use super::*;
use crate::workspace::ProfileTestContext;
use gpui_kit::component::WindowExt;
use session_core::{
    ssh_advanced::{AdvancedOptions, Error as AdvancedError},
    terminal_encoding::TerminalEncoding,
};

use super::advanced_policy::{DraftIdentity, EDIT_ENCODINGS, edit_seed, parse_draft};

fn error_message(error: AdvancedError) -> M {
    match error {
        AdvancedError::ConnectTimeout => M::AdvancedSshConnectRange,
        AdvancedError::AuthTimeout => M::AdvancedSshAuthRange,
        AdvancedError::KeepaliveInterval => M::AdvancedSshKeepaliveRange,
        AdvancedError::UnsupportedEncoding => M::AdvancedSshEncodingUnsupported,
    }
}

/// Separate identity for each open subdraft. A stale click cannot apply
/// edited values to a replacement draft or a different parent profile form.
pub(super) struct AdvancedDraft {
    identity: DraftIdentity,
    context: ProfileTestContext,
    fields: [Entity<InputState>; 3],
    encoding: TerminalEncoding,
    _edits: Vec<Subscription>,
}

impl AdvancedDraft {
    fn new(
        old: Option<AdvancedOptions>,
        form_ticket: Rc<()>,
        context: ProfileTestContext,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Self {
        let values = edit_seed(old);
        let fields = [
            values.connect_timeout().as_millis().to_string(),
            values.auth_timeout().as_millis().to_string(),
            values.keepalive_interval().as_millis().to_string(),
        ]
        .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)));
        let identity = DraftIdentity::new(form_ticket.clone(), old);
        let edits = fields
            .iter()
            .map(|field| {
                let form = form_ticket.clone();
                let draft = identity.ticket().clone();
                cx.subscribe_in(field, window, move |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change)
                        && this
                            .profiles
                            .form
                            .as_ref()
                            .is_some_and(|f| f.advanced_matches(&form, &draft))
                    {
                        cx.notify();
                    }
                })
            })
            .collect();
        Self {
            identity,
            context,
            fields,
            encoding: values.encoding(),
            _edits: edits,
        }
    }

    fn values(&self, cx: &App) -> Result<AdvancedOptions, AdvancedError> {
        let values = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().to_string());
        parse_draft(values.each_ref().map(String::as_str), self.encoding)
    }

    fn composing(&self, cx: &App) -> bool {
        self.fields
            .iter()
            .any(|field| field.read(cx).is_composing())
    }
}

impl Form {
    pub(super) fn can_edit_advanced(&self) -> bool {
        !self.temporary
            && self.mobaxterm.is_none()
            && self.duplicate.is_none()
            && !self.vault_bound()
            && (self.proxy_kind.is_none() || self.proxy_auth_mode == ProxyAuthMode::NoAuth)
            && self.jump.is_none()
    }

    fn advanced_matches(&self, form: &Rc<()>, draft: &Rc<()>) -> bool {
        Rc::ptr_eq(&self.ticket, form)
            && self.can_edit_advanced()
            && self
                .advanced_edit
                .as_ref()
                .is_some_and(|current| current.identity.matches(form, draft, self.advanced))
    }
}

impl Workspace {
    fn advanced_editor_context(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<ProfileTestContext> {
        if window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        self.profile_test_context(window)
    }

    fn advanced_scope_matches(
        &self,
        form: &Rc<()>,
        draft: &Rc<()>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.profiles
            .form
            .as_ref()
            .filter(|f| f.advanced_matches(form, draft))
            .and_then(|f| f.advanced_edit.as_ref())
            .is_some_and(|edit| self.advanced_editor_context(window, cx) == Some(edit.context))
    }

    fn begin_advanced_edit(&mut self, form: &Rc<()>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(context) = self.advanced_editor_context(window, cx) else {
            return;
        };
        let Some(current) = self.profiles.form.as_ref().filter(|f| {
            Rc::ptr_eq(&f.ticket, form) && f.can_edit_advanced() && f.advanced_edit.is_none()
        }) else {
            return;
        };
        let old = current.advanced;
        self.invalidate_profile_test(window, cx);
        let draft = AdvancedDraft::new(old, form.clone(), context, window, cx);
        if let Some(current) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| Rc::ptr_eq(&f.ticket, form))
        {
            current.jump_picker = false;
            current.jump_picker_ticket = Rc::new(());
            current.advanced_edit = Some(draft);
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn select_advanced_encoding(
        &mut self,
        form: &Rc<()>,
        draft: &Rc<()>,
        encoding: TerminalEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.advanced_scope_matches(form, draft, window, cx)
            || !EDIT_ENCODINGS.contains(&encoding)
        {
            return;
        }
        if let Some(current) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| f.advanced_matches(form, draft))
        {
            let edit = current.advanced_edit.as_mut().expect("matched draft");
            if edit.composing(cx) {
                return;
            }
            edit.encoding = encoding;
            cx.notify();
        }
    }

    fn apply_advanced_edit(
        &mut self,
        form: &Rc<()>,
        draft: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .profiles
            .form
            .as_ref()
            .is_some_and(|f| f.advanced_matches(form, draft))
        {
            return;
        }
        if !self.advanced_scope_matches(form, draft, window, cx) {
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftStale).into());
            cx.notify();
            return;
        }
        let Some(edit) = self
            .profiles
            .form
            .as_ref()
            .filter(|f| f.advanced_matches(form, draft))
            .and_then(|f| f.advanced_edit.as_ref())
        else {
            return;
        };
        if edit.composing(cx) {
            return;
        }
        let options = match edit.values(cx) {
            Ok(value) => value,
            Err(error) => {
                self.profiles.message = Some(tr(cx, error_message(error)).into());
                cx.notify();
                return;
            }
        };
        self.invalidate_profile_test(window, cx);
        if let Some(current) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| f.advanced_matches(form, draft))
        {
            current.advanced = Some(options);
            current.advanced_edit = None;
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftApplied).into());
            cx.notify();
        }
    }

    fn reset_advanced_edit(
        &mut self,
        form: &Rc<()>,
        draft: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .profiles
            .form
            .as_ref()
            .is_some_and(|f| f.advanced_matches(form, draft))
        {
            return;
        }
        if !self.advanced_scope_matches(form, draft, window, cx) {
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftStale).into());
            cx.notify();
            return;
        }
        if !self.profiles.form.as_ref().is_some_and(|f| {
            f.advanced_matches(form, draft)
                && f.advanced.is_some()
                && f.advanced_edit.as_ref().is_some_and(|e| !e.composing(cx))
        }) {
            return;
        }
        self.invalidate_profile_test(window, cx);
        if let Some(current) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| f.advanced_matches(form, draft))
        {
            current.advanced = None;
            current.advanced_edit = None;
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftReset).into());
            cx.notify();
        }
    }

    fn cancel_advanced_edit(&mut self, form: &Rc<()>, draft: &Rc<()>, cx: &mut Context<Self>) {
        if let Some(current) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| f.advanced_matches(form, draft))
        {
            // Never touch the already applied profile policy on cancellation.
            current.advanced_edit = None;
            self.profiles.message = None;
            cx.notify();
        }
    }

    pub(super) fn render_advanced_editor(&self, form: &Form, cx: &Context<Self>) -> Div {
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_1()
            .child(div().text_sm().child(tr(cx, M::AdvancedSshSavedPolicy)));
        if let Some(options) = form.advanced {
            panel = panel.child(div().text_xs().child(format!(
                "{}: {} · {}: {} ms · {}: {} ms · {}: {} ms",
                tr(cx, M::AdvancedSshEncoding),
                options.encoding().label(),
                tr(cx, M::AdvancedSshConnectTimeout),
                options.connect_timeout().as_millis(),
                tr(cx, M::AdvancedSshAuthTimeout),
                options.auth_timeout().as_millis(),
                tr(cx, M::AdvancedSshKeepalive),
                options.keepalive_interval().as_millis()
            )));
        } else {
            panel = panel.child(div().text_xs().child(tr(cx, M::AdvancedSshLegacyPolicy)));
        }
        if form.duplicate.is_some() {
            return panel.child(
                div()
                    .text_xs()
                    .child(tr(cx, M::AdvancedSshDuplicatePreserved)),
            );
        }
        if !form.can_edit_advanced() {
            return panel.child(div().text_xs().child(tr(cx, M::AdvancedSshDirectOnly)));
        }
        let Some(edit) = &form.advanced_edit else {
            let ticket = form.ticket.clone();
            return panel.child(
                Button::new("profile-advanced-open")
                    .small()
                    .label(tr(
                        cx,
                        if form.advanced.is_some() {
                            M::AdvancedSshEdit
                        } else {
                            M::AdvancedSshEnable
                        },
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.begin_advanced_edit(&ticket, window, cx)
                    })),
            );
        };
        let values = edit.values(cx);
        let composing = edit.composing(cx);
        let apply_form = form.ticket.clone();
        let apply_draft = edit.identity.ticket().clone();
        let reset_form = form.ticket.clone();
        let reset_draft = edit.identity.ticket().clone();
        let cancel_form = form.ticket.clone();
        let cancel_draft = edit.identity.ticket().clone();
        panel
            .child(
                div()
                    .text_xs()
                    .child(tr(cx, M::AdvancedSshDraftExplanation)),
            )
            .children(edit.fields.iter().enumerate().map(|(index, input)| {
                div()
                    .child(div().text_xs().child(tr(
                        cx,
                        [
                            M::AdvancedSshConnectRange,
                            M::AdvancedSshAuthRange,
                            M::AdvancedSshKeepaliveRange,
                        ][index],
                    )))
                    .child(Input::new(input).small())
            }))
            .child(div().text_xs().child(tr(cx, M::AdvancedSshEncoding)))
            .child(
                div().flex().flex_wrap().gap_1().children(
                    EDIT_ENCODINGS
                        .into_iter()
                        .enumerate()
                        .map(|(index, encoding)| {
                            let form = form.ticket.clone();
                            let draft = edit.identity.ticket().clone();
                            Button::new(("advanced-encoding", index))
                                .small()
                                .label(encoding.label())
                                .when(edit.encoding == encoding, Button::primary)
                                .disabled(composing)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_advanced_encoding(
                                        &form, &draft, encoding, window, cx,
                                    )
                                }))
                        }),
                ),
            )
            .child(
                div()
                    .text_xs()
                    .child(tr(cx, M::AdvancedSshEncodingUnsupported)),
            )
            .children(
                values
                    .as_ref()
                    .err()
                    .map(|error| div().text_xs().child(tr(cx, error_message(*error)))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("profile-advanced-apply")
                            .small()
                            .primary()
                            .label(tr(cx, M::AdvancedSshApply))
                            .disabled(values.is_err() || composing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply_advanced_edit(&apply_form, &apply_draft, window, cx)
                            })),
                    )
                    .when(form.advanced.is_some(), |row| {
                        row.child(
                            Button::new("profile-advanced-reset")
                                .small()
                                .ghost()
                                .label(tr(cx, M::AdvancedSshResetExplicit))
                                .disabled(composing)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.reset_advanced_edit(&reset_form, &reset_draft, window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("profile-advanced-cancel")
                            .small()
                            .ghost()
                            .label(tr(cx, M::AdvancedSshCancel))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel_advanced_edit(&cancel_form, &cancel_draft, cx)
                            })),
                    ),
            )
    }
}
