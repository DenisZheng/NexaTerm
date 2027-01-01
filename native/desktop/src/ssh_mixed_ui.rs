//! Explicit admission for one visible member of a frozen mixed direct pair.
use super::*;
use crate::{
    localization::{UiMessage as M, active, tr},
    workspace::{MixedLayoutWitness, RestoreScope, Workspace},
};
use gpui_kit::component::WindowExt;
use session_core::{AttemptInputs, profiles::ui_preferences::Locale};
use ssh_restore::{LayoutStamp, RestoreProof};

pub(crate) fn mixed_text(cx: &App, zh: &'static str, en: &'static str) -> &'static str {
    if active(cx).effective == Locale::English {
        en
    } else {
        zh
    }
}

type MeasuredEpoch = Rc<Cell<Option<(RestoreProof, u64)>>>;

fn measured_current(
    current: Option<RestoreScope>,
    measured: Option<(RestoreProof, u64)>,
    scope: RestoreScope,
    proof: RestoreProof,
    epoch: u64,
) -> bool {
    current == Some(scope) && measured == Some((proof, epoch))
}

pub(super) struct MixedLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    witness: Option<MixedLayoutWitness>,
    stamp: Rc<LayoutStamp>,
    current: Cell<Option<RestoreScope>>,
    measured_epoch: MeasuredEpoch,
}

impl MixedLink {
    fn new(workspace: WeakEntity<Workspace>, window: &Window) -> Self {
        Self {
            workspace,
            window: window.window_handle().window_id(),
            witness: None,
            stamp: Rc::default(),
            current: Cell::new(None),
            measured_epoch: Rc::new(Cell::new(None)),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct MixedAuthReview {
    scope: RestoreScope,
    generation: u64,
    nonce: u128,
    size: Viewport,
    geometry_epoch: u64,
}

impl MixedAuthReview {
    fn matches(self, current: Self) -> bool {
        self == current
    }
}

impl SshView {
    pub(crate) fn new_parked_mixed_ui(
        session: PaneSession,
        label: &'static str,
        focused: bool,
        ime: SharedIme,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::build(session, label, focused, ime, window, cx);
        // Deliberately no saved_origin binding: generic snapshot, duplicate
        // and grow paths must not silently reopen an ordinary member as a
        // legacy SSH session, or downgrade its advanced sibling.
        view.mixed = Some(Box::new(MixedLink::new(workspace, window)));
        view
    }

    pub(crate) fn bind_mixed_layout(
        &mut self,
        witness: MixedLayoutWitness,
        cx: &mut Context<Self>,
    ) {
        if let Some(link) = self.mixed.as_mut()
            && link.witness.is_none()
            && self
                .session
                .mixed_saved_slot()
                .is_some_and(|slot| witness.owns(cx.entity_id(), slot))
        {
            link.witness = Some(witness);
        }
        cx.notify();
    }

    pub(crate) fn cancel_pending_mixed_ui(&mut self, cx: &mut Context<Self>) {
        if let Some(link) = self.mixed.as_ref() {
            link.current.set(None);
            link.measured_epoch.set(None);
            link.stamp.next(None);
        }
        if self.session.cancel_mixed_saved_review() {
            cx.notify();
        }
    }

    fn mixed_current_scope(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Workspace>, RestoreScope, MixedLayoutWitness)> {
        let link = self.mixed.as_ref()?;
        let witness = link.witness?;
        let slot = self.session.mixed_saved_slot()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !witness.owns(cx.entity_id(), slot)
        {
            return None;
        }
        let workspace = link.workspace.upgrade()?;
        let scope = workspace
            .read(cx)
            .mixed_layout_scope(cx.entity_id(), witness, cx)?;
        Some((workspace, scope, witness))
    }

    pub(super) fn mixed_render(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<RestoreProof> {
        self.mixed.as_ref()?;
        let scope =
            if self.session.status().can_reconnect() || self.session.status().awaits_secret() {
                self.mixed_current_scope(window, cx)
                    .map(|(_, scope, _)| scope)
            } else {
                None
            };
        let link = self.mixed.as_ref()?;
        link.current.set(scope);
        link.measured_epoch.set(None);
        link.stamp.next(scope)
    }

    pub(super) fn mixed_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.mixed.as_ref()?.stamp.clone(), proof?))
    }

    pub(super) fn mixed_measurement_epoch(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(MeasuredEpoch, RestoreProof)> {
        Some((self.mixed.as_ref()?.measured_epoch.clone(), proof?))
    }

    fn mixed_admission(
        &self,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(
        Entity<Workspace>,
        RestoreScope,
        MixedLayoutWitness,
        Viewport,
        u64,
    )> {
        let (workspace, scope, witness) = self.mixed_current_scope(window, cx)?;
        let link = self.mixed.as_ref()?;
        let proof = proof?;
        let epoch = self.geometry_layout_epoch.get()?;
        if !measured_current(
            link.current.get(),
            link.measured_epoch.get(),
            scope,
            proof,
            epoch,
        ) {
            return None;
        }
        let size = link.stamp.viewport(proof)?;
        let bounds = self.grid_bounds.get()?;
        let geometry = self.session.frame().display.geometry();
        // The canvas stamps the actual same-frame grid and its bounds epoch.
        // Recheck both -- never fabricate a viewport from default dimensions.
        if grid_size_for(bounds.size, geometry) != Some(size) {
            return None;
        }
        Some((workspace, scope, witness, size, epoch))
    }

    pub(super) fn mixed_action(
        &self,
        proof: Option<RestoreProof>,
        cx: &Context<Self>,
    ) -> Option<Button> {
        let nonce = self.session.mixed_saved_review_id()?;
        let generation = self.session.generation();
        self.session.status().can_reconnect().then(|| {
            Button::new("ssh-mixed-slot-connect")
                .label(mixed_text(
                    cx,
                    "审核并连接此窗格",
                    "Review and connect this pane",
                ))
                .disabled(proof.is_none())
                .on_click(cx.listener(move |pane, _, window, cx| {
                    pane.start_mixed_ui(generation, nonce, proof, window, cx)
                }))
        })
    }

    fn start_mixed_ui(
        &mut self,
        generation: u64,
        nonce: u128,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation
            || self.session.mixed_saved_review_id() != Some(nonce)
            || !self.session.status().can_reconnect()
        {
            return;
        }
        let started = self.mixed_admission(proof, window, cx).and_then(
            |(workspace, scope, witness, size, _)| {
                let store = workspace
                    .read(cx)
                    .mixed_layout_store(scope, witness, cx)
                    .ok()?;
                let fresh =
                    self.session
                        .begin_mixed_saved_review(generation, nonce, store, Some(size))?;
                Some(self.session.admit_mixed_saved(
                    generation,
                    fresh,
                    store,
                    Some(size),
                    AttemptInputs::new(),
                ))
            },
        ) == Some(true);
        if started {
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
            self.cancel_pending_mixed_ui(cx);
            self.notice = Some(tr(cx, M::AdvancedSshReviewRefused));
        }
        cx.notify();
    }

    /// Freeze the exact current slot/viewport/nonce before any credential
    /// field is read. The prompt overlay does not change the canvas layout.
    pub(super) fn mixed_auth_review(
        &mut self,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<MixedAuthReview> {
        if !self.session.status().awaits_secret() {
            return None;
        }
        let (workspace, scope, witness, size, geometry_epoch) =
            self.mixed_admission(proof, window, cx)?;
        let generation = self.session.generation();
        let nonce = self.session.mixed_saved_review_id()?;
        let store = workspace
            .read(cx)
            .mixed_layout_store(scope, witness, cx)
            .ok()?;
        let fresh = self
            .session
            .begin_mixed_saved_review(generation, nonce, store, Some(size))?;
        Some(MixedAuthReview {
            scope,
            generation,
            nonce: fresh,
            size,
            geometry_epoch,
        })
    }

    /// Polling revokes stale prompts even when their pane is now hidden and
    /// no new render occurs. The actual admission still requires a fresh stamp.
    pub(super) fn mixed_auth_lifetime_current(
        &self,
        expected: MixedAuthReview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((_, scope, _)) = self.mixed_current_scope(window, cx) else {
            return false;
        };
        let Some(size) = self
            .grid_bounds
            .get()
            .and_then(|b| grid_size_for(b.size, self.session.frame().display.geometry()))
        else {
            return false;
        };
        let (Some(nonce), Some(geometry_epoch)) = (
            self.session.mixed_saved_review_id(),
            self.geometry_layout_epoch.get(),
        ) else {
            return false;
        };
        self.session.pending_mixed_saved_review()
            && self.session.status().awaits_secret()
            && expected.matches(MixedAuthReview {
                scope,
                generation: self.session.generation(),
                nonce,
                size,
                geometry_epoch,
            })
    }

    pub(super) fn mixed_auth_scope_current(
        &self,
        expected: MixedAuthReview,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.mixed_auth_lifetime_current(expected, window, cx)
            && self
                .mixed_admission(proof, window, cx)
                .is_some_and(|(_, scope, _, size, epoch)| {
                    scope == expected.scope
                        && size == expected.size
                        && epoch == expected.geometry_epoch
                })
    }

    pub(super) fn retry_mixed_ui(
        &mut self,
        expected: MixedAuthReview,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
        inputs: AttemptInputs,
    ) -> bool {
        if !self.mixed_auth_scope_current(expected, proof, window, cx) {
            self.cancel_pending_mixed_ui(cx);
            return false;
        }
        let started = self.mixed_admission(proof, window, cx).and_then(
            |(workspace, scope, witness, size, _)| {
                let store = workspace
                    .read(cx)
                    .mixed_layout_store(scope, witness, cx)
                    .ok()?;
                Some(self.session.admit_mixed_saved(
                    expected.generation,
                    expected.nonce,
                    store,
                    Some(size),
                    inputs,
                ))
            },
        ) == Some(true);
        if !started {
            self.cancel_pending_mixed_ui(cx);
        }
        started
    }

    pub(super) fn mixed_review_panel(&self, cx: &Context<Self>) -> Option<Div> {
        let slot = self.session.mixed_saved_slot()?;
        if !(self.session.status().can_reconnect() || self.session.status().awaits_secret()) {
            return None;
        }
        let p = &slot.row().profile;
        let options = p.advanced_options();
        let encoding = options.map_or("UTF-8", |options| options.encoding().label());
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_1()
                .child(div().text_xs().child(mixed_text(
                    cx,
                    "仅连接当前窗格；另一窗格保持独立，须单独审核。",
                    "Only this pane connects; each peer requires its own review.",
                )))
                .child(div().text_xs().child(format!(
                    "{} · {}@{}",
                    p.label.escape_debug(),
                    p.user.escape_debug(),
                    p.address.escape_debug()
                )))
                .child(div().text_xs().child(format!(
                    "{}: {}",
                    tr(cx, M::AdvancedSshReviewPin),
                    p.host_key
                )))
                .child(div().text_xs().child(format!(
                    "{}: {} · {}: {}",
                    tr(cx, M::AdvancedSshEncoding),
                    encoding,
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
                .children(options.map(|options| {
                    div().text_xs().child(format!(
                        "{}: {} ms · {}: {} ms · {}: {} ms",
                        tr(cx, M::AdvancedSshConnectTimeout),
                        options.connect_timeout().as_millis(),
                        tr(cx, M::AdvancedSshAuthTimeout),
                        options.auth_timeout().as_millis(),
                        tr(cx, M::AdvancedSshKeepalive),
                        options.keepalive_interval().as_millis()
                    ))
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn mixed_actual_measurement_requires_same_scope_render_and_bounds_epoch() {
        let scope = RestoreScope::fixture(1, 2, 3);
        let other = RestoreScope::fixture(1, 2, 4);
        let stamp = LayoutStamp::default();
        let old = stamp.next(Some(scope)).unwrap();
        let fresh = stamp.next(Some(scope)).unwrap();
        assert!(measured_current(
            Some(scope),
            Some((fresh, 9)),
            scope,
            fresh,
            9
        ));
        assert!(!measured_current(
            Some(scope),
            Some((old, 9)),
            scope,
            fresh,
            9
        ));
        assert!(!measured_current(
            Some(scope),
            Some((fresh, 9)),
            scope,
            fresh,
            10
        ));
        assert!(!measured_current(
            Some(other),
            Some((fresh, 9)),
            scope,
            fresh,
            9
        ));
        assert!(!measured_current(None, Some((fresh, 9)), scope, fresh, 9));
        assert!(!measured_current(Some(scope), None, scope, fresh, 9));
    }

    #[::core::prelude::v1::test]
    fn mixed_prompt_review_rejects_stale_nonce_generation_scope_or_canvas() {
        let expected = MixedAuthReview {
            scope: RestoreScope::fixture(1, 2, 3),
            generation: 4,
            nonce: 5,
            size: Viewport::new(80, 24),
            geometry_epoch: 6,
        };
        assert!(expected.matches(expected));
        assert!(!expected.matches(MixedAuthReview {
            generation: 7,
            ..expected
        }));
        assert!(!expected.matches(MixedAuthReview {
            nonce: 8,
            ..expected
        }));
        assert!(!expected.matches(MixedAuthReview {
            geometry_epoch: 9,
            ..expected
        }));
        assert!(!expected.matches(MixedAuthReview {
            size: Viewport::new(79, 24),
            ..expected
        }));
        assert!(!expected.matches(MixedAuthReview {
            scope: RestoreScope::fixture(1, 3, 3),
            ..expected
        }));
    }
}
