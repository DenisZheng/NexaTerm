//! 按需读取当前终端代次的主屏文本，不移动显示视口。
use std::ops::Range;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{TermMode, cell::Flags};

use crate::Terminal;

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

impl Terminal {
    /// 只涵盖当前连接仍保留的主屏历史与屏幕。全屏程序的备用屏不导出。
    pub fn history_text(&self) -> Option<HistoryText> {
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let grid = self.term.grid();
        let first = grid.topmost_line().0;
        let last = grid.bottommost_line().0;
        let mut text = String::new();
        for y in first..=last {
            let line = Line(y);
            let edge = &grid[Point::new(line, Column(grid.columns() - 1))];
            let wrapped = edge.flags.contains(Flags::WRAPLINE);
            let start = text.len();
            for x in 0..grid.columns() {
                let cell = &grid[Point::new(line, Column(x))];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                if cell.flags.contains(Flags::HIDDEN) {
                    let width = 1 + usize::from(cell.flags.contains(Flags::WIDE_CHAR));
                    text.extend(std::iter::repeat_n(' ', width));
                } else {
                    // 制表符占位格变为空格，其余空格由网格保留，避免重复展开。
                    text.push(if cell.c == '\t' { ' ' } else { cell.c });
                    text.extend(cell.zerowidth().unwrap_or_default());
                }
            }
            if !wrapped {
                let trimmed = text[start..].trim_end_matches(' ').len();
                text.truncate(start + trimmed);
                if y < last {
                    text.push('\n');
                }
            }
        }
        Some(HistoryText(text))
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
}
