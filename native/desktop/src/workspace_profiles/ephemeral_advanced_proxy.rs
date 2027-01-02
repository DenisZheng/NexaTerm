//! Isolated one-shot V6 draft and catalog verification. A separate explicit
//! action opens an inert connection review pane. No saved row or Form mutation.
use super::*;
use crate::workspace::{EPHEMERAL_PROXY_LAUNCH_PROVEN, ProfileTestContext};
use gpui_kit::component::WindowExt;
use session_core::{
    profiles::{EphemeralAdvancedProxyDraft, ReviewedSavedAdvanced},
    terminal_encoding::TerminalEncoding,
};

use super::advanced_policy::{EDIT_ENCODINGS, enable_defaults, parse_draft};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    workspace: ProfileTestContext,
    generation: Option<u64>,
}

pub(super) struct Draft {
    ticket: Rc<()>,
    scope: Scope,
    row: SavedProfile,
    revision: u64,
    original: Option<EphemeralAdvancedProxyDraft>,
    verified: Option<ReviewedSavedAdvanced>,
    fields: [Entity<InputState>; 3],
    encoding: TerminalEncoding,
    _edits: Vec<Subscription>,
}

impl Draft {
    fn composing(&self, cx: &App) -> bool {
        self.fields
            .iter()
            .any(|field| field.read(cx).is_composing())
    }

    fn options(&self, cx: &App) -> Option<AdvancedOptions> {
        let values = self
            .fields
            .each_ref()
            .map(|field| field.read(cx).value().to_string());
        parse_draft(values.each_ref().map(String::as_str), self.encoding).ok()
    }
}

impl Workspace {
    pub(super) fn can_review_ephemeral_proxy(&self, row: &SavedProfile) -> bool {
        self.profiles.selection_idle()
            && self.allows_open_connection()
            && self
                .profiles
                .store
                .as_ref()
                .is_some_and(|store| store.ephemeral_advanced_proxy_available(row))
    }

    fn ephemeral_proxy_scope(&self, window: &mut Window, cx: &mut App) -> Option<Scope> {
        if window.has_active_dialog(cx)
            || cx.has_active_drag()
            || self.profiles.search_composing(cx)
        {
            return None;
        }
        let workspace = self.profile_test_context(window)?;
        let generation = match self.active_pane() {
            Some(pane) if pane.read(cx).quick_search_allowed() => {
                Some(pane.read(cx).quick_search_generation())
            }
            Some(_) => return None,
            None => None,
        };
        Some(Scope {
            workspace,
            generation,
        })
    }

    pub(crate) fn retire_ephemeral_proxy_draft(&mut self, cx: &mut Context<Self>) {
        if self.profiles.ephemeral_proxy.is_some() {
            self.revoke_mcp_live_monitor();
            self.profiles.ephemeral_proxy = None;
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftStale).into());
            cx.notify();
        }
    }

    pub(crate) fn retire_stale_ephemeral_proxy_draft(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = &self.profiles.ephemeral_proxy
            && self.ephemeral_proxy_scope(window, cx) != Some(draft.scope)
        {
            window.invalidate_interaction_scope();
            self.retire_ephemeral_proxy_draft(cx);
        }
    }

    pub(super) fn begin_ephemeral_proxy_draft(
        &mut self,
        row: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_review_ephemeral_proxy(row) {
            return;
        }
        let Some(scope) = self.ephemeral_proxy_scope(window, cx) else {
            return;
        };
        let original = match self
            .profiles
            .snapshot_profile_store()
            .and_then(|store| store.begin_ephemeral_advanced_proxy(row))
        {
            Ok(value) => value,
            Err(error) => {
                self.profiles.message = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let revision = original.catalog_revision();
        let values = enable_defaults();
        let fields = [
            values.connect_timeout().as_millis().to_string(),
            values.auth_timeout().as_millis().to_string(),
            values.keepalive_interval().as_millis().to_string(),
        ]
        .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)));
        let ticket = Rc::new(());
        let edits = fields
            .iter()
            .map(|field| {
                let ticket = ticket.clone();
                cx.subscribe_in(field, window, move |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change)
                        && this
                            .profiles
                            .ephemeral_proxy
                            .as_ref()
                            .is_some_and(|draft| Rc::ptr_eq(&draft.ticket, &ticket))
                    {
                        cx.notify();
                    }
                })
            })
            .collect();
        self.profiles.pending_delete = None;
        self.profiles.invalidate_organizer_drag();
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.ephemeral_proxy = Some(Box::new(Draft {
            ticket,
            scope,
            row: original.row().clone(),
            revision,
            original: Some(original),
            verified: None,
            fields,
            encoding: values.encoding(),
            _edits: edits,
        }));
        cx.notify();
    }

    fn current_ephemeral_draft(&self, ticket: &Rc<()>, window: &mut Window, cx: &mut App) -> bool {
        self.profiles.ephemeral_proxy.as_ref().is_some_and(|draft| {
            Rc::ptr_eq(&draft.ticket, ticket)
                && self.ephemeral_proxy_scope(window, cx) == Some(draft.scope)
                && !draft.composing(cx)
        })
    }

    fn select_ephemeral_encoding(
        &mut self,
        ticket: &Rc<()>,
        encoding: TerminalEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !EDIT_ENCODINGS.contains(&encoding) || !self.current_ephemeral_draft(ticket, window, cx)
        {
            return;
        }
        if let Some(draft) = self.profiles.ephemeral_proxy.as_mut()
            && draft.original.is_some()
        {
            draft.encoding = encoding;
            cx.notify();
        }
    }

    fn verify_ephemeral_proxy_preview(
        &mut self,
        ticket: &Rc<()>,
        expected: AdvancedOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.current_ephemeral_draft(ticket, window, cx) {
            return;
        }
        let Some(draft) = self.profiles.ephemeral_proxy.as_mut() else {
            return;
        };
        if draft.options(cx) != Some(expected) {
            return;
        }
        let Some(original) = draft.original.take() else {
            return;
        };
        match self
            .profiles
            .snapshot_profile_store()
            .and_then(|store| store.confirm_ephemeral_advanced_proxy(original, expected))
        {
            Ok(review) => {
                if let Some(draft) = self.profiles.ephemeral_proxy.as_mut() {
                    draft.verified = Some(review);
                }
            }
            Err(error) => {
                self.profiles.ephemeral_proxy = None;
                self.profiles.message = Some(error.to_string());
            }
        }
        cx.notify();
    }

    /// The separate action transfers the frozen review into a parked
    /// single pane. No credentials are requested or sent here.
    fn open_verified_ephemeral_proxy(
        &mut self,
        ticket: &Rc<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !EPHEMERAL_PROXY_LAUNCH_PROVEN || !self.current_ephemeral_draft(ticket, window, cx) {
            return;
        }
        let review = self
            .profiles
            .ephemeral_proxy
            .as_mut()
            .and_then(|draft| draft.verified.take());
        let Some(review) = review else {
            return;
        };
        let exact = self.profiles.snapshot_profile_store().is_ok_and(|store| {
            store
                .verify_ephemeral_advanced_proxy_review(&review)
                .is_ok()
        });
        // Consume the reviewed draft on success OR refusal. Its contents
        // must never become ordinary profile settings or a replay token.
        self.invalidate_owner_transition(window);
        self.profiles.ephemeral_proxy = None;
        if !exact || !self.open_ephemeral_advanced_review(review, window, cx) {
            self.profiles.message = Some(tr(cx, M::AdvancedSshDraftStale).into());
        }
        cx.notify();
    }

    pub(super) fn render_ephemeral_proxy_draft(&self, cx: &Context<Self>) -> Option<Div> {
        let draft = self.profiles.ephemeral_proxy.as_ref()?;
        let row = &draft.row.profile;
        let route = row.proxy.as_ref()?;
        let cancel = draft.ticket.clone();
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_1()
            .child(div().text_sm().child(tr(cx, M::EphemeralProxyPreview)))
            .child(div().text_xs().child(tr(cx, M::EphemeralProxyReviewOnly)))
            .child(div().text_xs().child(format!(
                "{} · {}@{} · V6 #{}",
                row.label.escape_debug(),
                row.user.escape_debug(),
                row.address.escape_debug(),
                draft.revision
            )))
            .child(div().text_xs().child(format!(
                "{} · {} · {}",
                match route.kind {
                    ProxyKind::HttpConnect => "HTTP CONNECT",
                    ProxyKind::Socks5 => "SOCKS5",
                },
                route.address.escape_debug(),
                tr(cx, M::OneTimeProxyAuth)
            )))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::AdvancedSshReviewPin),
                row.host_key
            )))
            .child(div().text_xs().child(tr(
                cx,
                match row.auth {
                    ProfileAuth::Password => M::AdvancedSshPassword,
                    ProfileAuth::PrivateKey => M::AdvancedSshPrivateKey,
                },
            )));
        if let Some(verified) = &draft.verified {
            let options = verified.options();
            panel = panel
                .child(div().text_xs().child(format!(
                    "{} · {} ms · {} ms · {} ms",
                    options.encoding().label(),
                    options.connect_timeout().as_millis(),
                    options.auth_timeout().as_millis(),
                    options.keepalive_interval().as_millis()
                )))
                .child(div().text_xs().child(tr(
                    cx,
                    if EPHEMERAL_PROXY_LAUNCH_PROVEN {
                        M::EphemeralProxyVerifiedPreview
                    } else {
                        M::EphemeralProxyLaunchBlocked
                    },
                )))
                .children(EPHEMERAL_PROXY_LAUNCH_PROVEN.then(|| {
                    let ticket = draft.ticket.clone();
                    Button::new("ephemeral-proxy-open-parked-review")
                        .small()
                        .label(tr(cx, M::EphemeralProxyOpenReview))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_verified_ephemeral_proxy(&ticket, window, cx)
                        }))
                }));
        } else {
            let values = draft.options(cx);
            let composing = draft.composing(cx);
            panel = panel
                .children(draft.fields.iter().enumerate().map(|(index, input)| {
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
                                let ticket = draft.ticket.clone();
                                Button::new(("ephemeral-proxy-encoding", index))
                                    .small()
                                    .label(encoding.label())
                                    .when(draft.encoding == encoding, Button::primary)
                                    .disabled(composing)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_ephemeral_encoding(
                                            &ticket, encoding, window, cx,
                                        )
                                    }))
                            }),
                    ),
                )
                .children(values.map(|options| {
                    let ticket = draft.ticket.clone();
                    Button::new("ephemeral-proxy-verify-preview")
                        .small()
                        .label(tr(cx, M::EphemeralProxyVerifyPreview))
                        .disabled(composing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.verify_ephemeral_proxy_preview(&ticket, options, window, cx)
                        }))
                }));
        }
        Some(
            panel.child(
                Button::new("ephemeral-proxy-close-preview")
                    .small()
                    .ghost()
                    .label(tr(cx, M::Back))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this
                            .profiles
                            .ephemeral_proxy
                            .as_ref()
                            .is_some_and(|d| Rc::ptr_eq(&d.ticket, &cancel))
                        {
                            this.invalidate_owner_transition(window);
                            this.profiles.ephemeral_proxy = None;
                            cx.notify();
                        }
                    })),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn draft_scope_distinguishes_owner_generation_and_layout_epoch() {
        let a = Scope {
            workspace: crate::workspace::test_profile_import_context(10, 20),
            generation: Some(2),
        };
        assert!(
            a == Scope {
                workspace: a.workspace,
                generation: Some(2)
            }
        );
        assert!(
            a != Scope {
                workspace: a.workspace,
                generation: Some(3)
            }
        );
        assert!(
            a != Scope {
                workspace: crate::workspace::test_profile_import_context(11, 20),
                generation: Some(2)
            }
        );
        assert!(
            a != Scope {
                workspace: crate::workspace::test_profile_import_context(10, 21),
                generation: Some(2)
            }
        );
        assert!(
            a != Scope {
                workspace: a.workspace,
                generation: None
            }
        );
    }
}
