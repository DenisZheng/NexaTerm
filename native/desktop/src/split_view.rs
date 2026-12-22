use gpui_kit::*;
use session_core::Target;

use crate::{TERMINAL_LINE, ssh_view::SshView};

pub struct SplitView {
    left: Entity<SshView>,
    right: Entity<SshView>,
    ratio: f32,
    stacked: bool,
    layout_epoch: u64,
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

fn quad_fits([width, height]: [f32; 2], [root, left, right]: [f32; 3]) -> bool {
    fits_pair(split_extents(width, root), 220.0)
        && fits_pair(split_extents(height, left), 150.0)
        && fits_pair(split_extents(height, right), 150.0)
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

    pub(crate) fn stacked(&self) -> bool {
        self.stacked
    }

    pub(crate) fn toggle_layout(&mut self, cx: &mut Context<Self>) {
        self.stacked = !self.stacked;
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
        cx.notify();
    }

    pub fn new([left, right]: [Target; 2], window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ime = crate::ssh_view::SharedIme::default();
        let left = cx.new(|cx| SshView::new(left, "窗格 A · ", true, ime.clone(), window, cx));
        let right = cx.new(|cx| SshView::new(right, "窗格 B · ", false, ime, window, cx));
        Self::from_panes(left, right)
    }

    pub(crate) fn from_panes(left: Entity<SshView>, right: Entity<SshView>) -> Self {
        Self {
            left,
            right,
            ratio: 0.5,
            stacked: false,
            layout_epoch: 0,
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
        split_surface(
            self.stacked,
            self.ratio,
            DividerDrag(owner, epoch, 0),
            self.left.clone().into_any_element(),
            self.right.clone().into_any_element(),
        )
        .on_drag_move::<DividerDrag>(cx.listener(
            move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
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
                    if ratio != this.ratio {
                        this.ratio = ratio;
                        cx.notify();
                    }
                }
            },
        ))
    }
}

fn split_surface(
    stacked: bool,
    ratio: f32,
    drag: DividerDrag,
    a: AnyElement,
    b: AnyElement,
) -> Div {
    let first = div().flex_none().min_w(px(0.0)).min_h(px(0.0));
    let second = div().flex_1().min_w(px(0.0)).min_h(px(0.0));
    let divider = div()
        .id((
            ["ssh-divider", "ssh-divider-left", "ssh-divider-right"][drag.2],
            drag.0.as_u64(),
        ))
        .flex_none()
        .bg(rgb(TERMINAL_LINE));
    let bounds = div().size_full().flex().overflow_hidden();
    let (first, second, divider, bounds) = if stacked {
        (
            first.w_full().h(relative(ratio)),
            second.w_full(),
            divider.w_full().h(px(DIVIDER)).cursor_row_resize(),
            bounds.flex_col(),
        )
    } else {
        (
            first.h_full().w(relative(ratio)),
            second.h_full(),
            divider.h_full().w(px(DIVIDER)).cursor_col_resize(),
            bounds,
        )
    };
    bounds
        .child(first.child(a))
        .child(divider.on_drag(drag, |_, _, _, cx| cx.new(|_| DragPreview)))
        .child(second.child(b))
}

pub(crate) struct QuadView {
    panes: [Entity<SshView>; 4],
    ratios: [f32; 3],
}

// 与主线一致的显示顺序：A/B 在上，C/D 在下。
const COLUMN_INDICES: [[usize; 2]; 2] = [[0, 2], [1, 3]];

impl QuadView {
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
            panes,
            ratios: [0.5; 3],
        }
    }

    pub(crate) fn panes(&self) -> &[Entity<SshView>; 4] {
        &self.panes
    }
}

impl Render for QuadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.entity_id();
        let [left, right] = COLUMN_INDICES.map(|[i, j]| {
            let index = if i == 0 { 1 } else { 2 };
            split_surface(
                true,
                self.ratios[index],
                DividerDrag(owner, 0, index),
                self.panes[i].clone().into_any_element(),
                self.panes[j].clone().into_any_element(),
            )
            .into_any_element()
        });
        split_surface(false, self.ratios[0], DividerDrag(owner, 0, 0), left, right)
            .on_drag_move::<DividerDrag>(cx.listener(
                move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                    let drag = event.drag(cx);
                    if drag.0 != owner || drag.1 != 0 || drag.2 >= this.ratios.len() {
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
                        let ratio = quad_drag_ratio(size, this.ratios, index, requested);
                        if ratio != this.ratios[index] {
                            this.ratios[index] = ratio;
                            cx.notify();
                        }
                    }
                },
            ))
    }
}

fn quad_drag_ratio(size: [f32; 2], ratios: [f32; 3], index: usize, requested: f32) -> f32 {
    bounded_ratio(ratios[index], requested, |ratio| {
        let mut candidate = ratios;
        candidate[index] = ratio;
        quad_fits(size, candidate)
    })
}

#[cfg(test)]
mod tests {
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
                let result = quad_drag_ratio(size, equal, i, target);
                assert!((result - bound).abs() < 0.000_03);
                let mut candidate = equal;
                candidate[i] = result;
                assert!(quad_fits(size, candidate));
            }
        }
        assert_eq!(quad_drag_ratio([445.0, 400.0], equal, 0, 0.2), 0.5);
        assert_eq!(quad_drag_ratio([600.0, 305.0], equal, 1, 0.8), 0.5);
        assert_eq!(quad_drag_ratio([f32::NAN, 400.0], equal, 0, 0.6), 0.5);
        let undersized = [0.5, 0.5, 0.75];
        assert_eq!(quad_drag_ratio(size, undersized, 0, 0.55), 0.5);
        assert_eq!(quad_drag_ratio(size, undersized, 1, 0.55), 0.5);
        assert_eq!(quad_drag_ratio(size, undersized, 2, 0.55), 0.55);
        assert_eq!(quad_drag_ratio(size, undersized, 2, 0.7), 0.75);
        let both_undersized = [0.5, 0.75, 0.75];
        assert_eq!(quad_drag_ratio(size, both_undersized, 1, 0.5), 0.75);
        assert_eq!(quad_drag_ratio(size, both_undersized, 2, 0.5), 0.75);
        assert_eq!(
            quad_drag_ratio([600.0, 640.0], both_undersized, 2, 0.5),
            0.5
        );
        assert!(dual_fits([446.0, 150.0], false, 220.0 / 446.0));
        assert!(dual_fits([220.0, 306.0], true, 150.0 / 306.0));
        assert!(!dual_fits([600.0, 149.0], false, 0.5));
        assert!(!dual_fits([219.0, 400.0], true, 0.5));
    }
    #[test]
    fn quad_columns_keep_tauri_row_major_labels() {
        let [left, right] = super::COLUMN_INDICES.map(|indices| indices.map(|i| b"ABCD"[i]));
        assert_eq!((&left, &right), (b"AC", b"BD"));
    }
}
