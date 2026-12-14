//! 离线回放：每个流独占解析器和网格，只导出有所有权的画面。
//! 固定样例只使用默认色、真彩色前景和块光标；不处理 PTY 或剪贴板事件。

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{Config, cell::Flags};
use alacritty_terminal::vte::ansi::{Color, CursorShape, Processor};

pub const FIXTURE: &str = concat!(
    "NexaTerm  /  GPUI + Alacritty\r\n",
    "原生终端  ·  只读回放\r\n\r\n",
    "pending\r\x1b[2K\x1b[38;2;87;216;174mOK\x1b[0m  ANSI  UTF-8  中文  e\u{301}\r\n",
    "$ ",
);

struct Viewport;

impl Dimensions for Viewport {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }
    fn screen_lines(&self) -> usize {
        6
    }
    fn columns(&self) -> usize {
        48
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub columns: usize,
    pub foreground: Option<[u8; 3]>,
    pub cursor: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<Vec<Run>>,
}

pub fn replay<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Frame {
    let mut terminal = Term::new(Config::default(), &Viewport, VoidListener);
    let mut parser: Processor = Processor::new();
    for bytes in chunks {
        parser.advance(&mut terminal, bytes);
    }
    let grid = terminal.grid();
    let cursor = terminal.renderable_content().cursor;
    let mut rows = Vec::with_capacity(grid.screen_lines());
    for y in 0..grid.screen_lines() {
        let mut row: Vec<Run> = Vec::new();
        for x in 0..grid.columns() {
            let point = Point::new(Line(y as i32), Column(x));
            let cell = &grid[point];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let foreground = match cell.fg {
                Color::Spec(rgb) => Some([rgb.r, rgb.g, rgb.b]),
                _ => None,
            };
            let at_cursor = cursor.shape != CursorShape::Hidden && cursor.point == point;
            let run = match row.last_mut() {
                Some(run) if run.foreground == foreground && run.cursor == at_cursor => run,
                _ => {
                    row.push(Run {
                        text: String::new(),
                        columns: 0,
                        foreground,
                        cursor: at_cursor,
                    });
                    row.last_mut().unwrap()
                }
            };
            run.text.push(cell.c);
            if let Some(extra) = cell.zerowidth() {
                run.text.extend(extra);
            }
            run.columns += if cell.flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
        }
        rows.push(row);
    }
    Frame { rows }
}

#[cfg(test)]
mod tests {
    use super::*;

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
