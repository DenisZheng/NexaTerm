use gpui_kit::*;
use session_core::Target;

use crate::{TERMINAL_LINE, ssh_view::SshView};

pub struct SplitView {
    left: Entity<SshView>,
    right: Entity<SshView>,
    ratio: f32,
}

struct DividerDrag;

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

    pub fn new([left, right]: [Target; 2], window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ime = crate::ssh_view::SharedIme::default();
        Self {
            left: cx.new(|cx| SshView::new(left, "左窗格 · ", true, ime.clone(), window, cx)),
            right: cx.new(|cx| SshView::new(right, "右窗格 · ", false, ime, window, cx)),
            ratio: 0.5,
        }
    }
}

fn drag_ratio(offset: f32, width: f32) -> Option<f32> {
    (width > 0.0).then(|| (offset / width).clamp(0.2, 0.8))
}

impl Render for SplitView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .overflow_hidden()
            .on_drag_move::<DividerDrag>(cx.listener(
                |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                    if let Some(ratio) = drag_ratio(
                        f32::from(event.event.position.x - event.bounds.origin.x),
                        f32::from(event.bounds.size.width),
                    ) && ratio != this.ratio
                    {
                        this.ratio = ratio;
                        cx.notify();
                    }
                },
            ))
            .child(
                div()
                    .h_full()
                    .flex_none()
                    .w(relative(self.ratio))
                    .child(self.left.clone()),
            )
            .child(
                div()
                    .id("ssh-divider")
                    .flex_none()
                    .h_full()
                    .w(px(6.0))
                    .bg(rgb(TERMINAL_LINE))
                    .cursor_col_resize()
                    .on_drag(DividerDrag, |_, _, _, cx| cx.new(|_| DragPreview)),
            )
            .child(
                div()
                    .h_full()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(self.right.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn drag_ratio_keeps_both_panes_visible() {
        assert_eq!(super::drag_ratio(300.0, 600.0), Some(0.5));
        assert_eq!(super::drag_ratio(-10.0, 600.0), Some(0.2));
        assert_eq!(super::drag_ratio(650.0, 600.0), Some(0.8));
        assert_eq!(super::drag_ratio(0.0, 0.0), None);
    }
}
