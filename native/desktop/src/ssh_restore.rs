//! Bound, one-shot parked-pane admission. Render alone cannot make a
//! connection. A stale view, different active pane or catalog edit refuses.
use super::*;
use crate::workspace::{RestoreScope, Workspace};
use gpui_kit::component::WindowExt;
use session_core::batch_launch::{BatchLaunch, Decision};

#[derive(Clone, Default)]
pub(crate) struct RestoreLane(Rc<RefCell<Option<BatchLaunch>>>);

impl RestoreLane {
    pub(crate) fn busy(&self) -> bool {
        self.0.borrow().as_ref().is_some_and(|gate| {
            let s = gate.snapshot();
            matches!(s.decision, Decision::Pending)
                || matches!(s.decision, Decision::Cancel) && s.workers != 0
        })
    }

    fn claim(&self) -> Option<BatchLaunch> {
        if self.busy() {
            return None;
        }
        let gate = BatchLaunch::new();
        *self.0.borrow_mut() = Some(gate.clone());
        Some(gate)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct RestoreProof {
    scope: RestoreScope,
    render: u64,
}

#[derive(Default)]
pub(super) struct LayoutStamp {
    epoch: Cell<u64>,
    measured: Cell<Option<(RestoreProof, Viewport)>>,
}

impl LayoutStamp {
    pub(super) fn next(&self, scope: Option<RestoreScope>) -> Option<RestoreProof> {
        self.measured.set(None);
        let epoch = self.epoch.get().checked_add(1)?;
        self.epoch.set(epoch);
        scope.map(|scope| RestoreProof {
            scope,
            render: epoch,
        })
    }

    pub(super) fn measure(&self, proof: RestoreProof, size: Size<Pixels>, geometry: CellGeometry) {
        if self.epoch.get() == proof.render {
            self.measured
                .set(grid_size_for(size, geometry).map(|viewport| (proof, viewport)));
        }
    }

    pub(super) fn viewport(&self, proof: RestoreProof) -> Option<Viewport> {
        self.measured
            .get()
            .filter(|(actual, _)| *actual == proof && self.epoch.get() == proof.render)
            .map(|(_, viewport)| viewport)
    }
}

pub(crate) struct RestoreLink {
    workspace: WeakEntity<Workspace>,
    window: WindowId,
    lane: RestoreLane,
    gate: Option<BatchLaunch>,
    stamp: Rc<LayoutStamp>,
}

impl RestoreLink {
    pub(crate) fn new(
        workspace: WeakEntity<Workspace>,
        lane: RestoreLane,
        window: &Window,
    ) -> Self {
        Self {
            workspace,
            window: window.window_handle().window_id(),
            lane,
            gate: None,
            stamp: Rc::default(),
        }
    }
}

impl SshView {
    pub(super) fn restore_render(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<RestoreProof> {
        let link = self.restore.as_ref()?;
        let scope =
            if window.is_window_active() && window.window_handle().window_id() == link.window {
                link.workspace
                    .upgrade()
                    .and_then(|owner| owner.read(cx).restored_scope(cx.entity_id()))
            } else {
                None
            };
        link.stamp.next(scope)
    }

    pub(super) fn restore_canvas(
        &self,
        proof: Option<RestoreProof>,
    ) -> Option<(Rc<LayoutStamp>, RestoreProof)> {
        Some((self.restore.as_ref()?.stamp.clone(), proof?))
    }

    pub(super) fn verified_restore_viewport(
        &self,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Viewport> {
        let proof = proof?;
        let link = self.restore.as_ref()?;
        if !window.is_window_active()
            || window.window_handle().window_id() != link.window
            || window.has_active_dialog(cx)
            || cx.has_active_drag()
            || !link
                .workspace
                .upgrade()?
                .read(cx)
                .verify_restored_scope(proof.scope, self.saved_origin.as_ref()?)
        {
            return None;
        }
        link.stamp.viewport(proof)
    }

    pub(super) fn start_restored(
        &mut self,
        generation: u64,
        proof: Option<RestoreProof>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session.generation() != generation || !self.session.status().can_reconnect() {
            return;
        }
        let Some(viewport) = self.verified_restore_viewport(proof, window, cx) else {
            self.notice = Some("窗格或连接配置已变化，请重新选择并核对。");
            cx.notify();
            return;
        };
        let Some(gate) = self.restore.as_ref().and_then(|link| link.lane.claim()) else {
            self.notice = Some("另一个恢复窗格尚在连接或等待认证。");
            cx.notify();
            return;
        };
        if self
            .session
            .admit_restored(generation, gate.clone(), Some(viewport))
        {
            self.restore.as_mut().unwrap().gate = Some(gate);
            self.selection = None;
            self.notice = None;
            self.reset_pointer();
            self.focus.focus(window, cx);
            self.start_polling(window, cx);
        } else {
            gate.cancel_pending();
        }
        cx.notify();
    }

    pub(super) fn restored_retry_gate(&self) -> Option<BatchLaunch> {
        self.restore.as_ref()?.gate.clone()
    }

    pub(super) fn finish_restore_attempt(&self) {
        if let Some(gate) = self.restore.as_ref().and_then(|link| link.gate.as_ref()) {
            gate.cancel_pending();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn layout_stamp_requires_same_current_render_and_nonempty_measured_grid() {
        let stamp = LayoutStamp::default();
        let a = RestoreScope::fixture(1, 11, 0);
        let b = RestoreScope::fixture(2, 22, 1);
        let size = Size::new(px(800.), px(400.));
        let invalid = Size::new(px(0.), px(0.));
        let first = stamp.next(Some(a)).unwrap();
        assert!(stamp.viewport(first).is_none());
        stamp.measure(
            first,
            invalid,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(first).is_none());
        stamp.measure(
            first,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(first).is_some());
        assert!(stamp.next(None).is_none());
        stamp.measure(
            first,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(first).is_none());
        let second = stamp.next(Some(b)).unwrap();
        stamp.measure(
            first,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(second).is_none());
        stamp.measure(
            second,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(second).is_some());
        let returned = stamp.next(Some(RestoreScope::fixture(1, 11, 2))).unwrap();
        stamp.measure(
            first,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        stamp.measure(
            second,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(returned).is_none());
        stamp.measure(
            returned,
            size,
            terminal_runtime::display::process_display().geometry(),
        );
        assert!(stamp.viewport(returned).is_some());
        assert!(stamp.viewport(first).is_none());
    }

    #[::core::prelude::v1::test]
    fn layout_stamp_uses_exact_frame_geometry_not_previous_measurement() {
        let stamp = LayoutStamp::default();
        let a = RestoreScope::fixture(1, 11, 0);
        let first = stamp.next(Some(a)).unwrap();
        let measured = CellGeometry::new(7.5, 18.25).unwrap();
        let bounds = Size::new(px(150.), px(73.));
        stamp.measure(first, bounds, measured);
        assert_eq!(stamp.viewport(first), Some(Viewport::new(20, 4)));
        let second = stamp.next(Some(a)).unwrap();
        let nominal = CellGeometry::new(10.0, 25.0).unwrap();
        stamp.measure(first, bounds, measured);
        assert!(stamp.viewport(second).is_none());
        stamp.measure(second, bounds, nominal);
        assert_eq!(stamp.viewport(second), Some(Viewport::new(15, 2)));
    }

    #[::core::prelude::v1::test]
    fn restore_lane_shares_pending_gate_without_reusing_cancelled_attempt() {
        let lane = RestoreLane::default();
        let other = lane.clone();
        let first = lane.claim().unwrap();
        assert!(other.busy());
        assert!(other.claim().is_none());
        assert!(first.cancel_pending());
        assert!(!other.busy());
        let second = other.claim().unwrap();
        assert!(!first.same(&second));
        assert!(lane.busy());
        assert!(first.cancel_pending());
        assert!(lane.busy());
        assert!(second.cancel_pending());
        assert!(!lane.busy());
    }
}
