use std::{cell::Cell, rc::Rc};

use gpui_kit::*;
use session_core::Target;

use crate::{TERMINAL_LINE, ssh_view::SshView};

pub struct SplitView {
    left: Entity<SshView>,
    right: Entity<SshView>,
    ratio: f32,
    stacked: bool,
    layout_epoch: u64,
    divider_focus: FocusHandle,
}

const DIVIDER: f32 = 6.0;

// Second pane gets the remainder after the fixed-width divider.
fn split_extents(extent: f32, ratio: f32) -> [f32; 2] {
    let first = extent * ratio;
    [first, extent - first - DIVIDER]
}

fn fits_pair(extents: [f32; 2], minimum: f32) -> bool {
    extents
        .into_iter()
        .all(|extent| extent.is_finite() && extent >= minimum)
}

fn dual_fits([width, height]: [f32; 2], stacked: bool, ratio: f32) -> bool {
    if stacked {
        width.is_finite() && width >= 220.0 && fits_pair(split_extents(height, ratio), 150.0)
    } else {
        height.is_finite() && height >= 150.0 && fits_pair(split_extents(width, ratio), 220.0)
    }
}

fn quad_fits([width, height]: [f32; 2], [root, left, right]: [f32; 3], columns: [bool; 2]) -> bool {
    fits_pair(split_extents(width, root), 220.0)
        && height.is_finite()
        && height >= 150.0
        && [(left, columns[0]), (right, columns[1])]
            .into_iter()
            .all(|(ratio, split)| !split || fits_pair(split_extents(height, ratio), 150.0))
}

fn bounded_ratio(current: f32, requested: f32, fits: impl Fn(f32) -> bool) -> f32 {
    if fits(requested) {
        return requested;
    }
    if !fits(current) {
        return current;
    }
    let mut valid = current;
    let mut invalid = requested;
    for _ in 0..14 {
        let middle = (valid + invalid) * 0.5;
        if fits(middle) {
            valid = middle;
        } else {
            invalid = middle;
        }
    }
    valid
}

/// Apply an actual layout ratio only after retiring the prior scope.
/// Unchanged clamp/paint cannot itself invalidate authority.
fn apply_ratio(current: &mut f32, ratio: f32, before_change: impl FnOnce()) -> bool {
    if *current == ratio {
        return false;
    }
    before_change();
    *current = ratio;
    true
}

struct DividerDrag(EntityId, u64, usize);

struct DragPreview;
impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl SplitView {
    pub(crate) fn panes(&self) -> [Entity<SshView>; 2] {
        [self.left.clone(), self.right.clone()]
    }

    pub(crate) fn equalize(&mut self, window: &Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        self.ratio = 0.5;
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        cx.notify();
    }

    pub(crate) fn divider_is_focused(&self, window: &Window) -> bool {
        self.divider_focus.is_focused(window)
    }

    pub(crate) fn snapshot_ratio(&self) -> f32 {
        self.ratio
    }

    pub(crate) fn stacked(&self) -> bool {
        self.stacked
    }

    pub(crate) fn toggle_layout(&mut self, window: &Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        self.stacked = !self.stacked;
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        cx.notify();
    }

    pub fn new([left, right]: [Target; 2], window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ime = crate::ssh_view::SharedIme::default();
        let left = cx.new(|cx| SshView::new(left, "窗格 A · ", true, ime.clone(), window, cx));
        let right = cx.new(|cx| SshView::new(right, "窗格 B · ", false, ime, window, cx));
        Self::from_panes(left, right, cx)
    }

    pub(crate) fn from_panes(
        left: Entity<SshView>,
        right: Entity<SshView>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_layout([left, right], false, 0.5, cx)
    }

    pub(crate) fn with_layout(
        [left, right]: [Entity<SshView>; 2],
        stacked: bool,
        ratio: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            left,
            right,
            ratio,
            stacked,
            layout_epoch: 0,
            divider_focus: cx.focus_handle().tab_stop(true),
        }
    }
}

fn drag_ratio(offset: f32, extent: f32) -> Option<f32> {
    (offset.is_finite() && extent.is_finite() && extent > 0.0)
        .then(|| (offset / extent).clamp(0.2, 0.8))
}

fn layout_drag_ratio(stacked: bool, offset: [f32; 2], size: [f32; 2]) -> Option<f32> {
    let axis = usize::from(stacked);
    drag_ratio(offset[axis], size[axis])
}

impl Render for SplitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.entity_id();
        let epoch = self.layout_epoch;
        let size = SurfaceSize::default();
        let size_for_keys = size.clone();
        let divider = render_divider(
            self.stacked,
            DividerDrag(owner, epoch, 0),
            self.divider_focus.clone(),
            cx.listener(move |this, action, window, cx| {
                if this.layout_epoch != epoch {
                    return;
                }
                match action {
                    DividerAction::Reset => this.equalize(window, cx),
                    DividerAction::Step(delta) => {
                        if let Some(size) = size_for_keys.get() {
                            let requested = keyboard_ratio(this.ratio, *delta);
                            let ratio = bounded_ratio(this.ratio, requested, |r| {
                                dual_fits(size, this.stacked, r)
                            });
                            if apply_ratio(&mut this.ratio, ratio, || {
                                window.invalidate_interaction_scope()
                            }) {
                                cx.notify();
                            }
                        }
                    }
                }
            }),
        );
        split_surface(
            self.stacked,
            self.ratio,
            divider,
            self.left.clone().into_any_element(),
            self.right.clone().into_any_element(),
        )
        .child(measure_surface(size))
        .on_drag_move::<DividerDrag>(cx.listener(
            move |this, event: &DragMoveEvent<DividerDrag>, window, cx| {
                let drag = event.drag(cx);
                if drag.0 != owner || drag.1 != this.layout_epoch || drag.2 != 0 {
                    return;
                }
                let offset = event.event.position - event.bounds.origin;
                let size = [
                    f32::from(event.bounds.size.width),
                    f32::from(event.bounds.size.height),
                ];
                if let Some(requested) = layout_drag_ratio(
                    this.stacked,
                    [f32::from(offset.x), f32::from(offset.y)],
                    size,
                ) {
                    let ratio =
                        bounded_ratio(this.ratio, requested, |r| dual_fits(size, this.stacked, r));
                    if apply_ratio(&mut this.ratio, ratio, || {
                        window.invalidate_interaction_scope()
                    }) {
                        cx.notify();
                    }
                }
            },
        ))
    }
}

type SurfaceSize = Rc<Cell<Option<[f32; 2]>>>;

fn measure_surface(size: SurfaceSize) -> impl IntoElement {
    canvas(
        move |bounds, _, _| size.set(Some([bounds.size.width.into(), bounds.size.height.into()])),
        |_, (), _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

enum DividerAction {
    Reset,
    Step(f32),
}

fn keyboard_ratio(current: f32, delta: f32) -> f32 {
    (current + delta).clamp(0.2, 0.8)
}

fn arrow_delta(stacked: bool, key: &str) -> Option<f32> {
    match (stacked, key) {
        (false, "left") | (true, "up") => Some(-0.05),
        (false, "right") | (true, "down") => Some(0.05),
        _ => None,
    }
}

fn render_divider(
    stacked: bool,
    drag: DividerDrag,
    focus: FocusHandle,
    action: impl Fn(&DividerAction, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let action = Rc::new(action);
    let step = action.clone();
    let divider = div()
        // A pending press belongs to its rendered layout, just like a started drag.
        .id(format!(
            "ssh-divider-{}-{}-{}",
            drag.0.as_u64(),
            drag.1,
            drag.2
        ))
        .track_focus(&focus)
        .focus(|style| style.bg(rgb(0x388bfd)))
        .flex_none()
        .bg(rgb(TERMINAL_LINE))
        .on_key_down(move |event, window, cx| {
            let key = &event.keystroke;
            let mods = key.modifiers;
            if focus.is_focused(window)
                && !mods.control
                && !mods.alt
                && !mods.shift
                && !mods.platform
                && let Some(delta) = arrow_delta(stacked, key.key.as_str())
            {
                cx.stop_propagation();
                step(&DividerAction::Step(delta), window, cx);
            }
        })
        .on_click(move |event, window, cx| {
            if event.click_count() == 2 {
                action(&DividerAction::Reset, window, cx);
            }
        });
    let divider = if stacked {
        divider.w_full().h(px(DIVIDER)).cursor_row_resize()
    } else {
        divider.h_full().w(px(DIVIDER)).cursor_col_resize()
    };
    divider
        .on_drag(drag, |_, _, _, cx| cx.new(|_| DragPreview))
        .into_any_element()
}

fn split_surface(
    stacked: bool,
    ratio: f32,
    divider: AnyElement,
    a: AnyElement,
    b: AnyElement,
) -> Div {
    let first = div().flex_none().min_w(px(0.0)).min_h(px(0.0));
    let second = div().flex_1().min_w(px(0.0)).min_h(px(0.0));
    let bounds = div().relative().size_full().flex().overflow_hidden();
    let (first, second, bounds) = if stacked {
        (
            first.w_full().h(relative(ratio)),
            second.w_full(),
            bounds.flex_col(),
        )
    } else {
        (first.h_full().w(relative(ratio)), second.h_full(), bounds)
    };
    bounds
        .child(first.child(a))
        .child(divider)
        .child(second.child(b))
}

pub(crate) struct QuadView {
    panes: [Option<Entity<SshView>>; 4],
    ratios: [f32; 3],
    layout_epoch: u64,
    divider_focus: [FocusHandle; 3],
}

// 与主线一致的显示顺序：A/B 在上，C/D 在下。
const COLUMN_INDICES: [[usize; 2]; 2] = [[0, 2], [1, 3]];

impl QuadView {
    pub(crate) fn snapshot_layout(&self) -> ([Option<EntityId>; 4], [f32; 3]) {
        (
            self.panes
                .each_ref()
                .map(|p| p.as_ref().map(Entity::entity_id)),
            self.ratios,
        )
    }

    pub(crate) fn from_parked_slots(
        panes: [Option<Entity<SshView>>; 4],
        ratios: [f32; 3],
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            panes,
            ratios,
            layout_epoch: 0,
            divider_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
        }
    }

    pub(crate) fn new(targets: [Target; 4], window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ime = crate::ssh_view::SharedIme::default();
        let [a, b, c, d] = targets;
        let panes = [
            cx.new(|cx| SshView::new(a, "窗格 A · ", true, ime.clone(), window, cx)),
            cx.new(|cx| SshView::new(b, "窗格 B · ", false, ime.clone(), window, cx)),
            cx.new(|cx| SshView::new(c, "窗格 C · ", false, ime.clone(), window, cx)),
            cx.new(|cx| SshView::new(d, "窗格 D · ", false, ime, window, cx)),
        ];
        Self {
            panes: panes.map(Some),
            ratios: [0.5; 3],
            layout_epoch: 0,
            divider_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
        }
    }

    pub(crate) fn equalize(&mut self, window: &Window, cx: &mut Context<Self>) {
        window.invalidate_interaction_scope();
        self.ratios.fill(0.5);
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        cx.notify();
    }

    pub(crate) fn panes(&self) -> impl Iterator<Item = &Entity<SshView>> {
        self.panes.iter().flatten()
    }

    pub(crate) fn prune(
        &mut self,
        slot: usize,
        owner: EntityId,
        active: EntityId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(EntityId, bool)> {
        let plan = quad_prune_plan(
            self.panes
                .each_ref()
                .map(|pane| pane.as_ref().map(Entity::entity_id)),
            owner,
            active,
        )?;
        let (planned_slot, next) = plan;
        if planned_slot != slot {
            return None;
        }
        let focused_removed_divider = self.divider_focus[1 + slot % 2].is_focused(window);
        window.invalidate_interaction_scope();
        self.panes[slot] = None;
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        cx.notify();
        Some((next, focused_removed_divider))
    }

    pub(crate) fn promotion(&self, owner: EntityId, window: &Window) -> Option<QuadPromotion> {
        let removed = self
            .panes
            .iter()
            .position(|pane| pane.as_ref().is_some_and(|pane| pane.entity_id() == owner))?;
        let (slots, stacked, ratio) = quad_promotion_plan(
            self.panes.each_ref().map(Option::is_some),
            removed,
            self.ratios,
        )?;
        let [first, second] = slots;
        Some(QuadPromotion {
            panes: [self.panes[first].clone()?, self.panes[second].clone()?],
            slots,
            stacked,
            ratio,
            divider_focused: self
                .divider_focus
                .iter()
                .any(|focus| focus.is_focused(window)),
        })
    }

    fn split_columns(&self) -> [bool; 2] {
        COLUMN_INDICES.map(|[a, b]| self.panes[a].is_some() && self.panes[b].is_some())
    }
}

pub(crate) struct QuadPromotion {
    pub(crate) panes: [Entity<SshView>; 2],
    pub(crate) slots: [usize; 2],
    pub(crate) stacked: bool,
    pub(crate) ratio: f32,
    pub(crate) divider_focused: bool,
}

fn quad_promotion_plan(
    live: [bool; 4],
    departing: usize,
    ratios: [f32; 3],
) -> Option<([usize; 2], bool, f32)> {
    if live.into_iter().filter(|present| *present).count() != 3
        || !live.get(departing).copied().unwrap_or(false)
    {
        return None;
    }
    // Left to right by column, top to bottom within a column.
    let mut survivors = COLUMN_INDICES
        .into_iter()
        .flatten()
        .filter(|slot| *slot != departing && live[*slot]);
    let slots = [survivors.next()?, survivors.next()?];
    let same_column = slots[0] % 2 == slots[1] % 2;
    let divider = if same_column { 1 + slots[0] % 2 } else { 0 };
    Some((slots, same_column, ratios[divider]))
}

// The first reduction needs a different plan from promoting a two-pane branch. Keep the opposite branch and
// stable slot labels. The first survivor at the top is the left column's leaf.
fn quad_prune_plan<T: Copy + Eq>(panes: [Option<T>; 4], owner: T, active: T) -> Option<(usize, T)> {
    let [Some(a), Some(b), Some(c), Some(d)] = panes else {
        return None;
    };
    let current = [a, b, c, d];
    let index = current.iter().position(|member| *member == owner)?;
    let next = if active != owner && current.contains(&active) {
        active
    } else if index == 0 {
        c
    } else {
        a
    };
    Some((index, next))
}

impl Render for QuadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.entity_id();
        let epoch = self.layout_epoch;
        let size = SurfaceSize::default();
        let divider = |index: usize| {
            let size = size.clone();
            render_divider(
                index != 0,
                DividerDrag(owner, epoch, index),
                self.divider_focus[index].clone(),
                cx.listener(move |this, action, window, cx| {
                    if this.layout_epoch != epoch
                        || (index != 0 && !this.split_columns()[index - 1])
                    {
                        return;
                    }
                    match action {
                        DividerAction::Reset => {
                            window.invalidate_interaction_scope();
                            this.ratios[index] = 0.5;
                            this.layout_epoch = this.layout_epoch.wrapping_add(1);
                            cx.notify();
                        }
                        DividerAction::Step(delta) => {
                            if let Some(size) = size.get() {
                                let requested = keyboard_ratio(this.ratios[index], *delta);
                                let ratio = quad_drag_ratio(
                                    size,
                                    this.ratios,
                                    index,
                                    requested,
                                    this.split_columns(),
                                );
                                if apply_ratio(&mut this.ratios[index], ratio, || {
                                    window.invalidate_interaction_scope()
                                }) {
                                    cx.notify();
                                }
                            }
                        }
                    }
                }),
            )
        };
        let [left, right] = COLUMN_INDICES.map(|[i, j]| {
            let index = if i == 0 { 1 } else { 2 };
            match (&self.panes[i], &self.panes[j]) {
                (Some(top), Some(bottom)) => split_surface(
                    true,
                    self.ratios[index],
                    divider(index),
                    top.clone().into_any_element(),
                    bottom.clone().into_any_element(),
                )
                .into_any_element(),
                (Some(pane), None) | (None, Some(pane)) => pane.clone().into_any_element(),
                (None, None) => unreachable!("a three-pane layout never removes an entire column"),
            }
        });
        split_surface(false, self.ratios[0], divider(0), left, right)
            .child(measure_surface(size))
            .on_drag_move::<DividerDrag>(cx.listener(
                move |this, event: &DragMoveEvent<DividerDrag>, window, cx| {
                    let drag = event.drag(cx);
                    if drag.0 != owner
                        || drag.1 != this.layout_epoch
                        || drag.2 >= this.ratios.len()
                        || (drag.2 != 0 && !this.split_columns()[drag.2 - 1])
                    {
                        return;
                    }
                    let index = drag.2;
                    let offset = event.event.position - event.bounds.origin;
                    let size = [
                        f32::from(event.bounds.size.width),
                        f32::from(event.bounds.size.height),
                    ];
                    if let Some(requested) = layout_drag_ratio(
                        index != 0,
                        [f32::from(offset.x), f32::from(offset.y)],
                        size,
                    ) {
                        let ratio = quad_drag_ratio(
                            size,
                            this.ratios,
                            index,
                            requested,
                            this.split_columns(),
                        );
                        if apply_ratio(&mut this.ratios[index], ratio, || {
                            window.invalidate_interaction_scope()
                        }) {
                            cx.notify();
                        }
                    }
                },
            ))
    }
}

fn quad_drag_ratio(
    size: [f32; 2],
    ratios: [f32; 3],
    index: usize,
    requested: f32,
    columns: [bool; 2],
) -> f32 {
    bounded_ratio(ratios[index], requested, |ratio| {
        let mut candidate = ratios;
        candidate[index] = ratio;
        quad_fits(size, candidate, columns)
    })
}

#[cfg(test)]
mod tests {
    fn full_quad_drag_ratio(size: [f32; 2], ratios: [f32; 3], index: usize, requested: f32) -> f32 {
        super::quad_drag_ratio(size, ratios, index, requested, [true; 2])
    }

    fn full_quad_fits(size: [f32; 2], ratios: [f32; 3]) -> bool {
        super::quad_fits(size, ratios, [true; 2])
    }

    #[test]
    fn three_panes_promote_the_correct_surviving_axis_and_ratio() {
        use super::quad_promotion_plan as plan;
        let ratios = [0.43, 0.37, 0.62];
        let after_a = [false, true, true, true];
        assert_eq!(plan(after_a, 2, ratios), Some(([1, 3], true, 0.62)));
        assert_eq!(plan(after_a, 1, ratios), Some(([2, 3], false, 0.43)));
        assert_eq!(plan(after_a, 3, ratios), Some(([2, 1], false, 0.43)));
        let after_b = [true, false, true, true];
        assert_eq!(plan(after_b, 3, ratios), Some(([0, 2], true, 0.37)));
        assert_eq!(plan(after_a, 0, ratios), None);
        assert_eq!(plan(after_a, 4, ratios), None);
        assert_eq!(plan([true; 4], 0, ratios), None);
    }

    #[test]
    fn quad_prune_retains_focus_or_selects_first_visible_leaf() {
        use super::quad_prune_plan;
        let panes = [Some(10), Some(20), Some(30), Some(40)];
        assert_eq!(quad_prune_plan(panes, 10, 40), Some((0, 40)));
        assert_eq!(quad_prune_plan(panes, 10, 10), Some((0, 30)));
        assert_eq!(quad_prune_plan(panes, 20, 20), Some((1, 10)));
        assert_eq!(quad_prune_plan(panes, 30, 30), Some((2, 10)));
        assert_eq!(quad_prune_plan(panes, 40, 40), Some((3, 10)));
        assert_eq!(quad_prune_plan(panes, 99, 10), None);
        assert_eq!(
            quad_prune_plan([None, Some(20), Some(30), Some(40)], 20, 30),
            None
        );
        let ratios = [0.5, 0.8, 0.5];
        assert!(!super::quad_fits([600.0, 400.0], ratios, [true, true]));
        assert!(super::quad_fits([600.0, 400.0], ratios, [false, true]));
        assert_eq!(
            super::quad_drag_ratio([600.0, 400.0], ratios, 2, 0.55, [false, true]),
            0.55
        );
    }

    #[::core::prelude::v1::test]
    fn actual_layout_ratio_aba_revokes_twice_but_unchanged_does_not() {
        use super::apply_ratio;
        use std::cell::Cell;
        let mut ratio = 0.5;
        let epoch = Cell::new(1u64);
        let revoke = || epoch.set(epoch.get() + 1);
        assert!(!apply_ratio(&mut ratio, 0.5, revoke));
        assert_eq!(epoch.get(), 1);
        assert!(apply_ratio(&mut ratio, 0.7, revoke));
        assert_eq!((ratio, epoch.get()), (0.7, 2));
        assert!(apply_ratio(&mut ratio, 0.5, revoke));
        assert_eq!((ratio, epoch.get()), (0.5, 3));
        assert!(!apply_ratio(&mut ratio, 0.5, revoke));
        assert_eq!(epoch.get(), 3);
    }

    #[test]
    fn drag_axis_follows_layout_only() {
        let offset = [160.0, 360.0];
        let size = [640.0, 480.0];
        assert_eq!(super::layout_drag_ratio(false, offset, size), Some(0.25));
        assert_eq!(super::layout_drag_ratio(true, offset, size), Some(0.75));
        assert_eq!(super::layout_drag_ratio(true, offset, [640.0, 0.0]), None);
    }

    #[test]
    fn drag_ratio_keeps_both_panes_visible() {
        assert_eq!(super::drag_ratio(300.0, 600.0), Some(0.5));
        assert_eq!(super::drag_ratio(-10.0, 600.0), Some(0.2));
        assert_eq!(super::drag_ratio(650.0, 600.0), Some(0.8));
        assert_eq!(super::drag_ratio(0.0, 0.0), None);
    }
    #[test]
    fn split_drag_clamps_all_leaf_frames_and_recovers_after_resize() {
        use super::*;
        let size = [600.0, 400.0];
        let equal = [0.5; 3];
        let limits = [(0.366_667, 0.623_333), (0.375, 0.61), (0.375, 0.61)];
        for (i, (min, max)) in limits.into_iter().enumerate() {
            for (target, bound) in [(0.2, min), (0.8, max)] {
                let result = full_quad_drag_ratio(size, equal, i, target);
                assert!((result - bound).abs() < 0.000_03);
                let mut candidate = equal;
                candidate[i] = result;
                assert!(full_quad_fits(size, candidate));
            }
        }
        assert_eq!(full_quad_drag_ratio([445.0, 400.0], equal, 0, 0.2), 0.5);
        assert_eq!(full_quad_drag_ratio([600.0, 305.0], equal, 1, 0.8), 0.5);
        assert_eq!(full_quad_drag_ratio([f32::NAN, 400.0], equal, 0, 0.6), 0.5);
        let undersized = [0.5, 0.5, 0.75];
        assert_eq!(full_quad_drag_ratio(size, undersized, 0, 0.55), 0.5);
        assert_eq!(full_quad_drag_ratio(size, undersized, 1, 0.55), 0.5);
        assert_eq!(full_quad_drag_ratio(size, undersized, 2, 0.55), 0.55);
        assert_eq!(full_quad_drag_ratio(size, undersized, 2, 0.7), 0.75);
        let both_undersized = [0.5, 0.75, 0.75];
        assert_eq!(full_quad_drag_ratio(size, both_undersized, 1, 0.5), 0.75);
        assert_eq!(full_quad_drag_ratio(size, both_undersized, 2, 0.5), 0.75);
        assert_eq!(
            full_quad_drag_ratio([600.0, 640.0], both_undersized, 2, 0.5),
            0.5
        );
        assert!(dual_fits([446.0, 150.0], false, 220.0 / 446.0));
        assert!(dual_fits([220.0, 306.0], true, 150.0 / 306.0));
        assert!(!dual_fits([600.0, 149.0], false, 0.5));
        assert!(!dual_fits([219.0, 400.0], true, 0.5));
    }
    #[test]
    fn divider_keys_follow_the_axis_and_share_minimum_limits() {
        use super::*;
        assert_eq!(arrow_delta(false, "left"), Some(-0.05));
        assert_eq!(arrow_delta(false, "right"), Some(0.05));
        assert_eq!(arrow_delta(false, "up"), None);
        assert_eq!(arrow_delta(true, "left"), None);
        assert_eq!(arrow_delta(true, "up"), Some(-0.05));
        assert_eq!(arrow_delta(true, "down"), Some(0.05));
        assert_eq!(keyboard_ratio(0.79, 0.05), 0.8);
        let current = [0.5, 0.49, 0.49];
        let size = [600.0, 309.0];
        let ratio = full_quad_drag_ratio(size, current, 1, keyboard_ratio(current[1], 0.05));
        assert!(ratio > 0.49 && ratio < 0.5);
        assert!(full_quad_fits(size, [current[0], ratio, current[2]]));
        assert!(!full_quad_fits(size, [current[0], 0.5, current[2]]));
    }
    #[test]
    fn quad_columns_keep_tauri_row_major_labels() {
        let [left, right] = super::COLUMN_INDICES.map(|indices| indices.map(|i| b"ABCD"[i]));
        assert_eq!((&left, &right), (b"AC", b"BD"));
    }
}
