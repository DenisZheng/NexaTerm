use alacritty_terminal::{grid::Scroll, term::TermMode};

use crate::{CellPoint, Terminal, Viewport};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseKind {
    PrimaryDown,
    PrimaryUp,
    Move { primary_down: bool },
    Wheel(i8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MouseInput {
    pub at: CellPoint,
    pub grid: Viewport,
    pub kind: MouseKind,
    pub local: bool,
    pub alt: bool,
    pub control: bool,
}

#[derive(Default)]
pub struct MouseOutcome {
    pub bytes: Vec<u8>,
    pub redraw: bool,
}

pub(super) fn reporting(mode: TermMode, offset: usize) -> bool {
    offset == 0 && mode.contains(TermMode::SGR_MOUSE) && mode.intersects(TermMode::MOUSE_MODE)
}

impl Terminal {
    pub fn follow_output(&mut self) -> bool {
        if self.term.grid().display_offset() == 0 {
            return false;
        }
        self.term.scroll_display(Scroll::Bottom);
        true
    }

    pub fn mouse(&mut self, event: MouseInput) -> MouseOutcome {
        let offset = self.term.grid().display_offset();
        let mode = *self.term.mode();
        // Shift 选择本地路径。回看时的坐标不属于远端实时网格。
        let active = reporting(mode, offset) && !event.local;
        if let MouseKind::Wheel(delta) = event.kind
            && event.local
        {
            self.term
                .scroll_display(Scroll::Delta(i32::from(delta.clamp(-12, 12))));
            return MouseOutcome {
                redraw: self.term.grid().display_offset() != offset,
                ..Default::default()
            };
        }
        if !active {
            if event.kind == MouseKind::PrimaryUp {
                self.mouse_pressed = None;
            }
            return MouseOutcome::default();
        }
        let valid = event.grid == self.viewport
            && event.at.row < usize::from(self.viewport.rows())
            && event.at.col < usize::from(self.viewport.columns());
        // 只有实际发过按下才发释放，且释放落到同一连接。若布局已变化，使用最近
        // 一次有效远端位置（裁到当前网格），避免让远端应用保留按下状态。
        let at = if event.kind == MouseKind::PrimaryUp {
            let Some(last) = self.mouse_pressed.take() else {
                return MouseOutcome::default();
            };
            if valid {
                event.at
            } else {
                CellPoint {
                    row: last.row.min(usize::from(self.viewport.rows()) - 1),
                    col: last.col.min(usize::from(self.viewport.columns()) - 1),
                }
            }
        } else if valid {
            event.at
        } else {
            return MouseOutcome::default();
        };
        if event.kind == MouseKind::PrimaryDown {
            self.mouse_pressed = Some(at);
        }
        if event.kind == (MouseKind::Move { primary_down: true }) {
            if self.mouse_pressed.is_none() {
                return MouseOutcome::default();
            }
            self.mouse_pressed = Some(at);
        }
        let (code, count, suffix) = match event.kind {
            MouseKind::PrimaryDown => (0, 1, 'M'),
            MouseKind::PrimaryUp => (0, 1, 'm'),
            MouseKind::Move { primary_down }
                if mode.contains(TermMode::MOUSE_MOTION)
                    || (primary_down && mode.contains(TermMode::MOUSE_DRAG)) =>
            {
                (if primary_down { 32 } else { 35 }, 1, 'M')
            }
            MouseKind::Wheel(delta) => (
                if delta > 0 { 64 } else { 65 },
                delta.clamp(-12, 12).unsigned_abs(),
                'M',
            ),
            _ => return MouseOutcome::default(),
        };
        let modifiers = u8::from(event.alt) * 8 + u8::from(event.control) * 16;
        let one = format!(
            "\x1b[<{};{};{}{suffix}",
            code + modifiers,
            at.col + 1,
            at.row + 1
        );
        MouseOutcome {
            bytes: one.repeat(usize::from(count)).into_bytes(),
            redraw: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Frame, Viewport};

    fn event(kind: MouseKind) -> MouseInput {
        MouseInput {
            at: CellPoint { row: 1, col: 2 },
            grid: Viewport::new(10, 3),
            kind,
            local: false,
            alt: false,
            control: false,
        }
    }

    fn visible(frame: &Frame, text: &str) -> bool {
        frame
            .rows
            .iter()
            .flatten()
            .any(|run| run.text.contains(text))
    }

    #[test]
    fn live_sgr_mode_gates_buttons_motion_and_wheel() {
        let mut t = Terminal::new(Viewport::new(10, 3));
        assert!(t.mouse(event(MouseKind::PrimaryDown)).bytes.is_empty());
        t.feed(b"\x1b[?1000;1006h");
        assert!(t.frame().remote_mouse);
        assert_eq!(
            t.mouse(event(MouseKind::PrimaryDown)).bytes,
            b"\x1b[<0;3;2M"
        );
        assert_eq!(t.mouse(event(MouseKind::PrimaryUp)).bytes, b"\x1b[<0;3;2m");
        assert!(
            t.mouse(event(MouseKind::Move { primary_down: true }))
                .bytes
                .is_empty()
        );
        t.feed(b"\x1b[?1002h");
        assert!(
            t.mouse(event(MouseKind::Move { primary_down: true }))
                .bytes
                .is_empty()
        );
        assert_eq!(
            t.mouse(event(MouseKind::PrimaryDown)).bytes,
            b"\x1b[<0;3;2M"
        );
        assert_eq!(
            t.mouse(event(MouseKind::Move { primary_down: true })).bytes,
            b"\x1b[<32;3;2M"
        );
        assert_eq!(
            t.mouse(event(MouseKind::Wheel(-2))).bytes,
            b"\x1b[<65;3;2M\x1b[<65;3;2M"
        );
        let mut stale_release = event(MouseKind::PrimaryUp);
        stale_release.grid = Viewport::new(12, 3);
        stale_release.at.col = 7;
        assert_eq!(t.mouse(stale_release).bytes, b"\x1b[<0;3;2m");
        assert!(t.mouse(event(MouseKind::PrimaryUp)).bytes.is_empty());
        let mut outside = event(MouseKind::PrimaryDown);
        outside.at.col = 15;
        assert!(t.mouse(outside).bytes.is_empty());
        t.feed(b"\x1b[?1006l");
        assert!(t.mouse(event(MouseKind::PrimaryUp)).bytes.is_empty());
    }

    #[test]
    fn shift_wheel_shows_actual_history_and_preserves_live_screen() {
        let mut t = Terminal::new(Viewport::new(12, 3));
        t.feed(b"old\r\ntwo\r\nthree\r\nfour\r\nnew\x1b[?1000;1006h");
        assert!(visible(&t.frame(), "new"));
        let mut wheel = event(MouseKind::Wheel(3));
        wheel.grid = Viewport::new(12, 3);
        wheel.local = true;
        let outcome = t.mouse(wheel);
        assert!(outcome.redraw && outcome.bytes.is_empty());
        let history = t.frame();
        assert!(visible(&history, "old") && !visible(&history, "new"));
        assert!(!history.remote_mouse && history.display_offset > 0);
        assert!(t.follow_output());
        assert!(visible(&t.frame(), "new"));
        t.feed(b"\x1b[?1049halt");
        assert!(!t.mouse(wheel).redraw);
        t.feed(b"\x1b[?1049l");
        assert!(visible(&t.frame(), "new"));
    }
}
