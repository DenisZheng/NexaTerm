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

struct DividerDrag(EntityId, u64);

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
            DividerDrag(owner, epoch),
            self.left.clone().into_any_element(),
            self.right.clone().into_any_element(),
        )
        .on_drag_move::<DividerDrag>(cx.listener(
            move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                let drag = event.drag(cx);
                if drag.0 != owner || drag.1 != this.layout_epoch {
                    return;
                }
                let offset = event.event.position - event.bounds.origin;
                let size = event.bounds.size;
                if let Some(ratio) = layout_drag_ratio(
                    this.stacked,
                    [f32::from(offset.x), f32::from(offset.y)],
                    [f32::from(size.width), f32::from(size.height)],
                ) && ratio != this.ratio
                {
                    this.ratio = ratio;
                    cx.notify();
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
        .id(("ssh-divider", drag.0.as_u64()))
        .flex_none()
        .bg(rgb(TERMINAL_LINE));
    let bounds = div().size_full().flex().overflow_hidden();
    let (first, second, divider, bounds) = if stacked {
        (
            first.w_full().h(relative(ratio)),
            second.w_full(),
            divider.w_full().h(px(6.0)).cursor_row_resize(),
            bounds.flex_col(),
        )
    } else {
        (
            first.h_full().w(relative(ratio)),
            second.h_full(),
            divider.h_full().w(px(6.0)).cursor_col_resize(),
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
    columns: [Entity<SplitView>; 2],
    ratio: f32,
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
        let columns = COLUMN_INDICES.map(|[i, j]| {
            cx.new(|_| {
                let mut column = SplitView::from_panes(panes[i].clone(), panes[j].clone());
                column.stacked = true;
                column
            })
        });
        Self {
            panes,
            columns,
            ratio: 0.5,
        }
    }

    pub(crate) fn panes(&self) -> &[Entity<SshView>; 4] {
        &self.panes
    }
}

impl Render for QuadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.entity_id();
        split_surface(
            false,
            self.ratio,
            DividerDrag(owner, 0),
            self.columns[0].clone().into_any_element(),
            self.columns[1].clone().into_any_element(),
        )
        .on_drag_move::<DividerDrag>(cx.listener(
            move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                let drag = event.drag(cx);
                // 子列各有不同的 EntityId，不会更新根分隔条。
                if drag.0 != owner || drag.1 != 0 {
                    return;
                }
                let offset = event.event.position - event.bounds.origin;
                if let Some(ratio) =
                    drag_ratio(f32::from(offset.x), f32::from(event.bounds.size.width))
                    && ratio != this.ratio
                {
                    this.ratio = ratio;
                    cx.notify();
                }
            },
        ))
    }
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
    fn quad_columns_keep_tauri_row_major_labels() {
        let [left, right] = super::COLUMN_INDICES.map(|indices| indices.map(|i| b"ABCD"[i]));
        assert_eq!((&left, &right), (b"AC", b"BD"));
    }
}
