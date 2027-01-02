//! Explicit saved advanced SSH review; no generic fallback.
use super::*;
use crate::{
    localization::{UiMessage as M, tr},
    workspace::{RestoreScope, Workspace},
};
use gpui_kit::component::WindowExt;
use session_core::{
    AttemptInputs,
    profiles::{ReviewedSavedAdvanced, SavedProfile},
};
use ssh_restore::{LayoutStamp, RestoreProof};

#[derive(Default)]
struct AdvancedLayout {
    initial: Option<RestoreScope>,
    initial_retired: bool,
    current: Option<RestoreScope>,
    stamp: Rc<LayoutStamp>,
}
impl AdvancedLayout {
    fn bind(&mut self, scope: Option<RestoreScope>) -> bool {
        if self.initial_retired || self.initial.is_some() || scope.is_none() {
            self.retire_initial();
            return false;
        }
        self.initial = scope;
        true
    }
    fn render(
        &mut self,
        scope: Option<RestoreScope>,
        initial_pending: bool,
    ) -> Option<RestoreProof> {
        if initial_pending
            && (self.initial_retired || self.initial.is_none() || self.initial != scope)
        {
            self.retire_initial();
            return None;
        }
        self.current = scope;
        self.stamp.next(scope)
    }
    fn viewport(&self, scope: RestoreScope, proof: RestoreProof) -> Option<Viewport> {
        (self.current == Some(scope))
            .then(|| self.stamp.viewport(proof))
            .flatten()
    }
    fn retire_initial(&mut self) {
        self.initial_retired = true;
        self.invalidate();
    }
    fn invalidate(&mut self) {
        self.current = None;
        self.stamp.next(None);
    }
}

// Initial parked rendering may precede mount of the outer focus scope;
// no action is admitted until the current rendered focus and layout
// witness both exist. After admission, lost mount/focus retires the route.
fn ephemeral_scope_current(
    original: Option<RestoreScope>,
    current: RestoreScope,
    pending: bool,
    rendered: bool,
    focused: bool,
    ime_idle: bool,
) -> bool {
    original == Some(current) && ime_idle && if rendered { focused } else { pending }
}

pub(super) struct AdvancedLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    layout: AdvancedLayout,
    // Independent, permanent first-owner scope for the ephemeral route.
    // Retiring initial layout admission must not reset this witness.
    ephemeral_scope: Option<RestoreScope>,
    ephemeral_focus: Option<FocusHandle>,
    last_catalog_check: Option<Instant>,
}
impl AdvancedLink {
    pub(super) fn new(
        workspace: WeakEntity<Workspace>,
        ephemeral: bool,
        window: &mut Window,
        cx: &mut Context<SshView>,
    ) -> Self {
        let ephemeral_focus = ephemeral.then(|| {
            let focus = cx.focus_handle();
            cx.on_focus_out(&focus, window, |pane, _, window, cx| {
                pane.retire_ephemeral_proxy_attempt(window, cx);
            })
            .detach();
            cx.observe_window_activation(window, |pane, window, cx| {
                if !window.is_window_active() {
                    pane.retire_ephemeral_proxy_attempt(window, cx);
                }
            })
            .detach();
            cx.observe_window_visibility(window, |pane, visible, window, cx| {
                if !visible.is_visible() {
                    pane.retire_ephemeral_proxy_attempt(window, cx);
                }
            })
            .detach();
            cx.observe_window_bounds(window, |pane, window, cx| {
                pane.retire_ephemeral_proxy_attempt(window, cx);
            })
            .detach();
            focus
        });
        Self {
            workspace,
            window: window.window_handle().window_id(),
            layout: AdvancedLayout::default(),
            ephemeral_scope: None,
            ephemeral_focus,
            last_catalog_check: None,
        }
    }
}

pub(super) struct AdvancedAuthReview {
    scope: RestoreScope,
    review_id: u128,
    generation: u64,
    review: ReviewedSavedAdvanced,
}

fn exact_connected_advanced_origin<'a>(
    origin: Option<&'a SavedProfile>,
    frozen: Option<&SavedProfile>,
    status: &PaneStatus,
    generation: u64,
    input_idle: bool,
    pending: bool,
) -> Option<&'a SavedProfile> {
    let origin = origin?;
    (status == &PaneStatus::Connected
        && generation > 0
        && input_idle
        && !pending
        && frozen == Some(origin)
        && origin.profile.advanced_options().is_some())
    .then_some(origin)
}

impl SshView {
    /// Only the actual connected advanced holder may request an independent
    /// new saved tab. This returns no credentials, transport, or raw Target.
    pub(crate) fn connected_advanced_new_tab_origin(&self) -> Option<&SavedProfile> {
        exact_connected_advanced_origin(
            self.saved_origin(),
            self.session.saved_advanced_profile(),
            self.session.status(),
            self.session.generation(),
            self.quick_search_allowed(),
            self.session.pending_saved_advanced(),
        )
    }

    pub(crate) fn bind_advanced_scope(
        &mut self,
        scope: Option<RestoreScope>,
        cx: &mut Context<Self>,
    ) {
        if !self.advanced.as_mut().is_some_and(|link| {
            let bound = link.layout.bind(scope);
            if bound && link.ephemeral_focus.is_some() {
                link.ephemeral_scope = scope;
            }
            bound
        }) {
            self.cancel_pending_advanced(cx);
        }
        cx.notify();
    }

    fn ephemeral_proxy_preauth(&self) -> bool {
        self.session.is_ephemeral_advanced_proxy()
            && (self.session.pending_saved_advanced()
                || self.session.status().awaits_secret()
                || matches!(
                    self.session.status(),
                    PaneStatus::Connecting | PaneStatus::WaitingForLayout
                ))
    }

    pub(crate) fn cancel_pending_advanced(&mut self, cx: &mut Context<Self>) {
        let ephemeral = self.ephemeral_proxy_preauth();
        if let Some(link) = self.advanced.as_mut() {
            link.layout.retire_initial();
            if ephemeral {
                link.ephemeral_scope = None;
            }
        }
        let cancelled = if ephemeral {
            // This also revokes a waiting auth phase or in-flight worker.
            // No generic reconnect is possible for this route.
            self.session.disconnect()
        } else {
            self.session.cancel_pending_saved_advanced()
        };
        if cancelled {
            self.notice = Some(tr(cx, M::AdvancedSshReviewCancelled));
            cx.notify();
        }
    }

    pub(super) fn ephemeral_advanced_focus_scope(&self) -> Option<FocusHandle> {
        self.advanced.as_ref()?.ephemeral_focus.clone()
    }

    pub(crate) fn retire_ephemeral_proxy_attempt(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.is_ephemeral_advanced_proxy() {
            self.clear_auth_prompt(window, cx);
            if self.ephemeral_proxy_preauth() {
                self.cancel_pending_advanced(cx);
            }
        }
    }

    pub(crate) fn retire_ephemeral_proxy_if_scope_changed(
        &mut self,
        scope: Option<RestoreScope>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.is_ephemeral_advanced_proxy()
            && self.advanced.as_ref().is_some_and(|link| {
                scope.is_none()
                    || scope != link.ephemeral_scope
                    || !window.is_window_active()
                    || window.window_handle().window_id() != link.window
                    || window.has_active_dialog(cx)
                    || cx.has_active_drag()
            })
        {
            self.retire_ephemeral_proxy_attempt(window, cx);
        }
    }

    /// While pre-authentication is live, even a hidden pane keeps polling
    /// solely to retire its credential scope and stop its worker. Both
    /// visibility/owner and exact original V6 catalog must remain current.
    pub(super) fn poll_ephemeral_proxy_lifetime(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.session.is_ephemeral_advanced_proxy() {
            return;
        }
        if !self.ephemeral_proxy_preauth() {
            if self.auth_prompt.is_some() {
                self.clear_auth_prompt(window, cx);
            }
            return;
        }
        let Some((workspace, scope)) = self.advanced_current_scope(window, cx) else {
            self.retire_ephemeral_proxy_attempt(window, cx);
            return;
        };
        let now = Instant::now();
        let due = self.advanced.as_ref().is_some_and(|link| {
            link.last_catalog_check.is_none_or(|last| {
                now.saturating_duration_since(last) >= Duration::from_millis(100)
            })
        });
        // Avoid parsing the entire bounded catalog every terminal frame.
        // Opening/submitting EACH credential prompt still does a fresh
        // exact disk CAS, independently of this lifetime polling interval.
        if due {
            let current = workspace
                .read(cx)
                .jump_store(scope)
                .is_ok_and(|store| self.session.ephemeral_proxy_catalog_current(store));
            if current {
                if let Some(link) = self.advanced.as_mut() {
                    link.last_catalog_check = Some(now);
                }
            } else {
                self.retire_ephemeral_proxy_attempt(window, cx);
            }
        }
    }

    pub(crate) fn ephemeral_proxy_poll_needed(&self) -> bool {
        self.ephemeral_proxy_preauth()
            || (self.session.is_ephemeral_advanced_proxy() && self.auth_prompt.is_some())
    }

    fn advanced_current_scope(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Workspace>, RestoreScope)> {
        let link = self.advanced.as_ref()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
        {
            return None;
        }
        let workspace = link.workspace.upgrade()?;
        let scope = workspace.read(cx).jump_scope(cx.entity_id())?;
        if let Some(focus) = &link.ephemeral_focus
            && !ephemeral_scope_current(
                link.ephemeral_scope,
                scope,
                self.session.pending_saved_advanced(),
                focus.is_rendered(window),
                focus.contains_focused(window, cx),
                self.ime.borrow().marked(self.ticket()).is_none(),
            )
        {
            return None;
        }
        Some((workspace, scope))
    }

    pub(super) fn advanced_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        self.advanced.as_ref()?;
        let pending = self.session.pending_saved_advanced();
        let scope = if pending
            || self.session.status().awaits_secret()
            || self.session.status().can_reconnect()
            || self.ephemeral_proxy_preauth()
        {
            self.advanced_current_scope(window, cx)
                .map(|(_, scope)| scope)
        } else {
            None
        };
        let proof = self.advanced.as_mut()?.layout.render(scope, pending);
        if self.ephemeral_proxy_preauth() && proof.is_none() {
            self.retire_ephemeral_proxy_attempt(window, cx);
        } else if pending && proof.is_none() {
            self.cancel_pending_advanced(cx);
        } else if self.session.status().awaits_secret() && proof.is_none() {
            self.clear_auth_prompt(window, cx);
        }
        proof
    }

    pub(super) fn advanced_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.advanced.as_ref()?.layout.stamp.clone(), proof?))
    }

    fn advanced_admission(
        &self,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Workspace>, RestoreScope, Viewport)> {
        let (workspace, scope) = self.advanced_current_scope(window, cx)?;
        let link = self.advanced.as_ref()?;
        if let Some(focus) = &link.ephemeral_focus
            && (!focus.is_rendered(window) || !focus.contains_focused(window, cx))
        {
            return None;
        }
        let size = link.layout.viewport(scope, proof?)?;
        Some((workspace, scope, size))
    }

    pub(super) fn start_saved_advanced_ui(
        &mut self,
        generation: u64,
        review_id: u128,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation
            || self.session.saved_advanced_review_id() != Some(review_id)
        {
            return;
        }
        let pending = self.session.pending_saved_advanced();
        let Some((workspace, scope, size)) = self.advanced_admission(proof, window, cx) else {
            if pending {
                self.cancel_pending_advanced(cx);
            }
            self.notice = Some(tr(cx, M::AdvancedSshReviewCancelled));
            cx.notify();
            return;
        };
        let admitted = match workspace.read(cx).jump_store(scope) {
            Ok(store) if pending => {
                self.session
                    .admit_saved_advanced(generation, review_id, store, Some(size))
            }
            Ok(store)
                if generation > 0
                    && !self.session.is_ephemeral_advanced_proxy()
                    && self.session.status().can_reconnect() =>
            {
                self.session
                    .saved_advanced_profile()
                    .and_then(|row| store.review_saved_advanced(row).ok())
                    .is_some_and(|review| {
                        self.session.reconnect_saved_advanced(
                            generation,
                            review_id,
                            store,
                            review,
                            Some(size),
                        )
                    })
            }
            _ => false,
        };
        if admitted {
            self.advanced.as_mut().unwrap().layout.retire_initial();
            self.invalidate_special_review();
            self.invalidate_display_review();
            self.invalidate_live_search();
            self.invalidate_select_all();
            self.abandon_ime();
            self.keywords = None;
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            if pending {
                self.cancel_pending_advanced(cx);
            }
            self.notice = Some(tr(cx, M::AdvancedSshReviewRefused));
        }
        cx.notify();
    }

    /// Freeze a fresh exact catalog review when the user explicitly opens
    /// the one-attempt masked credential prompt, before reading any text.
    pub(super) fn advanced_auth_review(
        &self,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AdvancedAuthReview> {
        let (workspace, scope, _) = self.advanced_admission(proof, window, cx)?;
        let review_id = self.session.saved_advanced_review_id()?;
        let store = workspace.read(cx).jump_store(scope).ok()?;
        let review = if self.session.is_ephemeral_advanced_proxy() {
            self.session.fresh_ephemeral_proxy_review(store)?
        } else {
            store
                .review_saved_advanced(self.session.saved_advanced_profile()?)
                .ok()?
        };
        Some(AdvancedAuthReview {
            scope,
            review_id,
            generation: self.session.generation(),
            review,
        })
    }

    pub(super) fn advanced_auth_scope_current(
        &self,
        review: &AdvancedAuthReview,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.session.saved_advanced_review_id() == Some(review.review_id)
            && self.session.generation() == review.generation
            && self
                .advanced_admission(proof, window, cx)
                .is_some_and(|(workspace, scope, _)| {
                    scope == review.scope
                        && (!self.session.is_ephemeral_advanced_proxy()
                            || workspace.read(cx).jump_store(scope).is_ok_and(|store| {
                                self.session.ephemeral_proxy_catalog_current(store)
                            }))
                })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn retry_advanced_ui(
        &mut self,
        generation: u64,
        review: AdvancedAuthReview,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
        inputs: AttemptInputs,
        transfer: Option<session_core::ephemeral_proxy_transfer::EphemeralProxyTransfer>,
    ) -> bool {
        let Some((workspace, scope, size)) = self.advanced_admission(proof, window, cx) else {
            return false;
        };
        if scope != review.scope
            || generation != review.generation
            || self.session.generation() != review.generation
            || self.session.saved_advanced_review_id() != Some(review.review_id)
        {
            return false;
        }
        let Ok(store) = workspace.read(cx).jump_store(scope) else {
            return false;
        };
        if self.session.is_ephemeral_advanced_proxy() {
            if !crate::workspace::EPHEMERAL_PROXY_LAUNCH_PROVEN {
                return false;
            }
            let Some(transfer) = transfer else {
                return false;
            };
            self.session.retry_guarded_ephemeral_advanced_proxy(
                generation,
                review.review_id,
                store,
                review.review,
                Some(size),
                inputs,
                transfer,
            )
        } else if transfer.is_none() {
            self.session.retry_saved_advanced(
                generation,
                review.review_id,
                store,
                review.review,
                Some(size),
                inputs,
            )
        } else {
            false
        }
    }

    pub(super) fn advanced_review_panel(&self, cx: &Context<Self>) -> Option<Div> {
        let row = self.session.saved_advanced_profile()?;
        if !(self.session.pending_saved_advanced()
            || self.session.status().awaits_secret()
            || self.session.status().can_reconnect())
        {
            return None;
        }
        let p = &row.profile;
        let options = self.session.saved_advanced_options()?;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .child(div().text_xs().child(tr(cx, M::AdvancedSshReviewWarning)))
                .children(
                    self.session
                        .ephemeral_proxy_transfer_receipt()
                        .map(|receipt| {
                            use session_core::ephemeral_proxy_transfer::TransferPhase;
                            div().text_xs().child(format!(
                                "{} · {}",
                                tr(
                                    cx,
                                    match receipt.phase {
                                        TransferPhase::NotDispatched =>
                                            M::EphemeralTransferNotDispatched,
                                        TransferPhase::ProxyPossiblySubmitted =>
                                            M::EphemeralTransferProxyPossible,
                                        TransferPhase::SshPossiblySubmitted =>
                                            M::EphemeralTransferSshPossible,
                                    }
                                ),
                                tr(
                                    cx,
                                    if receipt.revoked {
                                        M::EphemeralTransferRevoked
                                    } else {
                                        M::EphemeralTransferReceipt
                                    }
                                )
                            ))
                        }),
                )
                .child(div().text_xs().child(format!(
                    "{} · {}@{}",
                    p.label.escape_debug(),
                    p.user.escape_debug(),
                    p.address.escape_debug()
                )))
                .children(p.proxy.as_ref().map(|route| {
                    div().text_xs().child(format!(
                        "{} {} · {}",
                        match route.kind {
                            session_core::proxy::ProxyKind::HttpConnect => "HTTP CONNECT",
                            session_core::proxy::ProxyKind::Socks5 => "SOCKS5",
                        },
                        route.address.escape_debug(),
                        tr(
                            cx,
                            match route.auth_mode {
                                session_core::proxy::ProxyAuthMode::NoAuth => M::NoAuth,
                                session_core::proxy::ProxyAuthMode::UserPassword =>
                                    M::OneTimeProxyAuth,
                            }
                        )
                    ))
                }))
                .child(div().text_xs().child(format!(
                    "{}: {}",
                    tr(cx, M::AdvancedSshReviewPin),
                    p.host_key
                )))
                .child(div().text_xs().child(format!(
                    "{}: {} · {}: {}",
                    tr(cx, M::AdvancedSshEncoding),
                    options.encoding().label(),
                    tr(cx, M::AdvancedSshAuthMethod),
                    tr(
                        cx,
                        match p.auth {
                            session_core::profiles::ProfileAuth::PrivateKey =>
                                M::AdvancedSshPrivateKey,
                            session_core::profiles::ProfileAuth::Password => M::AdvancedSshPassword,
                        }
                    )
                )))
                .child(div().text_xs().child(format!(
                    "{}: {} ms · {}: {} ms · {}: {} ms",
                    tr(cx, M::AdvancedSshConnectTimeout),
                    options.connect_timeout().as_millis(),
                    tr(cx, M::AdvancedSshAuthTimeout),
                    options.auth_timeout().as_millis(),
                    tr(cx, M::AdvancedSshKeepalive),
                    options.keepalive_interval().as_millis()
                ))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn ephemeral_first_scope_never_rearms_after_hide_focus_or_ime_loss() {
        let a = RestoreScope::fixture(1, 1, 10);
        let b = RestoreScope::fixture(1, 1, 11);
        assert!(ephemeral_scope_current(
            Some(a),
            a,
            true,
            false,
            false,
            true
        ));
        assert!(!ephemeral_scope_current(
            Some(a),
            a,
            false,
            false,
            false,
            true
        ));
        assert!(ephemeral_scope_current(Some(a), a, false, true, true, true));
        assert!(!ephemeral_scope_current(
            Some(a),
            a,
            false,
            true,
            false,
            true
        ));
        assert!(!ephemeral_scope_current(
            Some(a),
            a,
            false,
            true,
            true,
            false
        ));
        assert!(!ephemeral_scope_current(
            Some(a),
            b,
            false,
            true,
            true,
            true
        ));
        assert!(!ephemeral_scope_current(None, a, false, true, true, true));
        assert!(!ephemeral_scope_current(None, a, true, false, false, true));
    }

    #[::core::prelude::v1::test]
    fn new_tab_requires_exact_connected_advanced_origin_and_input_idle() {
        use session_core::{
            profiles::{Profile, ProfileAuth, ProfileStore},
            ssh_advanced::AdvancedOptions,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
        let id = store
            .insert_with_id(Profile {
                label: "fixture".into(),
                address: "fixture.invalid:22".into(),
                user: "tester".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: Fingerprint::Sha256([2; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: Some(Box::new(
                    AdvancedOptions::new(
                        30_000,
                        45_000,
                        20_000,
                        session_core::terminal_encoding::TerminalEncoding::Utf8,
                    )
                    .unwrap(),
                )),
                initial_dir: None,
            })
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        let status = PaneStatus::Connected;
        let accept = |frozen: Option<&SavedProfile>,
                      status: &PaneStatus,
                      generation,
                      idle,
                      pending| {
            exact_connected_advanced_origin(Some(&row), frozen, status, generation, idle, pending)
        };
        assert!(accept(Some(&row), &status, 1, true, false) == Some(&row));
        assert!(accept(Some(&row), &status, 0, true, false).is_none());
        assert!(accept(Some(&row), &status, 1, false, false).is_none());
        assert!(accept(Some(&row), &status, 1, true, true).is_none());
        assert!(accept(Some(&row), &PaneStatus::Closed(None), 1, true, false).is_none());
        assert!(accept(None, &status, 1, true, false).is_none());
        let mut changed = row.clone();
        changed.profile.label = "different fixture".into();
        assert!(accept(Some(&changed), &status, 1, true, false).is_none());
        assert!(store.review_saved_advanced(&row).is_ok());
        store.save(&row, changed.profile).unwrap();
        assert!(store.review_saved_advanced(&row).is_err());
    }

    #[::core::prelude::v1::test]
    fn advanced_layout_requires_initial_scope_latest_measurement_and_fresh_retry_scope() {
        let a = RestoreScope::fixture(1, 2, 3);
        let changed = RestoreScope::fixture(1, 2, 4);
        let mut layout = AdvancedLayout::default();
        assert!(layout.bind(Some(a)));
        let first = layout.render(Some(a), true).unwrap();
        assert!(layout.viewport(a, first).is_none());
        let actual = Size::new(px(777.), px(333.));
        let geometry = terminal_runtime::display::process_display().geometry();
        layout.stamp.measure(first, actual, geometry);
        assert_eq!(layout.viewport(a, first), grid_size_for(actual, geometry));
        assert!(layout.viewport(changed, first).is_none());
        assert!(layout.render(Some(changed), true).is_none());
        assert!(layout.render(Some(a), true).is_none());
        assert!(!layout.bind(Some(a)));
        layout.stamp.measure(first, actual, geometry);
        assert!(layout.viewport(a, first).is_none());
        let retry = layout.render(Some(changed), false).unwrap();
        layout.stamp.measure(retry, actual, geometry);
        assert!(layout.viewport(changed, retry).is_some());
        assert!(layout.viewport(a, first).is_none());
        layout.invalidate();
        assert!(layout.viewport(changed, retry).is_none());
        assert!(layout.render(None, false).is_none());
    }
}
