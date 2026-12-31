//! 可见网格的 UTF-8 边界。宽字占用的两格指向同一段字节。
use crate::Frame;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct CellPoint {
    pub row: usize,
    pub col: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct CopyRow {
    pub(super) text: String,
    pub(super) starts: Vec<u32>,
    pub(super) keyword_eligible: Vec<bool>,
    pub(super) semantic_eligible: Vec<bool>,
    wrapped: bool,
    edge_spacer: bool,
}

impl CopyRow {
    pub(super) fn new(columns: usize, wrapped: bool, edge_spacer: bool) -> Self {
        Self {
            text: String::with_capacity(columns),
            starts: Vec::with_capacity(columns),
            keyword_eligible: Vec::with_capacity(columns),
            semantic_eligible: Vec::with_capacity(columns),
            wrapped,
            edge_spacer,
        }
    }

    pub(super) fn push(
        &mut self,
        ch: char,
        combining: &[char],
        width: usize,
        keyword_eligible: bool,
        semantic_eligible: bool,
    ) {
        self.keyword_eligible
            .extend(std::iter::repeat_n(keyword_eligible, width));
        self.semantic_eligible
            .extend(std::iter::repeat_n(semantic_eligible, width));
        self.starts
            .extend(std::iter::repeat_n(self.text.len() as u32, width));
        self.text.push(ch);
        self.text.extend(combining);
    }

    fn span(&self, first: usize, last: usize) -> Option<std::ops::Range<usize>> {
        let start = *self.starts.get(first)?;
        let end = *self.starts.get(last)?;
        let left = self.starts.partition_point(|&byte| byte < start);
        let right = self.starts.partition_point(|&byte| byte <= end);
        Some(left..right)
    }
}

impl Frame {
    pub fn selection_columns(
        &self,
        a: CellPoint,
        b: CellPoint,
        row: usize,
    ) -> Option<std::ops::Range<usize>> {
        let (first, last) = (a.min(b), a.max(b));
        if row < first.row || row > last.row {
            return None;
        }
        let contents = self.copy_rows.get(row)?;
        let first_col = if row == first.row { first.col } else { 0 };
        let last_col = if row == last.row {
            last.col
        } else {
            contents.starts.len() - 1
        };
        contents.span(first_col, last_col)
    }

    pub fn selected_text(&self, a: CellPoint, b: CellPoint) -> Option<String> {
        self.selected_text_bounded(a, b, usize::MAX)
    }

    /// Exact same display-only projection as ordinary copy, but refuse the
    /// entire selection before appending a slice beyond the byte budget.
    /// This includes combining characters and inserted line breaks.
    pub fn selected_text_bounded(
        &self,
        a: CellPoint,
        b: CellPoint,
        max_bytes: usize,
    ) -> Option<String> {
        let (first, last) = (a.min(b), a.max(b));
        self.copy_rows.get(last.row)?;
        let mut text = String::new();
        for row in first.row..=last.row {
            let columns = self.selection_columns(first, last, row)?;
            let line = &self.copy_rows[row];
            let last_col = columns
                .end
                .min(line.starts.len() - usize::from(line.edge_spacer));
            let left = line.starts[columns.start] as usize;
            let right = line
                .starts
                .get(last_col)
                .map_or(line.text.len(), |&n| n as usize);
            let part = &line.text[left..right];
            let to_end = columns.end == line.starts.len();
            let part = if to_end && !line.wrapped {
                part.trim_end_matches(' ')
            } else {
                part
            };
            let newline = row != last.row && !line.wrapped;
            if text
                .len()
                .checked_add(part.len())?
                .checked_add(usize::from(newline))?
                > max_bytes
            {
                return None;
            }
            text.push_str(part);
            if newline {
                text.push('\n');
            }
        }
        (!text.is_empty()).then_some(text)
    }

    pub fn grid_dimensions(&self) -> (usize, usize) {
        (
            self.copy_rows.first().map_or(0, |row| row.starts.len()),
            self.copy_rows.len(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Terminal, Viewport};

    fn at(row: usize, col: usize) -> CellPoint {
        CellPoint { row, col }
    }

    #[test]
    fn copy_keeps_wide_combining_and_hides_concealed_text() {
        let mut terminal = Terminal::new(Viewport::new(16, 3));
        terminal.feed("中e\u{301}\x1b[8m秘密\x1b[28m.".as_bytes());
        let frame = terminal.frame();
        assert_eq!(frame.grid_dimensions(), (16, 3));
        assert_eq!(frame.selection_columns(at(0, 1), at(0, 1), 0), Some(0..2));
        assert_eq!(
            frame.selected_text(at(0, 1), at(0, 2)).as_deref(),
            Some("中e\u{301}")
        );
        assert_eq!(
            frame.selected_text(at(0, 8), at(0, 0)).as_deref(),
            Some("中e\u{301}    . ")
        );
        assert!(
            frame
                .rows
                .iter()
                .flatten()
                .all(|run| !run.text.contains(['秘', '密']))
        );
    }

    #[test]
    fn copy_joins_soft_wrap_but_preserves_hard_break() {
        let mut terminal = Terminal::new(Viewport::new(5, 4));
        terminal.feed("abcd中a\r\nZ".as_bytes());
        let frame = terminal.frame();
        assert_eq!(
            frame.selected_text(at(0, 0), at(2, 0)).as_deref(),
            Some("abcd中a\nZ")
        );
    }
    #[test]
    fn bounded_projection_never_returns_a_partial_unicode_selection() {
        let mut terminal = Terminal::new(Viewport::new(8, 3));
        terminal.feed("甲e\u{301}\x1b[8mS\x1b[28mXYZ\r\n末".as_bytes());
        let frame = terminal.frame();
        let a = at(0, 0);
        let b = at(2, 7);
        let exact = frame.selected_text(a, b).unwrap();
        assert!(exact.contains("甲e\u{301}") && exact.contains("末"));
        assert!(!exact.contains('S'));
        assert_eq!(
            frame.selected_text_bounded(a, b, exact.len()).as_deref(),
            Some(exact.as_str())
        );
        assert_eq!(frame.selected_text_bounded(a, b, exact.len() - 1), None);
        assert_eq!(frame.selected_text_bounded(a, b, 0), None);
    }
}
