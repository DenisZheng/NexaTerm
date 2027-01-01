//! 每个流独占解析器和网格，只导出有所有权的画面。

pub mod display;
mod geometry;
pub use geometry::{GeometryError, GeometryRequest, PreparedGeometry};

mod history;
pub use history::{
    BufferKind, CopyCompleteness, CopyPartialReason, HistoryText, SELECT_ALL_MAX_BYTES,
    SELECT_ALL_MAX_CELLS, SelectAllError, SelectAllText,
};
pub mod keyword;
mod mouse;
pub mod search;
mod selection;
pub use mouse::{MouseInput, MouseKind, MouseOutcome};
pub use selection::CellPoint;
use selection::CopyRow;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{
    Config, TermMode,
    cell::{Cell, Flags},
};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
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

/// Borrowed whole cell cluster positioned by the authoritative Alacritty
/// projection, not by a renderer's Unicode-width guess or glyph advance.
/// A visible wide glyph owns its actual paired spacer (two columns); a
/// combining sequence stays in its base cell; concealed cells stay blank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderCluster<'a> {
    pub column: usize,
    pub columns: usize,
    pub text: &'a str,
    pub foreground: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    pub cursor: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<Vec<Run>>,
    pub display: display::DisplayConfig,
    pub display_revision: u64,
    pub cursor_cell: CellPoint,
    pub cursor_shape: display::RenderCursorShape,
    /// Effective Alacritty style, including application overrides.
    pub cursor_blinking: bool,
    pub cursor_color: Option<[u8; 3]>,
    pub default_foreground: [u8; 3],
    pub default_background: [u8; 3],
    pub display_offset: usize,
    pub remote_mouse: bool,
    copy_rows: Vec<CopyRow>,
    alternate_screen: bool,
    grid_stamp: Option<search::GridStamp>,
}

impl Frame {
    pub fn grid_stamp(&self) -> Option<search::GridStamp> {
        self.grid_stamp
    }

    /// Project the row's original or same-frame semantic styled runs to
    /// exact complete cells. Validate text/column ownership before returning
    /// any clusters, so a stale or mismatched row cannot disclose/cross a
    /// concealed or wide cell. Text is borrowed from the same copy projection
    /// used by search/copy/keyword styling; no extra Unicode-width algorithm.
    pub fn render_clusters(&self, row: usize, runs: &[Run]) -> Option<Vec<RenderCluster<'_>>> {
        let copy = self.copy_rows.get(row)?;
        let mut clusters = Vec::with_capacity(copy.starts.len());
        let mut col = 0usize;
        for run in runs {
            if run.columns == 0 {
                return None;
            }
            let end = col.checked_add(run.columns)?;
            if end > copy.starts.len() {
                return None;
            }
            let start_byte = *copy.starts.get(col)? as usize;
            let end_byte = copy
                .starts
                .get(end)
                .map_or(copy.text.len(), |&n| n as usize);
            // Neither the start nor end of a styled run may split a single
            // projected wide/combining cell. Original run text must match.
            if col > 0 && copy.starts[col] == copy.starts[col - 1]
                || end < copy.starts.len() && copy.starts[end] == copy.starts[end - 1]
                || copy.text.get(start_byte..end_byte)? != run.text
            {
                return None;
            }
            while col < end {
                let start = *copy.starts.get(col)? as usize;
                let next =
                    (col + 1..=end).find(|&i| i == end || copy.starts[i] as usize != start)?;
                let finish = copy
                    .starts
                    .get(next)
                    .map_or(copy.text.len(), |&n| n as usize);
                let text = copy.text.get(start..finish)?;
                let columns = next - col;
                if text.is_empty() || !(1..=2).contains(&columns) {
                    return None;
                }
                clusters.push(RenderCluster {
                    column: col,
                    columns,
                    text,
                    foreground: run.foreground,
                    background: run.background,
                    cursor: run.cursor,
                });
                col = next;
            }
        }
        (col == copy.starts.len()).then_some(clusters)
    }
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
    display: display::DisplayConfig,
    display_revision: u64,
    config: Config,
    events: TerminalEvents,
    mouse_pressed: Option<CellPoint>,
    grid_stamp: Option<search::GridStamp>,
}

static NEXT_TERMINAL_OWNER: AtomicU64 = AtomicU64::new(1);
fn next_grid_stamp() -> Option<search::GridStamp> {
    let mut owner = NEXT_TERMINAL_OWNER.load(Ordering::Relaxed);
    loop {
        let next = owner.checked_add(1)?;
        match NEXT_TERMINAL_OWNER.compare_exchange_weak(
            owner,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return search::GridStamp::new(u128::from(owner), 0),
            Err(current) => owner = current,
        }
    }
}

impl Terminal {
    pub fn new(viewport: Viewport) -> Self {
        Self::with_display(viewport, display::process_display())
    }
    fn with_display(viewport: Viewport, display: display::DisplayConfig) -> Self {
        let events = TerminalEvents::default();
        let config = Config {
            default_cursor_style: display.cursor.default_style(display.cursor_blink),
            ..Config::default()
        };
        Self {
            parser: Processor::new(),
            term: Term::new(config.clone(), &viewport, events.clone()),
            viewport,
            display,
            display_revision: 0,
            config,
            events,
            mouse_pressed: None,
            grid_stamp: next_grid_stamp(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        if !bytes.is_empty() {
            self.advance_grid_stamp();
        }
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
            self.advance_grid_stamp();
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
                    cell_width: self.display.metrics().width,
                    cell_height: self.display.metrics().height,
                })),
                Event::ColorRequest(index, encode) => {
                    let rgb =
                        self.term.colors()[index].unwrap_or_else(|| self.display.palette(index));
                    Some(encode(rgb))
                }
                _ => None,
            })
            .collect()
    }

    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub fn resize(&mut self, viewport: Viewport) {
        if self.viewport != viewport {
            self.advance_grid_stamp();
            self.viewport = viewport;
            self.term.resize(viewport);
        }
    }

    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Apply to the existing parser/grid. Keep Alacritty's dynamic OSC colors
    /// and explicit cursor override, all other Config fields, and geometry.
    pub fn set_visual(
        &mut self,
        expected_revision: u64,
        visual: display::VisualSettings,
    ) -> Option<u64> {
        if self.display_revision != expected_revision || self.synchronizing() {
            return None;
        }
        let revision = self.display_revision.checked_add(1)?;
        let next = self.display.with_visual(visual);
        if next.cursor != self.display.cursor || next.cursor_blink != self.display.cursor_blink {
            self.config.default_cursor_style = next.cursor.default_style(next.cursor_blink);
            self.term.set_options(self.config.clone());
        }
        self.display = next;
        self.display_revision = revision;
        Some(revision)
    }
    pub fn grid_stamp(&self) -> Option<search::GridStamp> {
        self.grid_stamp
    }
    fn advance_grid_stamp(&mut self) {
        self.grid_stamp = self.grid_stamp.and_then(search::GridStamp::next);
    }
    pub fn frame(&self) -> Frame {
        frame(
            &self.term,
            self.display,
            self.display_revision,
            self.grid_stamp,
        )
    }
}

pub fn replay<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Frame {
    let mut terminal = Terminal::new(Viewport::new(48, 6));
    for bytes in chunks {
        terminal.feed(bytes);
    }
    terminal.frame()
}

fn resolve_color(
    terminal: &Term<TerminalEvents>,
    color: Color,
    default: NamedColor,
    display: display::DisplayConfig,
) -> Option<[u8; 3]> {
    let index = match color {
        Color::Spec(rgb) => return Some([rgb.r, rgb.g, rgb.b]),
        Color::Named(name) => name as usize,
        Color::Indexed(index) => index.into(),
    };
    let rgb = match terminal.colors()[index] {
        Some(rgb) => rgb,
        None if index == default as usize => return None,
        None => display.palette(index),
    };
    Some([rgb.r, rgb.g, rgb.b])
}

/// Whole-cell visibility and width for every projection (frame/copy, history,
/// and live search). A wide glyph owns only an actual paired spacer. Conceal
/// both halves if either is hidden; never consume a neighboring ordinary cell.
fn projected_cell(grid: &Grid<Cell>, point: Point) -> (usize, bool) {
    let head = &grid[point];
    let wide = head.flags.contains(Flags::WIDE_CHAR);
    let paired = wide
        && point.column.0 + 1 < grid.columns()
        && grid[Point::new(point.line, Column(point.column.0 + 1))]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER);
    let hidden = head.flags.contains(Flags::HIDDEN)
        || paired
            && grid[Point::new(point.line, Column(point.column.0 + 1))]
                .flags
                .contains(Flags::HIDDEN);
    let width = 1 + usize::from(paired);
    (width, (!wide || paired) && !hidden)
}

fn frame(
    terminal: &Term<TerminalEvents>,
    display: display::DisplayConfig,
    display_revision: u64,
    grid_stamp: Option<search::GridStamp>,
) -> Frame {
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
            let foreground = resolve_color(terminal, fg, NamedColor::Foreground, display);
            let background = resolve_color(terminal, bg, NamedColor::Background, display);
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
            let (width, visible) = projected_cell(grid, point);
            if !visible {
                run.text.extend(std::iter::repeat_n(' ', width));
                for _ in 0..width {
                    copy.push(' ', &[], 1, false, false);
                }
            } else {
                let extra = cell.zerowidth().unwrap_or_default();
                run.text.push(cell.c);
                run.text.extend(extra);
                let semantic_eligible = !cell.flags.contains(Flags::INVERSE)
                    && cell.fg == Color::Named(NamedColor::Foreground);
                copy.push(
                    cell.c,
                    extra,
                    width,
                    semantic_eligible && cell.bg == Color::Named(NamedColor::Background),
                    semantic_eligible,
                );
            }
            run.columns += width;
        }
        rows.push(row);
        copy_rows.push(copy);
    }
    let as_rgb = |rgb: Rgb| [rgb.r, rgb.g, rgb.b];
    let named = |n: NamedColor| {
        as_rgb(terminal.colors()[n as usize].unwrap_or_else(|| display.palette(n as usize)))
    };
    let cursor_color = terminal.colors()[NamedColor::Cursor as usize]
        .map(as_rgb)
        .or_else(|| {
            display
                .cursor_color()
                .map(|_| as_rgb(display.palette(NamedColor::Cursor as usize)))
        });
    Frame {
        rows,
        display,
        display_revision,
        grid_stamp,
        copy_rows,
        alternate_screen: terminal.mode().contains(TermMode::ALT_SCREEN),
        cursor_shape: cursor.shape,
        cursor_blinking: terminal.cursor_style().blinking,
        cursor_color,
        default_foreground: named(NamedColor::Foreground),
        default_background: named(NamedColor::Background),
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
    fn frame_carries_measured_geometry_and_integer_protocol_reports_without_nominal_drift() {
        use display::{CellGeometry, CursorMode, DisplayConfig, Scheme, VisualSettings};
        let geometry = CellGeometry::new(7.5, 18.25).unwrap();
        let config = DisplayConfig::new(12, CursorMode::Block, Scheme::Native)
            .unwrap()
            .with_measured_geometry(geometry);
        let mut terminal = Terminal::with_display(Viewport::new(20, 5), config);
        let before = terminal.frame();
        assert_eq!(before.display.geometry(), geometry);
        assert_eq!(terminal.feed(b"\x1b[14t"), vec!["\x1b[4;90;160t"]);
        let before = terminal.frame();
        assert_eq!(
            terminal.set_visual(
                0,
                VisualSettings {
                    cursor: CursorMode::Bar,
                    cursor_blink: true,
                    scheme: Scheme::NexaTerm
                }
            ),
            Some(1)
        );
        let after = terminal.frame();
        assert_eq!(after.display.geometry(), geometry);
        assert_eq!(after.display.measured_geometry(), Some(geometry));
        assert_eq!(after.grid_dimensions(), before.grid_dimensions());
        assert_eq!(after.grid_stamp(), before.grid_stamp());
        terminal.resize(Viewport::new(40, 7));
        assert_eq!(terminal.feed(b"\x1b[14t"), vec!["\x1b[4;126;320t"]);
        assert_eq!(terminal.frame().display.geometry(), geometry);
    }

    #[test]
    fn render_clusters_preserve_exact_wide_combining_ansi_cursor_and_hidden_cells() {
        let mut terminal = Terminal::new(Viewport::new(24, 3));
        terminal.feed("A甲e\u{301}\x1b[31mR\x1b[8mSECRET甲\x1b[0mZ".as_bytes());
        let frame = terminal.frame();
        let clusters = frame.render_clusters(0, &frame.rows[0]).unwrap();
        let actual: Vec<_> = clusters
            .iter()
            .map(|c| (c.column, c.columns, c.text))
            .collect();
        assert_eq!(actual[0], (0, 1, "A"));
        assert_eq!(actual[1], (1, 2, "甲"));
        assert_eq!(actual[2], (3, 1, "e\u{301}"));
        assert_eq!(actual[3], (4, 1, "R"));
        assert_eq!(clusters[3].foreground, Some([0xf8, 0x71, 0x71]));
        assert_eq!(actual[4], (5, 1, " "));
        assert!(!clusters.iter().any(|c| c.text.contains("SECRET")));
        assert_eq!(
            clusters.iter().map(|c| c.columns).sum::<usize>(),
            frame.grid_dimensions().0
        );
        assert!(clusters.iter().any(|c| c.cursor));
        let same = frame.render_clusters(0, &frame.rows[0]).unwrap();
        assert_eq!(same, clusters);
        // Corrupt/stale view runs never turn cell boundaries into guessed
        // Unicode widths or expose text different from actual projection.
        let broken = [Run {
            text: "A甲".into(),
            columns: 2,
            foreground: None,
            background: None,
            cursor: false,
        }];
        assert!(frame.render_clusters(0, &broken).is_none());
        assert!(frame.render_clusters(99, &[]).is_none());
    }

    #[test]
    fn styled_render_clusters_keep_semantic_boundaries_and_no_partial_wide() {
        let mut terminal = Terminal::new(Viewport::new(30, 3));
        terminal.feed("甲 192.0.2.1 e\u{301} 123".as_bytes());
        let frame = terminal.frame();
        let styled = frame.semantic_row(0, None).unwrap();
        let clusters = frame.render_clusters(0, &styled).unwrap();
        assert_eq!(clusters[0].text, "甲");
        assert_eq!(clusters[0].columns, 2);
        assert!(
            clusters
                .iter()
                .any(|c| c.text == "e\u{301}" && c.columns == 1)
        );
        let normal = frame.render_clusters(0, &frame.rows[0]).unwrap();
        assert_eq!(
            normal
                .iter()
                .map(|c| (c.column, c.columns, c.text))
                .collect::<Vec<_>>(),
            clusters
                .iter()
                .map(|c| (c.column, c.columns, c.text))
                .collect::<Vec<_>>()
        );
        assert!(
            normal
                .iter()
                .zip(clusters.iter())
                .any(|(a, b)| a.foreground != b.foreground)
        );
    }

    #[test]
    fn process_display_profile_drives_palette_reports_geometry_and_actual_cursor_shape() {
        use display::{CursorMode, DisplayConfig, RenderCursorShape, Scheme};
        let config = DisplayConfig::new(12, CursorMode::Bar, Scheme::NexaTerm).unwrap();
        let mut terminal = Terminal::with_display(Viewport::new(20, 5), config);
        let frame = terminal.frame();
        assert_eq!(frame.cursor_shape, RenderCursorShape::Beam);
        assert_eq!(frame.default_foreground, [0xd1, 0xd5, 0xdb]);
        assert_eq!(frame.default_background, [0x11, 0x18, 0x27]);
        assert_eq!(frame.cursor_color, Some([0xf9, 0xfa, 0xfb]));
        assert_eq!(terminal.feed(b"[14t"), vec!["[4;90;140t"]);
        terminal.feed(b"[31mX");
        assert_eq!(
            terminal.frame().rows[0][0].foreground,
            Some([0xef, 0x44, 0x44])
        );
        assert_eq!(
            terminal.feed(b"]4;1;?"),
            vec!["]4;1;rgb:efef/4444/4444"]
        );
        assert_eq!(terminal.feed(b"]10;?"), vec!["]10;rgb:d1d1/d5d5/dbdb"]);
        terminal.feed(b"]4;1;rgb:11/22/33Y");
        assert!(
            terminal.frame().rows[0]
                .iter()
                .any(|run| run.text.contains('Y') && run.foreground == Some([0x11, 0x22, 0x33]))
        );
        assert_eq!(
            terminal.feed(b"]4;1;?"),
            vec!["]4;1;rgb:1111/2222/3333"]
        );
        terminal.feed(b"]11;rgb:33/44/55]12;rgb:aa/bb/cc");
        assert_eq!(terminal.frame().default_background, [0x33, 0x44, 0x55]);
        assert_eq!(terminal.frame().cursor_color, Some([0xaa, 0xbb, 0xcc]));
        assert_eq!(terminal.feed(b"]12;?"), vec!["]12;rgb:aaaa/bbbb/cccc"]);
        terminal.feed(b"[4 q");
        assert_eq!(terminal.frame().cursor_shape, RenderCursorShape::Underline);
        terminal.feed(b"[?25l");
        assert_eq!(terminal.frame().cursor_shape, RenderCursorShape::Hidden);
        assert!(!terminal.frame().rows.iter().flatten().any(|run| run.cursor));
        terminal.feed(b"[?25h[0 q");
        assert_eq!(terminal.frame().cursor_shape, RenderCursorShape::Beam);
        terminal.resize(Viewport::new(40, 7));
        assert_eq!(terminal.feed(b"[14t"), vec!["[4;126;280t"]);
    }

    #[test]
    fn blink_default_live_settings_and_remote_override_same_grid() {
        use display::{CursorMode, RenderCursorShape, Scheme, VisualSettings};
        let mut t = Terminal::with_display(Viewport::new(20, 4), display::DisplayConfig::default());
        t.feed("甲e\u{301}".as_bytes());
        let before = t.frame();
        assert!(!before.cursor_blinking);
        assert_eq!(before.cursor_shape, RenderCursorShape::Block);
        let next = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::Native,
        };
        assert_eq!(t.set_visual(0, next), Some(1));
        let after = t.frame();
        assert!(after.cursor_blinking);
        assert_eq!(after.cursor_shape, RenderCursorShape::Beam);
        assert_eq!(before.grid_stamp(), after.grid_stamp());
        assert_eq!(before.grid_dimensions(), after.grid_dimensions());
        assert_eq!(before.rows, after.rows);
        t.feed(b"\x1b[4 q");
        let steady = t.frame();
        assert_eq!(steady.cursor_shape, RenderCursorShape::Underline);
        assert!(!steady.cursor_blinking);
        let new_default = VisualSettings {
            cursor: CursorMode::Block,
            cursor_blink: false,
            scheme: Scheme::NexaTerm,
        };
        assert_eq!(t.set_visual(1, new_default), Some(2));
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Underline);
        assert!(!t.frame().cursor_blinking);
        t.feed(b"\x1b[3 q");
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Underline);
        assert!(t.frame().cursor_blinking);
        t.feed(b"\x1b[?12l");
        assert!(!t.frame().cursor_blinking);
        t.feed(b"\x1b[?12h");
        assert!(t.frame().cursor_blinking);
        t.feed(b"\x1b[?25l");
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Hidden);
        t.feed(b"\x1b[?25h\x1bc");
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Block);
        assert!(!t.frame().cursor_blinking);
    }

    #[test]
    fn live_visual_preserves_parser_grid_truecolor_remote_overrides_and_modes() {
        use display::{CursorMode, DisplayConfig, RenderCursorShape, Scheme, VisualSettings};
        let cfg = DisplayConfig::new(16, CursorMode::Block, Scheme::Native).unwrap();
        let mut t = Terminal::with_display(Viewport::new(20, 5), cfg);
        t.feed(b"\x1b[31mI\x1b[38;2;248;113;113mT\x1b[32mO\x1b[0m\x1b]4;2;rgb:11/22/33\x07\x1b]11;rgb:33/44/55\x07\x1b]12;rgb:aa/bb/cc\x07\x1b[4 q\x1b[?1h\x1b[?2004h");
        let history = t.history_text().unwrap();
        let before = t.frame();
        assert_eq!(before.cursor_shape, RenderCursorShape::Underline);
        let next = VisualSettings {
            cursor: CursorMode::Bar,
            cursor_blink: true,
            scheme: Scheme::NexaTerm,
        };
        assert_eq!(t.set_visual(0, next), Some(1));
        let after = t.frame();
        assert_eq!(after.display_revision, 1);
        assert_eq!(after.grid_stamp(), before.grid_stamp());
        assert_eq!(after.grid_dimensions(), before.grid_dimensions());
        assert_eq!(after.cursor_cell, before.cursor_cell);
        assert_eq!(t.history_text().unwrap(), history);
        assert!(t.application_cursor() && t.bracketed_paste());
        assert_eq!(after.display.metrics(), cfg.metrics());
        assert_eq!(after.cursor_shape, RenderCursorShape::Underline);
        assert!(
            !after.cursor_blinking,
            "remote steady cursor remains explicit"
        );
        assert_eq!(after.default_background, [0x33, 0x44, 0x55]);
        assert_eq!(after.cursor_color, Some([0xaa, 0xbb, 0xcc]));
        assert!(
            after.rows[0]
                .iter()
                .any(|r| r.text.contains('I') && r.foreground == Some([0xef, 0x44, 0x44]))
        );
        assert!(
            after.rows[0]
                .iter()
                .any(|r| r.text.contains('T') && r.foreground == Some([0xf8, 0x71, 0x71]))
        );
        assert!(
            after.rows[0]
                .iter()
                .any(|r| r.text.contains('O') && r.foreground == Some([0x11, 0x22, 0x33]))
        );
        assert_eq!(
            t.feed(b"\x1b]4;1;?\x07"),
            vec!["\x1b]4;1;rgb:efef/4444/4444\x07"]
        );
        assert_eq!(
            t.feed(b"\x1b]4;2;?\x07"),
            vec!["\x1b]4;2;rgb:1111/2222/3333\x07"]
        );
        assert_eq!(t.feed(b"\x1b[14t"), vec!["\x1b[4;120;180t"]);
        assert_eq!(t.set_visual(0, next), None);
        t.feed(b"\x1b[?25l");
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Hidden);
        t.feed(b"\x1b[?25h\x1b[0 q");
        assert_eq!(t.frame().cursor_shape, RenderCursorShape::Beam);
        t.feed(b"\x1b[?1049hALT");
        assert_eq!(t.set_visual(1, cfg.visual()), Some(2));
        assert!(t.frame().alternate_screen);
        assert!(
            t.frame()
                .rows
                .iter()
                .flatten()
                .any(|r| r.text.contains("ALT"))
        );
        t.feed(b"\x1b[?1049l");
        assert_eq!(t.history_text().unwrap(), history);
    }

    #[test]
    fn paired_hidden_spacer_redacts_whole_wide_glyph_in_all_projections() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed("A中界Z".as_bytes());
        let tail = Point::new(Line(0), Column(2));
        let grid = terminal.term.grid_mut();
        assert!(grid[tail].flags.contains(Flags::WIDE_CHAR_SPACER));
        assert!(
            !grid[Point::new(Line(0), Column(1))]
                .flags
                .contains(Flags::HIDDEN)
        );
        grid[tail].flags.insert(Flags::HIDDEN);
        terminal.advance_grid_stamp();
        let frame = terminal.frame();
        assert_eq!(frame.grid_dimensions(), (12, 2));
        assert_eq!(frame.rows[0].iter().map(|r| r.columns).sum::<usize>(), 12);
        // No raw concealed text in render, ordinary selection, history, or select-all.
        assert!(frame.rows[0].iter().all(|r| !r.text.contains('中')));
        assert!(
            frame
                .selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 5 })
                .as_deref()
                == Some("A  界Z")
        );
        assert!(terminal.history_text().unwrap().as_str() == "A  界Z\n");
        let stamp = terminal.grid_stamp().unwrap();
        assert!(terminal.select_all(stamp).unwrap().as_str() == "A  界Z\n");
        let hidden = search::SearchQuery::new("中", true).unwrap();
        let adjacent = search::SearchQuery::new("界", true).unwrap();
        assert_eq!(terminal.search_view(stamp, &hidden).unwrap().count(), 0);
        let plan = terminal.search_view(stamp, &adjacent).unwrap();
        assert_eq!(plan.count(), 1);
        assert_eq!(plan.ranges(0).unwrap()[0].columns, 3..5);
    }

    #[test]
    fn incomplete_wide_head_does_not_redact_or_consume_unrelated_next_cell() {
        let mut terminal = Terminal::new(Viewport::new(8, 2));
        terminal.feed("A中Z".as_bytes());
        let next = Point::new(Line(0), Column(2));
        let grid = terminal.term.grid_mut();
        grid[next].flags.remove(Flags::WIDE_CHAR_SPACER);
        grid[next].c = 'X';
        terminal.advance_grid_stamp();
        let frame = terminal.frame();
        assert_eq!(frame.grid_dimensions(), (8, 2));
        assert_eq!(frame.rows[0].iter().map(|r| r.columns).sum::<usize>(), 8);
        assert_eq!(
            frame
                .selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 3 })
                .as_deref(),
            Some("A XZ")
        );
        let stamp = terminal.grid_stamp().unwrap();
        assert_eq!(terminal.select_all(stamp).unwrap().as_str(), "A XZ\n");
        let q = search::SearchQuery::new("XZ", true).unwrap();
        assert_eq!(terminal.search_view(stamp, &q).unwrap().count(), 1);
    }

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
        let mut buffered = terminal.frame();
        assert_ne!(buffered.grid_stamp(), baseline.grid_stamp());
        buffered.grid_stamp = baseline.grid_stamp;
        assert_eq!(buffered, baseline);
        terminal.finish_expired_sync(Instant::now() + std::time::Duration::from_secs(1));
        assert!(!terminal.synchronizing());
        assert_eq!(terminal.frame().rows[0][0].text.trim_end(), "new");
    }

    #[test]
    fn stamp_tracks_actual_sync_expiry_and_only_changed_resize() {
        use std::time::Duration;
        let size = Viewport::new(20, 4);
        let mut terminal = Terminal::new(size);
        let initial = terminal.grid_stamp().unwrap();
        terminal.feed(b"");
        terminal.resize(size);
        terminal.finish_expired_sync(Instant::now());
        assert_eq!(terminal.grid_stamp(), Some(initial));
        terminal.feed(b"\x1b[?2026hhello");
        let buffered = terminal.grid_stamp().unwrap();
        assert_eq!(buffered.revision(), initial.revision() + 1);
        terminal.finish_expired_sync(Instant::now() + Duration::from_secs(1));
        let flushed = terminal.grid_stamp().unwrap();
        assert_eq!(flushed.revision(), buffered.revision() + 1);
        terminal.resize(Viewport::new(21, 4));
        assert_eq!(
            terminal.grid_stamp().unwrap().revision(),
            flushed.revision() + 1
        );
    }

    #[test]
    fn fragmented_utf8_and_escape_sequences_match_whole_stream() {
        let bytes = FIXTURE.as_bytes();
        let mut fragmented = replay(bytes.chunks(1));
        let whole = replay([bytes]);
        assert_ne!(fragmented.grid_stamp(), whole.grid_stamp());
        fragmented.grid_stamp = whole.grid_stamp;
        assert_eq!(fragmented, whole);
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
