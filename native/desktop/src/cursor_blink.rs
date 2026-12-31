//! Local monotonic cursor painting. Never changes terminal frames, grid
//! versions, search stamps, input or display geometry.
use std::time::{Duration, Instant};
use terminal_runtime::{CellPoint, Frame, Run, display::RenderCursorShape, search::GridStamp};

const HALF_CYCLE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct BlinkKey {
    generation: u64,
    grid: GridStamp,
    display_revision: u64,
    cell: CellPoint,
    shape: RenderCursorShape,
}
#[derive(Clone, Copy)]
pub(crate) struct CursorScope {
    pub connected: bool,
    pub active_window: bool,
    pub focused_grid: bool,
    pub selection: bool,
    pub remote_drag: bool,
    pub input_ready: bool,
}
impl BlinkKey {
    pub(crate) fn for_frame(frame: &Frame, generation: u64, scope: CursorScope) -> Option<Self> {
        if !scope.connected
            || !scope.active_window
            || !scope.focused_grid
            || scope.selection
            || scope.remote_drag
            || !scope.input_ready
            || !frame.cursor_blinking
            || frame.display_offset != 0
            || frame.cursor_shape == RenderCursorShape::Hidden
        {
            return None;
        }
        Some(Self {
            generation,
            grid: frame.grid_stamp()?,
            display_revision: frame.display_revision,
            cell: frame.cursor_cell,
            shape: frame.cursor_shape,
        })
    }
}
pub(crate) struct BlinkState {
    key: Option<BlinkKey>,
    started: Option<Instant>,
    visible: bool,
}
impl Default for BlinkState {
    fn default() -> Self {
        Self {
            key: None,
            started: None,
            visible: true,
        }
    }
}
impl BlinkState {
    /// Only phase transitions require repaint. A new scope/grid starts visibly
    /// without affecting any terminal data or issuing additional I/O.
    pub(crate) fn update(&mut self, key: Option<BlinkKey>, now: Instant) -> bool {
        let was_visible = self.visible;
        if key != self.key {
            self.key = key;
            self.started = key.map(|_| now);
        }
        self.visible = self.started.is_none_or(|start| {
            (now.saturating_duration_since(start).as_millis() / HALF_CYCLE.as_millis())
                .is_multiple_of(2)
        });
        was_visible != self.visible
    }
    pub(crate) fn visible(&self) -> bool {
        self.visible
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CursorPresentation {
    None,
    Block,
    Beam,
    Underline,
    HollowBlock,
}
/// Actual renderer consumes this value for both block inversion and shape
/// overlays. Off-phase uses ordinary foreground/background and source text.
pub(crate) fn presentation(frame: &Frame, run: &Run, visible: bool) -> CursorPresentation {
    presentation_for_cell(frame, run.cursor, visible)
}
pub(crate) fn presentation_for_cell(
    frame: &Frame,
    cursor: bool,
    visible: bool,
) -> CursorPresentation {
    if !visible || !cursor {
        return CursorPresentation::None;
    }
    match frame.cursor_shape {
        RenderCursorShape::Block => CursorPresentation::Block,
        RenderCursorShape::Beam => CursorPresentation::Beam,
        RenderCursorShape::Underline => CursorPresentation::Underline,
        RenderCursorShape::HollowBlock => CursorPresentation::HollowBlock,
        RenderCursorShape::Hidden => CursorPresentation::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::{Terminal, Viewport};
    fn scope() -> CursorScope {
        CursorScope {
            connected: true,
            active_window: true,
            focused_grid: true,
            selection: false,
            remote_drag: false,
            input_ready: true,
        }
    }
    #[::core::prelude::v1::test]
    fn effective_frame_drives_monotonic_focus_and_generation_phase() {
        let mut terminal = Terminal::new(Viewport::new(20, 4));
        terminal.feed(b"fixture\x1b[1 q");
        let frame = terminal.frame();
        let key = BlinkKey::for_frame(&frame, 7, scope()).unwrap();
        let now = Instant::now();
        let mut state = BlinkState::default();
        assert!(!state.update(Some(key), now) && state.visible());
        assert!(!state.update(Some(key), now + Duration::from_millis(499)));
        assert!(state.update(Some(key), now + HALF_CYCLE) && !state.visible());
        assert!(!state.update(Some(key), now + Duration::from_millis(750)));
        assert!(state.update(Some(key), now + Duration::from_secs(1)) && state.visible());
        assert!(state.update(Some(key), now + Duration::from_millis(1500)));
        let different = BlinkKey::for_frame(&frame, 8, scope()).unwrap();
        assert!(
            state.update(Some(different), now + Duration::from_millis(1510)) && state.visible()
        );
        for blocked in [
            CursorScope {
                connected: false,
                ..scope()
            },
            CursorScope {
                active_window: false,
                ..scope()
            },
            CursorScope {
                focused_grid: false,
                ..scope()
            },
            CursorScope {
                selection: true,
                ..scope()
            },
            CursorScope {
                remote_drag: true,
                ..scope()
            },
            CursorScope {
                input_ready: false,
                ..scope()
            },
        ] {
            assert!(BlinkKey::for_frame(&frame, 8, blocked).is_none());
        }
        assert!(
            state.update(Some(different), now + Duration::from_millis(2020)) && !state.visible()
        );
        assert!(state.update(None, now + Duration::from_millis(2030)) && state.visible());
        assert!(
            !state.update(Some(different), now + Duration::from_millis(2040)) && state.visible()
        );
        terminal.feed(b"x");
        let changed_frame = terminal.frame();
        assert!(BlinkKey::for_frame(&changed_frame, 8, scope()) != Some(different));
        terminal.feed(b"\r\n1\r\n2\r\n3\r\n4\r\n5");
        let scrolled = terminal.mouse(terminal_runtime::MouseInput {
            at: CellPoint { row: 0, col: 0 },
            grid: Viewport::new(20, 4),
            kind: terminal_runtime::MouseKind::Wheel(2),
            local: true,
            alt: false,
            control: false,
        });
        assert!(scrolled.redraw && scrolled.bytes.is_empty());
        assert!(terminal.frame().display_offset > 0);
        assert!(BlinkKey::for_frame(&terminal.frame(), 8, scope()).is_none());
        assert!(terminal.follow_output());
        assert!(BlinkKey::for_frame(&terminal.frame(), 8, scope()).is_some());
        terminal.feed(b"\x1b[?25l");
        assert!(BlinkKey::for_frame(&terminal.frame(), 8, scope()).is_none());
    }
    #[::core::prelude::v1::test]
    fn actual_frame_renderer_shapes_off_phase_never_changes_text_or_projection() {
        let mut terminal = Terminal::new(Viewport::new(20, 4));
        terminal.feed("甲e\u{301}\r".as_bytes());
        for (sequence, expected) in [
            (b"\x1b[1 q".as_slice(), CursorPresentation::Block),
            (b"\x1b[3 q".as_slice(), CursorPresentation::Underline),
            (b"\x1b[5 q".as_slice(), CursorPresentation::Beam),
        ] {
            terminal.feed(sequence);
            let frame = terminal.frame();
            let snapshot = terminal.frame();
            let run = frame.rows.iter().flatten().find(|run| run.cursor).unwrap();
            assert_eq!(presentation(&frame, run, true), expected);
            assert_eq!(presentation(&frame, run, false), CursorPresentation::None);
            assert_eq!(frame, snapshot);
            assert_eq!(
                frame
                    .selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 2 })
                    .as_deref(),
                Some("甲e\u{301}")
            );
        }
        terminal.feed(b"\x1b[2 q");
        assert!(BlinkKey::for_frame(&terminal.frame(), 7, scope()).is_none());
    }
}
