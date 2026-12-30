//! Live active-grid literal search projection. Unlike Alacritty RegexSearch,
//! this includes complete combining cells and never exposes HIDDEN text.
//! Search requires the actual terminal-owned grid identity; no PTY input.
use crate::{Frame, Terminal};
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line, Point},
    term::{TermMode, cell::Flags},
};
use regex::{Regex, RegexBuilder, escape};
use std::{
    num::NonZeroU128,
    ops::Range,
    time::{Duration, Instant},
};

pub const MAX_QUERY_BYTES: usize = 1024;
pub const MAX_QUERY_SCALARS: usize = 256;
// Actual native viewport clamp (300 x 150) and Alacritty default 10000
// scrollback lines. Explicit remaining budgets cover pathological text.
pub const MAX_GRID_CELLS: usize = (10_000 + 150) * 300;
pub const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_LOGICAL_CELLS: usize = 65_536;
pub const MAX_LOGICAL_BYTES: usize = 256 * 1024;
pub const MAX_MATCHES: usize = 2048;
pub const MAX_RANGES: usize = 16_384;
const SCAN_TIME: Duration = Duration::from_millis(50);

/// Terminal-issued, process-unique owner and checked content revision.
/// The public API cannot manufacture a stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridStamp {
    owner: NonZeroU128,
    revision: u64,
}
impl GridStamp {
    pub(super) fn new(owner: u128, revision: u64) -> Option<Self> {
        Some(Self {
            owner: NonZeroU128::new(owner)?,
            revision,
        })
    }
    pub(super) fn next(self) -> Option<Self> {
        Some(Self {
            revision: self.revision.checked_add(1)?,
            ..self
        })
    }
    pub fn revision(self) -> u64 {
        self.revision
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchError {
    Query,
    Synchronizing,
    Stale,
    Index,
}

/// Explicit literal, not a regular-expression input. No Debug/text logging.
#[derive(Clone)]
pub struct SearchQuery {
    regex: Regex,
}
impl SearchQuery {
    pub fn new(text: &str, case_sensitive: bool) -> Result<Self, SearchError> {
        if text.len() > MAX_QUERY_BYTES
            || text.chars().count() > MAX_QUERY_SCALARS
            || text.trim().is_empty()
            || text
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(SearchError::Query);
        }
        let regex = RegexBuilder::new(&escape(text))
            .case_insensitive(!case_sensitive)
            .size_limit(1 << 20)
            .build()
            .map_err(|_| SearchError::Query)?;
        Ok(Self { regex })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartialReason {
    Cells,
    Bytes,
    LogicalLine,
    Matches,
    Ranges,
    Time,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Completeness {
    Complete,
    Partial(PartialReason),
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct GridIdentity {
    stamp: GridStamp,
    alternate: bool,
    columns: usize,
    rows: usize,
    top: i32,
    bottom: i32,
}
impl GridIdentity {
    fn of(terminal: &Terminal, stamp: GridStamp) -> Self {
        let grid = terminal.term.grid();
        Self {
            stamp,
            alternate: terminal.term.mode().contains(TermMode::ALT_SCREEN),
            columns: grid.columns(),
            rows: grid.screen_lines(),
            top: grid.topmost_line().0,
            bottom: grid.bottommost_line().0,
        }
    }
}

/// One contiguous actual grid range; columns are half-open. Only the
/// immutable plan may supply navigation authority, never these public views.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchRange {
    pub line: i32,
    pub columns: Range<usize>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleRange {
    pub match_index: usize,
    pub row: usize,
    pub columns: Range<usize>,
}

/// Opaque immutable search plan, newest retained logical lines searched first
/// under budget; returned match indices sorted into ascending buffer order.
/// Partial is an explicit count of collected matches, not a full-buffer count.
pub struct SearchPlan {
    identity: GridIdentity,
    matches: Vec<Vec<MatchRange>>,
    completeness: Completeness,
}
impl SearchPlan {
    pub fn stamp(&self) -> GridStamp {
        self.identity.stamp
    }
    pub fn completeness(&self) -> Completeness {
        self.completeness
    }
    pub fn count(&self) -> usize {
        self.matches.len()
    }
    pub fn ranges(&self, index: usize) -> Option<&[MatchRange]> {
        self.matches.get(index).map(Vec::as_slice)
    }
    /// The view's independently authoritative frame stamp is mandatory.
    /// Scroll-only updates may change display_offset without changing grid
    /// identity; project absolute ranges to the actually displayed rows.
    pub fn visible_ranges(&self, frame: &Frame) -> Result<Vec<VisibleRange>, SearchError> {
        if frame.grid_stamp() != Some(self.identity.stamp)
            || frame.alternate_screen != self.identity.alternate
            || frame.grid_dimensions() != (self.identity.columns, self.identity.rows)
            || frame.display_offset > (-self.identity.top).max(0) as usize
        {
            return Err(SearchError::Stale);
        }
        let first = -(frame.display_offset as i32);
        let last = first + self.identity.rows as i32 - 1;
        let mut visible = Vec::new();
        for (index, ranges) in self.matches.iter().enumerate() {
            for range in ranges {
                if (first..=last).contains(&range.line) {
                    visible.push(VisibleRange {
                        match_index: index,
                        row: (range.line - first) as usize,
                        columns: range.columns.clone(),
                    });
                }
            }
        }
        Ok(visible)
    }
}

struct Limits {
    cells: usize,
    bytes: usize,
    line_cells: usize,
    line_bytes: usize,
    matches: usize,
    ranges: usize,
    deadline: Instant,
}
impl Limits {
    fn standard() -> Self {
        Self {
            cells: MAX_GRID_CELLS,
            bytes: MAX_SCAN_BYTES,
            line_cells: MAX_LOGICAL_CELLS,
            line_bytes: MAX_LOGICAL_BYTES,
            matches: MAX_MATCHES,
            ranges: MAX_RANGES,
            deadline: Instant::now() + SCAN_TIME,
        }
    }
    fn check_time(&self) -> Result<(), PartialReason> {
        if Instant::now() >= self.deadline {
            Err(PartialReason::Time)
        } else {
            Ok(())
        }
    }
}

struct CellSpan {
    start: usize,
    end: usize,
    line: i32,
    col: usize,
    width: usize,
    eligible: bool,
}
struct LogicalLine {
    text: String,
    cells: Vec<CellSpan>,
}
impl LogicalLine {
    fn new() -> Self {
        Self {
            text: String::new(),
            cells: Vec::new(),
        }
    }
    fn ranges_for(&self, span: Range<usize>) -> Option<Vec<MatchRange>> {
        let first = self.cells.partition_point(|c| c.start < span.start);
        let end = self.cells.partition_point(|c| c.start < span.end);
        if first >= end
            || self.cells.get(first)?.start != span.start
            || self.cells.get(end - 1)?.end != span.end
            || !self.cells.get(first..end)?.iter().all(|c| c.eligible)
        {
            // No partial combining/wide glyphs or match touching hidden text.
            return None;
        }
        let mut ranges: Vec<MatchRange> = Vec::new();
        for cell in &self.cells[first..end] {
            let next = cell.col + cell.width;
            if let Some(last) = ranges.last_mut()
                && last.line == cell.line
                && last.columns.end == cell.col
            {
                last.columns.end = next;
            } else {
                ranges.push(MatchRange {
                    line: cell.line,
                    columns: cell.col..next,
                });
            }
        }
        Some(ranges)
    }
    fn next_cell_start(&self, from: usize) -> Option<usize> {
        // Overlapping literal occurrences are allowed, but the next origin
        // is a whole cell boundary, not a trailing combining/codepoint byte.
        let i = self.cells.partition_point(|c| c.start <= from);
        self.cells.get(i).map(|c| c.start)
    }
    fn trim_hard_end(&mut self) {
        let trim = self.text.trim_end_matches(' ').len();
        self.text.truncate(trim);
        self.cells
            .truncate(self.cells.partition_point(|c| c.end <= trim));
    }
}

impl Terminal {
    pub fn search_view(
        &self,
        stamp: GridStamp,
        query: &SearchQuery,
    ) -> Result<SearchPlan, SearchError> {
        self.search_with_limits(stamp, query, Limits::standard())
    }

    fn search_with_limits(
        &self,
        stamp: GridStamp,
        query: &SearchQuery,
        limits: Limits,
    ) -> Result<SearchPlan, SearchError> {
        if self.synchronizing() {
            return Err(SearchError::Synchronizing);
        }
        if self.grid_stamp() != Some(stamp) {
            return Err(SearchError::Stale);
        }
        let identity = GridIdentity::of(self, stamp);
        let grid = self.term.grid();
        let mut plan = SearchPlan {
            identity,
            matches: Vec::new(),
            completeness: Completeness::Complete,
        };
        let mut scanned_cells = 0usize;
        let mut scanned_bytes = 0usize;
        let mut range_total = 0usize;
        let mut last = identity.bottom;
        // Recent-first bounded scan. A logical soft-wrap group is either
        // projected as a whole or skipped with explicit partial reporting.
        let mut stop = None;
        'search: while last >= identity.top {
            if let Err(reason) = limits.check_time() {
                stop = Some(reason);
                break;
            }
            let mut first = last;
            while first > identity.top
                && grid[Point::new(Line(first - 1), Column(identity.columns - 1))]
                    .flags
                    .contains(Flags::WRAPLINE)
            {
                first -= 1;
                if let Err(reason) = limits.check_time() {
                    stop = Some(reason);
                    break 'search;
                }
            }
            let Some(group_cells) = (last - first + 1)
                .try_into()
                .ok()
                .and_then(|n: usize| n.checked_mul(identity.columns))
            else {
                stop = Some(PartialReason::Cells);
                break;
            };
            if scanned_cells
                .checked_add(group_cells)
                .is_none_or(|n| n > limits.cells)
            {
                stop = Some(PartialReason::Cells);
                break;
            }
            scanned_cells += group_cells;
            if group_cells > limits.line_cells {
                plan.completeness = Completeness::Partial(PartialReason::LogicalLine);
                last = first - 1;
                continue;
            }

            let mut logical = LogicalLine::new();
            let mut line_over = false;
            'logical: for line in first..=last {
                let mut col = 0;
                while col < identity.columns {
                    if col % 64 == 0
                        && let Err(reason) = limits.check_time()
                    {
                        stop = Some(reason);
                        break 'search;
                    }
                    let cell = &grid[Point::new(Line(line), Column(col))];
                    if cell
                        .flags
                        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        col += 1;
                        continue;
                    }
                    let wide = cell.flags.contains(Flags::WIDE_CHAR);
                    let complete = !wide
                        || (col + 1 < identity.columns
                            && grid[Point::new(Line(line), Column(col + 1))]
                                .flags
                                .contains(Flags::WIDE_CHAR_SPACER));
                    let width = 1 + usize::from(wide && complete);
                    let eligible = complete && !cell.flags.contains(Flags::HIDDEN);
                    let start = logical.text.len();
                    // Check byte bounds incrementally before copying a
                    // pathological cell's combining text.
                    if eligible {
                        let ch = if cell.c == '\t' { ' ' } else { cell.c };
                        for (i, c) in std::iter::once(ch)
                            .chain(cell.zerowidth().unwrap_or_default().iter().copied())
                            .enumerate()
                        {
                            if i > 0
                                && i % 1024 == 0
                                && let Err(reason) = limits.check_time()
                            {
                                stop = Some(reason);
                                break 'search;
                            }
                            let len = c.len_utf8();
                            if scanned_bytes
                                .checked_add(len)
                                .is_none_or(|n| n > limits.bytes)
                            {
                                stop = Some(PartialReason::Bytes);
                                break 'search;
                            }
                            scanned_bytes += len;
                            if logical
                                .text
                                .len()
                                .checked_add(len)
                                .is_none_or(|n| n > limits.line_bytes)
                            {
                                line_over = true;
                                break 'logical;
                            }
                            logical.text.push(c);
                        }
                    } else {
                        // Never read/copy hidden or incomplete wide data.
                        if scanned_bytes
                            .checked_add(width)
                            .is_none_or(|n| n > limits.bytes)
                        {
                            stop = Some(PartialReason::Bytes);
                            break 'search;
                        }
                        scanned_bytes += width;
                        if logical
                            .text
                            .len()
                            .checked_add(width)
                            .is_none_or(|n| n > limits.line_bytes)
                        {
                            line_over = true;
                            break 'logical;
                        }
                        logical.text.extend(std::iter::repeat_n(' ', width));
                    }
                    logical.cells.push(CellSpan {
                        start,
                        end: logical.text.len(),
                        line,
                        col,
                        width,
                        eligible,
                    });
                    col += width;
                }
            }
            if line_over {
                plan.completeness = Completeness::Partial(PartialReason::LogicalLine);
                last = first - 1;
                continue;
            }
            if !grid[Point::new(Line(last), Column(identity.columns - 1))]
                .flags
                .contains(Flags::WRAPLINE)
            {
                logical.trim_hard_end();
            }

            let mut origin = 0;
            loop {
                if let Err(reason) = limits.check_time() {
                    stop = Some(reason);
                    break 'search;
                }
                let found = query.regex.find_at(&logical.text, origin);
                if let Err(reason) = limits.check_time() {
                    stop = Some(reason);
                    break 'search;
                }
                let Some(m) = found else {
                    break;
                };
                if let Some(ranges) = logical.ranges_for(m.range()) {
                    if plan.matches.len() == limits.matches {
                        stop = Some(PartialReason::Matches);
                        break 'search;
                    }
                    if range_total
                        .checked_add(ranges.len())
                        .is_none_or(|n| n > limits.ranges)
                    {
                        stop = Some(PartialReason::Ranges);
                        break 'search;
                    }
                    range_total += ranges.len();
                    plan.matches.push(ranges);
                }
                let Some(next) = logical.next_cell_start(m.start()) else {
                    break;
                };
                origin = next;
            }
            last = first - 1;
        }
        if let Some(reason) = stop {
            plan.completeness = Completeness::Partial(reason);
        }
        plan.matches
            .sort_by_key(|ranges| (ranges[0].line, ranges[0].columns.start));
        Ok(plan)
    }

    /// Validate navigation against the actual terminal, without scrolling.
    pub fn search_navigation_offset(
        &self,
        stamp: GridStamp,
        plan: &SearchPlan,
        index: usize,
    ) -> Result<usize, SearchError> {
        if self.synchronizing() {
            return Err(SearchError::Synchronizing);
        }
        if self.grid_stamp() != Some(stamp) {
            return Err(SearchError::Stale);
        }
        let identity = GridIdentity::of(self, stamp);
        if plan.identity != identity {
            return Err(SearchError::Stale);
        }
        let ranges = plan.ranges(index).ok_or(SearchError::Index)?;
        let first = ranges.first().ok_or(SearchError::Index)?.line;
        let last = ranges.last().ok_or(SearchError::Index)?.line;
        let offset = self.term.grid().display_offset();
        let top = -(offset as i32);
        let bottom = top + identity.rows as i32 - 1;
        if first >= top && last <= bottom {
            Ok(offset)
        } else {
            Ok((-first).clamp(0, (-identity.top).max(0)) as usize)
        }
    }

    /// Validate and scroll synchronously in the owning terminal. No wire I/O.
    pub fn navigate_search(
        &mut self,
        stamp: GridStamp,
        plan: &SearchPlan,
        index: usize,
    ) -> Result<usize, SearchError> {
        let target = self.search_navigation_offset(stamp, plan, index)?;
        let current = self.term.grid().display_offset();
        self.term
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(
                target as i32 - current as i32,
            ));
        Ok(self.term.grid().display_offset())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Viewport;

    fn stamp(terminal: &Terminal) -> GridStamp {
        terminal.grid_stamp().unwrap()
    }
    fn query(text: &str, case_sensitive: bool) -> SearchQuery {
        SearchQuery::new(text, case_sensitive).unwrap()
    }
    fn fixture_limits() -> Limits {
        Limits {
            deadline: Instant::now() + Duration::from_secs(10),
            ..Limits::standard()
        }
    }
    fn all(terminal: &Terminal, text: &str, case: bool) -> SearchPlan {
        let plan = terminal
            .search_with_limits(stamp(terminal), &query(text, case), fixture_limits())
            .unwrap();
        assert_eq!(plan.completeness(), Completeness::Complete);
        plan
    }
    fn r(line: i32, columns: Range<usize>) -> MatchRange {
        MatchRange { line, columns }
    }

    #[test]
    fn live_primary_search_navigates_scrollback_without_mutating_any_frame() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"first\r\nsecond\r\nfirst");
        let frame = terminal.frame();
        let plan = all(&terminal, "first", true);
        assert_eq!(plan.count(), 2);
        assert_eq!(plan.ranges(0), Some(&[r(-1, 0..5)][..]));
        assert_eq!(plan.ranges(1), Some(&[r(1, 0..5)][..]));
        assert_eq!(
            plan.visible_ranges(&frame).unwrap(),
            [VisibleRange {
                match_index: 1,
                row: 1,
                columns: 0..5
            }]
        );
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &plan, 0),
            Ok(1)
        );
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &plan, 1),
            Ok(0)
        );
        assert_eq!(terminal.frame(), frame);
        assert_eq!(terminal.navigate_search(stamp(&terminal), &plan, 0), Ok(1));
        let scroll = terminal.frame();
        assert_eq!(scroll.display_offset, 1);
        assert_eq!(
            plan.visible_ranges(&scroll).unwrap(),
            [VisibleRange {
                match_index: 0,
                row: 0,
                columns: 0..5
            }]
        );
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &plan, 1),
            Ok(0)
        );
        // Even identical text and dimensions in another pane are distinct.
        let mut other_terminal = Terminal::new(Viewport::new(12, 2));
        other_terminal.feed(b"first\r\nsecond\r\nfirst");
        let other = stamp(&other_terminal);
        assert_eq!(
            plan.visible_ranges(&other_terminal.frame()),
            Err(SearchError::Stale)
        );
        assert_eq!(
            terminal.search_navigation_offset(other, &plan, 0),
            Err(SearchError::Stale)
        );
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &plan, 2),
            Err(SearchError::Index)
        );
    }

    #[test]
    fn literal_overlap_case_and_complete_soft_wrap_wide_combining_cells() {
        let mut terminal = Terminal::new(Viewport::new(5, 4));
        terminal.feed("abcd中e\u{301}\r\naaaa\r\nAbC".as_bytes());
        let wrapped = all(&terminal, "d中e\u{301}", true);
        assert_eq!(wrapped.count(), 1);
        // The exact edge spacer is excluded from highlights.
        assert_eq!(wrapped.ranges(0), Some(&[r(0, 3..4), r(1, 0..3)][..]));
        assert_eq!(
            all(&terminal, "中", true).ranges(0),
            Some(&[r(1, 0..2)][..])
        );
        assert_eq!(all(&terminal, "e", true).count(), 0);
        assert_eq!(all(&terminal, "\u{301}", true).count(), 0);
        assert_eq!(all(&terminal, "abcd中", true).count(), 1);
        assert_eq!(all(&terminal, "aa", true).count(), 3);
        assert_eq!(all(&terminal, "abc", true).count(), 1); // from first line
        assert_eq!(all(&terminal, "abc", false).count(), 2);
        let literal = query("[x].*", true);
        let mut other = Terminal::new(Viewport::new(16, 2));
        other.feed(b"[x].* xxx");
        let plan = other
            .search_with_limits(stamp(&other), &literal, fixture_limits())
            .unwrap();
        assert_eq!(plan.count(), 1);
        assert_eq!(plan.ranges(0), Some(&[r(0, 0..5)][..]));
    }

    #[test]
    fn actual_hidden_alt_and_hard_boundaries_never_leak() {
        let mut terminal = Terminal::new(Viewport::new(20, 3));
        terminal.feed("before\x1b[8m密\x1b[28mafter\r\nprimary\r\ntext".as_bytes());
        let visible = all(&terminal, "before", true);
        assert_eq!(visible.count(), 1);
        assert_eq!(all(&terminal, "密", true).count(), 0);
        assert_eq!(all(&terminal, "before  after", true).count(), 0);
        assert_eq!(all(&terminal, "primarytext", true).count(), 0);
        assert!(SearchQuery::new("primary\ntext", true).is_err());
        terminal.feed(b"\x1b[?1049halt private");
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &visible, 0),
            Err(SearchError::Stale)
        );
        assert!(visible.visible_ranges(&terminal.frame()).is_err());
        let alt = all(&terminal, "private", true);
        assert_eq!(alt.count(), 1);
        assert_eq!(all(&terminal, "primary", true).count(), 0);
        terminal.feed(b"\x1b[?1049l");
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &alt, 0),
            Err(SearchError::Stale)
        );
        assert_eq!(all(&terminal, "primary", true).count(), 1);
    }

    #[test]
    fn authoritative_revision_rejects_old_search_after_feed_resize_trim() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"old\r\nkeep\r\nkeep");
        let old = all(&terminal, "keep", true);
        terminal.feed(b"!");
        assert_ne!(old.stamp(), stamp(&terminal));
        assert!(
            terminal
                .search_view(old.stamp(), &query("keep", true))
                .is_err()
        );
        assert!(
            terminal
                .search_navigation_offset(old.stamp(), &old, 0)
                .is_err()
        );
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &old, 0),
            Err(SearchError::Stale)
        );
        assert!(old.visible_ranges(&terminal.frame()).is_err());
        let pre_resize = all(&terminal, "keep", true);
        terminal.resize(Viewport::new(6, 3));
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &pre_resize, 0),
            Err(SearchError::Stale)
        );
        let new = all(&terminal, "keep", true);
        assert_eq!(new.count(), 2);
        terminal.resize(Viewport::new(12, 2));
        let before_trim = all(&terminal, "old", true);
        assert_eq!(before_trim.count(), 1);
        terminal.feed(b"\x1b[3J");
        assert_eq!(
            terminal.search_navigation_offset(stamp(&terminal), &before_trim, 0),
            Err(SearchError::Stale)
        );
        assert_eq!(all(&terminal, "old", true).count(), 0);
        // Actual retained history cap: trimmed text never reappears.
        let mut tiny = Terminal::new(Viewport::new(4, 2));
        tiny.feed(b"OLD!\r\n");
        let mut data = b"x\r\n".repeat(10_004);
        data.extend_from_slice(b"NEW!");
        tiny.feed(&data);
        assert_eq!(all(&tiny, "OLD!", true).count(), 0);
        assert_eq!(all(&tiny, "NEW!", true).count(), 1);
    }

    #[test]
    fn budget_exhaustion_is_never_reported_as_complete_zero_or_full_count() {
        let mut terminal = Terminal::new(Viewport::new(12, 2));
        terminal.feed(b"x x x\r\nx x");
        let q = query("x", true);
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    matches: 1,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(limited.count(), 1);
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::Matches)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    ranges: 0,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::Ranges)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    line_bytes: 1,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::LogicalLine)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    cells: 1,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::Cells)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    bytes: 1,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::Bytes)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    line_cells: 1,
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::LogicalLine)
        );
        let limited = terminal
            .search_with_limits(
                stamp(&terminal),
                &q,
                Limits {
                    deadline: Instant::now(),
                    ..fixture_limits()
                },
            )
            .unwrap();
        assert_eq!(
            limited.completeness(),
            Completeness::Partial(PartialReason::Time)
        );
        assert!(SearchQuery::new(&"a".repeat(MAX_QUERY_BYTES + 1), true).is_err());
        assert!(SearchQuery::new(" \t ", true).is_err());
        assert!(GridStamp::new(0, 0).is_none());
    }
}
