use gpui_kit::*;
use session_core::{Input, PaneStatus};
use terminal_runtime::{CellPoint, MouseInput, MouseKind, Viewport};

use super::SshView;
use crate::ssh_selection::{Selection, cell_at};

impl SshView {
    pub(super) fn reset_pointer(&mut self) {
        self.remote_drag = false;
        self.last_motion = None;
        self.wheel_remainder = 0.0;
        self.wheel_local = None;
    }

    fn remote_cell(&self, position: Point<Pixels>) -> Option<CellPoint> {
        cell_at(self.session.frame(), self.grid_bounds.get()?, position)
    }

    fn send_mouse(
        &mut self,
        at: CellPoint,
        kind: MouseKind,
        modifiers: Modifiers,
        local: bool,
    ) -> bool {
        let (cols, rows) = self.session.frame().grid_dimensions();
        self.session.input(Input::Mouse(MouseInput {
            grid: Viewport::new(cols as u16, rows as u16),
            at,
            kind,
            local,
            alt: modifiers.alt,
            control: modifiers.control,
        }))
    }

    pub(super) fn begin_selection(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.geometry_pending() {
            return;
        }
        self.focus.focus(window, cx);
        if self.invalidate_select_all() {
            cx.notify();
        }
        self.last_motion = None;
        if self.ime.borrow().marked(self.ticket()).is_some() {
            return;
        }
        if !event.modifiers.shift
            && self.session.frame().remote_mouse
            && self.session.status() == &PaneStatus::Connected
            && let Some(bounds) = self.grid_bounds.get()
            && let Some(at) = self.remote_cell(event.position)
            && event.position.x - bounds.origin.x
                < px((at.col + 1) as f32 * self.session.frame().display.geometry().width())
            && event.position.y - bounds.origin.y
                < px((at.row + 1) as f32 * self.session.frame().display.geometry().height())
        {
            self.selection = None;
            self.remote_drag = self.send_mouse(at, MouseKind::PrimaryDown, event.modifiers, false);
        } else {
            let frame = self.session.snapshot();
            self.selection = self.grid_bounds.get().and_then(|bounds| {
                cell_at(&frame, bounds, event.position).map(|at| Selection::new(frame, at))
            });
        }
        cx.notify();
    }

    pub(super) fn update_selection(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.geometry_pending() {
            return;
        }
        if let (Some(selection), Some(bounds)) = (self.selection.as_mut(), self.grid_bounds.get())
            && selection.dragging
        {
            if event.pressed_button == Some(MouseButton::Left)
                && let Some(at) = cell_at(&selection.frame, bounds, event.position)
                && at != selection.head
            {
                selection.head = at;
                cx.notify();
            }
            return;
        }

        let hovered = event.pressed_button.is_none()
            && window.is_window_active()
            && self.focus.is_focused(window)
            && !event.modifiers.shift;
        if (self.remote_drag || hovered)
            && self.session.frame().remote_mouse
            && let Some(at) = self.remote_cell(event.position)
            && self.last_motion != Some(at)
        {
            self.last_motion = Some(at);
            self.send_mouse(
                at,
                MouseKind::Move {
                    primary_down: self.remote_drag,
                },
                event.modifiers,
                false,
            );
        }
    }

    pub(super) fn finish_selection(
        &mut self,
        event: &MouseUpEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.geometry_pending() && !self.remote_drag {
            return;
        }
        if std::mem::take(&mut self.remote_drag) {
            if let Some(at) = self.remote_cell(event.position) {
                self.send_mouse(at, MouseKind::PrimaryUp, event.modifiers, false);
            }
            self.last_motion = None;
            cx.notify();
            return;
        }
        let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) else {
            return;
        };
        if let Some(bounds) = self.grid_bounds.get()
            && let Some(at) = cell_at(&selection.frame, bounds, event.position)
        {
            selection.head = at;
        }
        selection.dragging = false;
        if selection.anchor == selection.head {
            self.selection = None;
        }
        cx.notify();
    }

    pub(super) fn wheel(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.geometry_pending() || !window.is_window_active() || !self.focus.is_focused(window) {
            return;
        }
        let Some(at) = self.remote_cell(event.position) else {
            return;
        };
        let local = event.modifiers.shift || !self.session.frame().remote_mouse;
        if local && self.remote_drag {
            return; // 等当前远端按键释放后再进入回看。
        }
        if self.wheel_local.replace(local) != Some(local) {
            self.wheel_remainder = 0.0;
        }
        let line_height = self.session.frame().display.geometry().height();
        let delta = event.delta.pixel_delta(px(line_height));
        // Windows GPUI 把 Shift+竖向滚轮转到 x；本地回看恢复竖直解释。
        let y = if cfg!(windows) && event.modifiers.shift && delta.y == px(0.0) {
            delta.x
        } else {
            delta.y
        };
        let dy = f32::from(y) / line_height / if local { 1.0 } else { 3.0 };
        self.wheel_remainder = (self.wheel_remainder + dy).clamp(-12.0, 12.0);
        let steps = self.wheel_remainder.trunc() as i8;
        if steps != 0 {
            self.wheel_remainder -= f32::from(steps);
            self.selection = None;
            if !local {
                self.invalidate_select_all();
            }
            if self.send_mouse(at, MouseKind::Wheel(steps), event.modifiers, local) {
                cx.stop_propagation();
            }
            cx.notify();
        }
    }
}
