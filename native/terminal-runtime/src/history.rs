//! 按需读取当前终端代次的主屏文本，不移动显示视口。
use std::{
    ops::Range,
    time::{Duration, Instant},
};

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{TermMode, cell::Flags};

use crate::{
    Terminal,
    search::{GridStamp, MAX_GRID_CELLS, MAX_SCAN_BYTES},
};

#[derive(Debug, PartialEq, Eq)]
pub struct HistoryText(String);

impl HistoryText {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 返回快照内按顺序排列的 UTF-8 字节范围。空查询不匹配。
    pub fn find_literal(&self, query: &str, limit: usize) -> Vec<Range<usize>> {
        if query.is_empty() {
            return Vec::new();
        }
        self.0
            .match_indices(query)
            .take(limit)
            .map(|(start, matched)| start..start + matched.len())
            .collect()
    }
}

pub const SELECT_ALL_MAX_BYTES: usize = MAX_SCAN_BYTES;
pub const SELECT_ALL_MAX_CELLS: usize = MAX_GRID_CELLS;
const SELECT_ALL_TIME: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    Primary,
    Alternate,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectAllError {
    Stale,
    Synchronizing,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyPartialReason {
    Cells,
    Bytes,
    Time,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyCompleteness {
    Complete,
    Partial(CopyPartialReason),
}

/// Immutable, terminal-issued selection of the active retained buffer.
/// Never Debug/log the selected plaintext. A partial snapshot is explicitly
/// a prefix of whole cells; a later clipboard action must not claim it is all.
pub struct SelectAllText {
    stamp: GridStamp,
    buffer: BufferKind,
    completeness: CopyCompleteness,
    text: String,
}
impl SelectAllText {
    pub fn stamp(&self) -> GridStamp {
        self.stamp
    }
    pub fn buffer(&self) -> BufferKind {
        self.buffer
    }
    pub fn completeness(&self) -> CopyCompleteness {
        self.completeness
    }
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

struct Limits {
    cells: usize,
    bytes: usize,
    deadline: Instant,
}
impl Limits {
    fn standard() -> Self {
        Self {
            cells: SELECT_ALL_MAX_CELLS,
            bytes: SELECT_ALL_MAX_BYTES,
            deadline: Instant::now() + SELECT_ALL_TIME,
        }
    }
}
struct Collector {
    text: String,
    limits: Option<Limits>,
}
impl Collector {
    fn check_time(&self) -> Result<(), CopyPartialReason> {
        if self
            .limits
            .as_ref()
            .is_some_and(|l| Instant::now() >= l.deadline)
        {
            Err(CopyPartialReason::Time)
        } else {
            Ok(())
        }
    }
    fn visit_cell(&mut self, col: usize) -> Result<(), CopyPartialReason> {
        if col.is_multiple_of(64) {
            self.check_time()?;
        }
        if let Some(l) = &mut self.limits {
            l.cells = l.cells.checked_sub(1).ok_or(CopyPartialReason::Cells)?;
        }
        Ok(())
    }
    /// Copy one entire displayed cell (including combining characters), or
    /// roll back only that cell on a cap. Budget counts all projected bytes,
    /// including later-trimmed padding, and checks long combining sequences.
    fn push_cell(
        &mut self,
        chars: impl IntoIterator<Item = char>,
    ) -> Result<(), CopyPartialReason> {
        let start = self.text.len();
        for (index, ch) in chars.into_iter().enumerate() {
            if index > 0
                && index % 1024 == 0
                && let Err(reason) = self.check_time()
            {
                self.text.truncate(start);
                return Err(reason);
            }
            if let Some(l) = &mut self.limits {
                let Some(left) = l.bytes.checked_sub(ch.len_utf8()) else {
                    self.text.truncate(start);
                    return Err(CopyPartialReason::Bytes);
                };
                l.bytes = left;
            }
            self.text.push(ch);
        }
        Ok(())
    }
}

impl Terminal {
    /// 只涵盖当前连接仍保留的主屏历史与屏幕。全屏程序的备用屏不导出。
    pub fn history_text(&self) -> Option<HistoryText> {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        Some(HistoryText(self.collect_active_text(None).0))
    }

    /// Explicit select-all of the currently active buffer, including primary
    /// retained history or alternate only. No cursor/view/clipboard mutation.
    pub fn select_all(&self, expected: GridStamp) -> Result<SelectAllText, SelectAllError> {
        self.select_all_with_limits(expected, Limits::standard())
    }

    fn select_all_with_limits(
        &self,
        expected: GridStamp,
        limits: Limits,
    ) -> Result<SelectAllText, SelectAllError> {
        if self.synchronizing() {
            return Err(SelectAllError::Synchronizing);
        }
        if self.grid_stamp() != Some(expected) {
            return Err(SelectAllError::Stale);
        }
        let buffer = if self.term.mode().contains(TermMode::ALT_SCREEN) {
            BufferKind::Alternate
        } else {
            BufferKind::Primary
        };
        let (text, completeness) = self.collect_active_text(Some(limits));
        Ok(SelectAllText {
            stamp: expected,
            buffer,
            completeness,
            text,
        })
    }

    // One shared actual-grid plain-text projection. Static history keeps its
    // existing primary-only, complete snapshot semantics; the new select-all
    // uses explicit time/cell/byte limits and active-buffer scope.
    fn collect_active_text(&self, limits: Option<Limits>) -> (String, CopyCompleteness) {
        let grid = self.term.grid();
        let first = grid.topmost_line().0;
        let last = grid.bottommost_line().0;
        let mut collector = Collector {
            text: String::new(),
            limits,
        };
        let result = (|| -> Result<(), CopyPartialReason> {
            for y in first..=last {
                let line = Line(y);
                let edge = &grid[Point::new(line, Column(grid.columns() - 1))];
                let wrapped = edge.flags.contains(Flags::WRAPLINE);
                let start = collector.text.len();
                for x in 0..grid.columns() {
                    collector.visit_cell(x)?;
                    let cell = &grid[Point::new(line, Column(x))];
                    if cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        continue;
                    }
                    let wide = cell.flags.contains(Flags::WIDE_CHAR);
                    let complete = !wide
                        || (x + 1 < grid.columns()
                            && grid[Point::new(line, Column(x + 1))]
                                .flags
                                .contains(Flags::WIDE_CHAR_SPACER));
                    if !complete || cell.flags.contains(Flags::HIDDEN) {
                        // Never inspect concealed or incomplete wide text.
                        let width = 1 + usize::from(wide && complete);
                        collector.push_cell(std::iter::repeat_n(' ', width))?;
                    } else {
                        let ch = if cell.c == '\t' { ' ' } else { cell.c };
                        collector.push_cell(
                            std::iter::once(ch)
                                .chain(cell.zerowidth().unwrap_or_default().iter().copied()),
                        )?;
                    }
                }
                if !wrapped {
                    let trimmed = collector.text[start..].trim_end_matches(' ').len();
                    collector.text.truncate(start + trimmed);
                    if y < last {
                        collector.push_cell(['\n'])?;
                    }
                }
            }
            Ok(())
        })();
        let completeness = match result {
            Ok(()) => CopyCompleteness::Complete,
            Err(reason) => CopyCompleteness::Partial(reason),
        };
        (collector.text, completeness)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Viewport;

    #[test]
    fn includes_scrollback_in_order_and_keeps_live_frame_unchanged() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"first\r\nsecond\r\nfirst");
        let frame = terminal.frame();
        let text = terminal.history_text().unwrap();
        assert_eq!(text.as_str(), "first\nsecond\nfirst");
        assert_eq!(text.find_literal("first", 8), [0..5, 13..18]);
        assert_eq!(
            text.find_literal("first", 1),
            std::iter::once(0..5).collect::<Vec<_>>()
        );
        assert!(text.find_literal("", 10).is_empty());
        assert_eq!(terminal.frame(), frame);
        terminal.feed(b"\x1b[3J");
        assert_eq!(terminal.history_text().unwrap().as_str(), "second\nfirst");
    }

    #[test]
    fn joins_soft_wrap_keeps_unicode_and_redacts_concealed_cells() {
        let mut terminal = Terminal::new(Viewport::new(5, 4));
        terminal.feed("abcd中e\u{301}\r\n\x1b[8m密\x1b[28mZ".as_bytes());
        let text = terminal.history_text().unwrap();
        assert_eq!(text.as_str(), "abcd中e\u{301}\n  Z\n");
        let matches = text.find_literal("中e\u{301}", 10);
        assert_eq!(matches.len(), 1);
        assert_eq!(&text.as_str()[matches[0].clone()], "中e\u{301}");
        assert!(text.find_literal("密", 10).is_empty());
    }

    #[test]
    fn expands_tabs_to_display_columns_once() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"A\tB");
        let text = terminal.history_text().unwrap();
        assert_eq!(text.as_str(), "A       B\n");
        assert_eq!(text.find_literal("B", 1)[0].start, 8);
    }

    #[test]
    fn refuses_alternate_screen_without_discarding_primary_history() {
        let mut terminal = Terminal::new(Viewport::new(10, 2));
        terminal.feed(b"primary");
        let before = terminal.history_text().unwrap();
        terminal.feed(b"\x1b[?1049hprivate");
        assert_eq!(terminal.history_text(), None);
        terminal.feed(b"\x1b[?1049l");
        assert_eq!(terminal.history_text().unwrap(), before);
    }
    #[test]
    fn explicit_select_all_primary_history_and_alternate_are_exact_and_read_only() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed("first\r\n中e\u{301}\r\n\x1b[8m秘密\x1b[28mZ".as_bytes());
        let frame = terminal.frame();
        let stamp = frame.grid_stamp().unwrap();
        let selected = terminal.select_all(stamp).unwrap();
        assert_eq!(selected.buffer(), BufferKind::Primary);
        assert_eq!(selected.stamp(), stamp);
        assert_eq!(selected.completeness(), CopyCompleteness::Complete);
        assert_eq!(selected.as_str(), "first\n中e\u{301}\n    Z");
        assert_eq!(selected.as_str(), terminal.history_text().unwrap().as_str());
        assert_eq!(terminal.frame(), frame);
        terminal.feed(b"\x1b[?1049hALT");
        assert!(matches!(
            terminal.select_all(stamp),
            Err(SelectAllError::Stale)
        ));
        let alternate_stamp = terminal.grid_stamp().unwrap();
        let selected = terminal.select_all(alternate_stamp).unwrap();
        assert_eq!(selected.buffer(), BufferKind::Alternate);
        assert_eq!(selected.completeness(), CopyCompleteness::Complete);
        assert!(selected.as_str().contains("ALT"));
        assert!(!selected.as_str().contains("first"));
        assert!(terminal.history_text().is_none());
        terminal.feed(b"\x1b[?1049l");
        assert!(matches!(
            terminal.select_all(alternate_stamp),
            Err(SelectAllError::Stale)
        ));
        assert!(
            terminal
                .select_all(terminal.grid_stamp().unwrap())
                .unwrap()
                .as_str()
                .contains("first")
        );
    }

    #[test]
    fn select_all_rejects_other_owner_same_geometry_mutation_resize_and_sync() {
        let size = Viewport::new(12, 2);
        let mut terminal = Terminal::new(size);
        terminal.feed(b"same");
        let stamp = terminal.grid_stamp().unwrap();
        let mut other = Terminal::new(size);
        other.feed(b"same");
        assert!(matches!(
            other.select_all(stamp),
            Err(SelectAllError::Stale)
        ));
        terminal.feed(b"!");
        assert!(matches!(
            terminal.select_all(stamp),
            Err(SelectAllError::Stale)
        ));
        let stamp = terminal.grid_stamp().unwrap();
        terminal.resize(Viewport::new(6, 3));
        assert!(matches!(
            terminal.select_all(stamp),
            Err(SelectAllError::Stale)
        ));
        terminal.feed(b"\x1b[?2026hbuffered");
        assert!(matches!(
            terminal.select_all(terminal.grid_stamp().unwrap()),
            Err(SelectAllError::Synchronizing)
        ));
    }
    #[test]
    fn bounded_copy_keeps_only_complete_cells_and_reports_every_partial_limit() {
        let mut terminal = Terminal::new(Viewport::new(8, 2));
        terminal.feed("A中e\u{301} tail".as_bytes());
        let stamp = terminal.grid_stamp().unwrap();
        let limits = |cells, bytes| Limits {
            cells,
            bytes,
            deadline: Instant::now() + Duration::from_secs(2),
        };
        let partial = terminal
            .select_all_with_limits(stamp, limits(100, 5))
            .unwrap();
        assert_eq!(partial.as_str(), "A中");
        assert_eq!(
            partial.completeness(),
            CopyCompleteness::Partial(CopyPartialReason::Bytes)
        );
        let partial = terminal
            .select_all_with_limits(stamp, limits(1, 100))
            .unwrap();
        assert_eq!(partial.as_str(), "A");
        assert_eq!(
            partial.completeness(),
            CopyCompleteness::Partial(CopyPartialReason::Cells)
        );
        let partial = terminal
            .select_all_with_limits(
                stamp,
                Limits {
                    deadline: Instant::now(),
                    ..limits(100, 100)
                },
            )
            .unwrap();
        assert_eq!(partial.as_str(), "");
        assert_eq!(
            partial.completeness(),
            CopyCompleteness::Partial(CopyPartialReason::Time)
        );
        // All projected bytes (even line-end padding) are budgeted.
        let mut blank = Terminal::new(Viewport::new(8, 2));
        blank.feed(b"A");
        let partial = blank
            .select_all_with_limits(blank.grid_stamp().unwrap(), limits(100, 8))
            .unwrap();
        assert_eq!(partial.as_str(), "A");
        assert_eq!(
            partial.completeness(),
            CopyCompleteness::Partial(CopyPartialReason::Bytes)
        );
    }
    #[test]
    fn selected_all_preserves_soft_wrap_tabs_combining_and_hidden_redaction() {
        let mut terminal = Terminal::new(Viewport::new(5, 4));
        terminal.feed("abcd中e\u{301}\r\n\x1b[8m密\x1b[28mZ".as_bytes());
        let selected = terminal.select_all(terminal.grid_stamp().unwrap()).unwrap();
        assert_eq!(selected.as_str(), "abcd中e\u{301}\n  Z\n");
        assert_eq!(selected.completeness(), CopyCompleteness::Complete);
        let mut tabs = Terminal::new(Viewport::new(12, 2));
        tabs.feed(b"A\tB");
        assert_eq!(
            tabs.select_all(tabs.grid_stamp().unwrap())
                .unwrap()
                .as_str(),
            "A       B\n"
        );
    }
}
