//! 每个流独占解析器和网格，只导出有所有权的画面。

mod history;
pub use history::HistoryText;
mod mouse;
mod selection;
pub use mouse::{MouseInput, MouseKind, MouseOutcome};
pub use selection::CellPoint;
use selection::CopyRow;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{Config, TermMode, cell::Flags};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const FIXTURE: &str = concat!(
    "NexaTerm  /  GPUI + Alacritty\r\n",
    "原生终端  ·  只读回放\r\n\r\n",
    "pending\r\x1b[2K\x1b[38;2;87;216;174mOK\x1b[0m  ANSI  UTF-8  中文  e\u{301}\r\n",
    "$ ",
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Viewport {
    columns: u16,
    rows: u16,
}

impl Viewport {
    pub fn new(columns: u16, rows: u16) -> Self {
        Self {
            columns: columns.clamp(2, 300),
            rows: rows.clamp(2, 150),
        }
    }

    pub fn columns(self) -> u16 {
        self.columns
    }
    pub fn rows(self) -> u16 {
        self.rows
    }
}

impl Dimensions for Viewport {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        self.rows.into()
    }
    fn columns(&self) -> usize {
        self.columns.into()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub columns: usize,
    pub foreground: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    pub cursor: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<Vec<Run>>,
    pub cursor_cell: CellPoint,
    pub display_offset: usize,
    pub remote_mouse: bool,
    copy_rows: Vec<CopyRow>,
}

#[derive(Clone, Default)]
struct TerminalEvents(Arc<Mutex<Vec<Event>>>);

impl EventListener for TerminalEvents {
    fn send_event(&self, event: Event) {
        // 远端控制序列不访问本地剪贴板或操作 UI。
        if matches!(
            event,
            Event::PtyWrite(_) | Event::TextAreaSizeRequest(_) | Event::ColorRequest(..)
        ) {
            self.0.lock().unwrap().push(event);
        }
    }
}

pub struct Terminal {
    parser: Processor,
    term: Term<TerminalEvents>,
    viewport: Viewport,
    events: TerminalEvents,
    mouse_pressed: Option<CellPoint>,
}

impl Terminal {
    pub fn new(viewport: Viewport) -> Self {
        let events = TerminalEvents::default();
        Self {
            parser: Processor::new(),
            term: Term::new(Config::default(), &viewport, events.clone()),
            viewport,
            events,
            mouse_pressed: None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let was_alternate = self.term.mode().contains(TermMode::ALT_SCREEN);
        self.parser.advance(&mut self.term, bytes);
        if was_alternate != self.term.mode().contains(TermMode::ALT_SCREEN)
            || !mouse::reporting(*self.term.mode(), self.term.grid().display_offset())
        {
            self.mouse_pressed = None;
        }
        self.replies()
    }

    pub fn synchronizing(&self) -> bool {
        self.parser.sync_timeout().sync_timeout().is_some()
    }

    pub fn finish_expired_sync(&mut self, now: Instant) -> Vec<String> {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|end| now >= end)
        {
            self.parser.stop_sync(&mut self.term);
        }
        self.replies()
    }

    fn replies(&mut self) -> Vec<String> {
        let events = std::mem::take(&mut *self.events.0.lock().unwrap());
        events
            .into_iter()
            .filter_map(|event| match event {
                Event::PtyWrite(text) => Some(text),
                Event::TextAreaSizeRequest(encode) => Some(encode(WindowSize {
                    num_lines: self.viewport.rows,
                    num_cols: self.viewport.columns,
                    cell_width: 9,
                    cell_height: 24,
                })),
                Event::ColorRequest(index, encode) => {
                    let rgb = self.term.colors()[index].unwrap_or_else(|| palette(index));
                    Some(encode(rgb))
                }
                _ => None,
            })
            .collect()
    }

    pub fn resize(&mut self, viewport: Viewport) {
        self.viewport = viewport;
        self.term.resize(viewport);
    }

    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn frame(&self) -> Frame {
        frame(&self.term)
    }
}

pub fn replay<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Frame {
    let mut terminal = Terminal::new(Viewport::new(48, 6));
    for bytes in chunks {
        terminal.feed(bytes);
    }
    terminal.frame()
}

const PALETTE: [u32; 16] = [
    0x111827, 0xf87171, 0x57d8ae, 0xfacc15, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xe5e7eb, 0x6b7280,
    0xfca5a5, 0x86efac, 0xfde68a, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xf8fafc,
];

fn palette(index: usize) -> Rgb {
    let [_, r, g, b] = match index {
        0..=15 => PALETTE[index].to_be_bytes(),
        16..=231 => {
            let i = index - 16;
            let level = |n| if n == 0 { 0 } else { (55 + 40 * n) as u8 };
            [0, level(i / 36), level(i / 6 % 6), level(i % 6)]
        }
        232..=255 => {
            let level = (8 + (index - 232) * 10) as u8;
            [0, level, level, level]
        }
        257 => 0x111827_u32.to_be_bytes(),
        259..=266 => PALETTE[index - 259].to_be_bytes(),
        _ => 0xf8fafc_u32.to_be_bytes(),
    };
    Rgb { r, g, b }
}

fn resolve_color(
    terminal: &Term<TerminalEvents>,
    color: Color,
    default: NamedColor,
) -> Option<[u8; 3]> {
    let index = match color {
        Color::Spec(rgb) => return Some([rgb.r, rgb.g, rgb.b]),
        Color::Named(name) => name as usize,
        Color::Indexed(index) => index.into(),
    };
    let rgb = match terminal.colors()[index] {
        Some(rgb) => rgb,
        None if index == default as usize => return None,
        None => palette(index),
    };
    Some([rgb.r, rgb.g, rgb.b])
}

fn frame(terminal: &Term<TerminalEvents>) -> Frame {
    let grid = terminal.grid();
    let cursor = terminal.renderable_content().cursor;
    let display_offset = grid.display_offset();
    let mut rows = Vec::with_capacity(grid.screen_lines());
    let mut copy_rows = Vec::with_capacity(grid.screen_lines());
    for y in 0..grid.screen_lines() {
        let line = Line(y as i32 - display_offset as i32);
        let edge = grid[Point::new(line, Column(grid.columns() - 1))].flags;
        let mut copy = CopyRow::new(
            grid.columns(),
            edge.contains(Flags::WRAPLINE),
            edge.contains(Flags::LEADING_WIDE_CHAR_SPACER),
        );
        let mut row: Vec<Run> = Vec::new();
        for x in 0..grid.columns() {
            let point = Point::new(line, Column(x));
            let cell = &grid[point];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let (fg, bg) = if cell.flags.contains(Flags::INVERSE) {
                (cell.bg, cell.fg)
            } else {
                (cell.fg, cell.bg)
            };
            let foreground = resolve_color(terminal, fg, NamedColor::Foreground);
            let background = resolve_color(terminal, bg, NamedColor::Background);
            let at_cursor =
                display_offset == 0 && cursor.shape != CursorShape::Hidden && cursor.point == point;
            let run = match row.last_mut() {
                Some(run)
                    if run.foreground == foreground
                        && run.background == background
                        && run.cursor == at_cursor =>
                {
                    run
                }
                _ => {
                    row.push(Run {
                        text: String::new(),
                        columns: 0,
                        foreground,
                        background,
                        cursor: at_cursor,
                    });
                    row.last_mut().unwrap()
                }
            };
            let width = if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            if cell.flags.contains(Flags::HIDDEN) {
                run.text.extend(std::iter::repeat_n(' ', width));
                for _ in 0..width {
                    copy.push(' ', &[], 1);
                }
            } else {
                let extra = cell.zerowidth().unwrap_or_default();
                run.text.push(cell.c);
                run.text.extend(extra);
                copy.push(cell.c, extra, width);
            }
            run.columns += width;
        }
        rows.push(row);
        copy_rows.push(copy);
    }
    Frame {
        rows,
        copy_rows,
        display_offset,
        remote_mouse: mouse::reporting(*terminal.mode(), display_offset),
        cursor_cell: CellPoint {
            row: cursor.point.line.0.max(0) as usize,
            col: cursor.point.column.0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oscillating_frames_keep_disjoint_rows_and_never_respond_to_clipboard() {
        let mut terminal = Terminal::new(Viewport::new(20, 4));
        assert!(terminal.feed(b"one\r\nold").is_empty());
        assert!(terminal.feed(b"\x1b[1;1Hnew\x1b[2;1Htwo").is_empty());
        assert!(terminal.feed(b"\x1b]52;c;?\x07").is_empty());
        let frame = terminal.frame();
        assert_eq!(frame.rows[0][0].text.trim_end(), "new");
        assert_eq!(frame.rows[1][0].text.trim_end(), "two");
    }

    #[test]
    fn synchronized_output_flushes_on_timeout_without_new_input() {
        let mut terminal = Terminal::new(Viewport::new(20, 4));
        terminal.feed(b"old");
        let baseline = terminal.frame();
        terminal.feed(b"\x1b[?2026h\rnew");
        assert!(terminal.synchronizing());
        assert_eq!(terminal.frame(), baseline);
        terminal.finish_expired_sync(Instant::now() + std::time::Duration::from_secs(1));
        assert!(!terminal.synchronizing());
        assert_eq!(terminal.frame().rows[0][0].text.trim_end(), "new");
    }

    #[test]
    fn fragmented_utf8_and_escape_sequences_match_whole_stream() {
        let bytes = FIXTURE.as_bytes();
        assert_eq!(replay(bytes.chunks(1)), replay([bytes]));
    }

    #[test]
    fn fixture_erases_pending_and_resets_color() {
        let frame = replay([FIXTURE.as_bytes()]);
        let status = &frame.rows[3];
        assert_eq!(status[0].text, "OK");
        assert_eq!(status[0].foreground, Some([87, 216, 174]));
        assert_eq!(status[1].foreground, None);
        assert_eq!(status[1].text.trim_end(), "  ANSI  UTF-8  中文  e\u{301}");
        assert_eq!(frame.rows[4][0].text, "$ ");
        assert!(frame.rows[4][1].cursor);
    }

    #[test]
    fn wide_and_combining_characters_keep_cursor_in_grid_columns() {
        let frame = replay(["中文e\u{301}".as_bytes()]);
        let row = &frame.rows[0];
        assert_eq!(row[0].text, "中文e\u{301}");
        assert_eq!(row[0].columns, 5);
        assert!(row[1].cursor);
        assert_eq!(row[1].columns, 1);
        assert_eq!(row.iter().map(|r| r.columns).sum::<usize>(), 48);
    }

    #[test]
    fn cursor_move_and_overwrite_preserve_the_rest_of_the_row() {
        let frame = replay([b"abcd\x1b[1;2HX\x1b[?25l".as_slice()]);
        assert_eq!(frame.rows[0][0].text.trim_end(), "aXcd");
        assert!(!frame.rows.iter().flatten().any(|run| run.cursor));
    }

    #[test]
    fn alternate_screen_restores_original_text() {
        let frame = replay([b"saved\x1b[?1049hother\x1b[?1049l".as_slice()]);
        assert_eq!(frame.rows[0][0].text, "saved");
    }
}
