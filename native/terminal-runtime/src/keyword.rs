//! Temporary per-SSH-generation keyword renderer. Ported from the fixed
//! Tauri terminalKeywordRules.ts / semantic cell mapping, using Rust regex
//! with escaped literals. Render only: no terminal output/copy mutation.
use crate::{Frame, Run};
use regex::{Regex, RegexBuilder, escape};
use std::ops::Range;

pub const MAX_RULES: usize = 24;
pub const MAX_UTF16: usize = 64;
const MAX_MATCHES: usize = 64;
const MAX_CELLS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Error,
    Warning,
    Success,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    pub text: String,
    pub kind: Kind,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Count,
    Text,
    Duplicate,
    Pattern,
}

pub struct Matcher {
    rules: Vec<Rule>,
    regex: Option<Regex>,
    ordered: Vec<Kind>,
}
impl Matcher {
    pub fn new(rules: Vec<Rule>) -> Result<Self, Error> {
        if rules.len() > MAX_RULES {
            return Err(Error::Count);
        }
        let mut prior = Vec::<Regex>::new();
        for rule in &rules {
            let text = &rule.text;
            if text.is_empty()
                || text.trim() != text
                || text.encode_utf16().count() > MAX_UTF16
                || text
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            {
                return Err(Error::Text);
            }
            if prior.iter().any(|p| p.is_match(text)) {
                return Err(Error::Duplicate);
            }
            prior.push(
                RegexBuilder::new(&format!(r"\A{}\z", escape(text)))
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| Error::Pattern)?,
            );
        }
        let mut ordered: Vec<_> = rules.iter().collect();
        // Stable order for equal UTF-16 length; earlier start and then longest
        // literal wins. Capturing alternatives identify the semantic kind.
        ordered.sort_by_key(|r| std::cmp::Reverse(r.text.encode_utf16().count()));
        let kinds = ordered.iter().map(|r| r.kind).collect();
        let regex = if ordered.is_empty() {
            None
        } else {
            let source = ordered
                .iter()
                .map(|r| format!("({})", escape(&r.text)))
                .collect::<Vec<_>>()
                .join("|");
            Some(
                RegexBuilder::new(&source)
                    .case_insensitive(true)
                    .size_limit(2 << 20)
                    .build()
                    .map_err(|_| Error::Pattern)?,
            )
        };
        Ok(Self {
            rules,
            regex,
            ordered: kinds,
        })
    }
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }
    pub fn matches<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (Range<usize>, Kind)> + 'a {
        self.regex
            .iter()
            .flat_map(move |r| r.captures_iter(text))
            .take(MAX_MATCHES)
            .filter_map(|c| {
                let i = (1..c.len()).find(|i| c.get(*i).is_some())?;
                let m = c.get(i)?;
                Some((m.range(), self.ordered[i - 1]))
            })
    }
}

fn luminance(rgb: [u8; 3]) -> f64 {
    let convert = |v: u8| {
        let c = f64::from(v) / 255.;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * convert(rgb[0]) + 0.7152 * convert(rgb[1]) + 0.0722 * convert(rgb[2])
}
fn color(kind: Kind, background: [u8; 3]) -> [u8; 3] {
    let bg = luminance(background);
    let light = bg >= 0.179;
    let palette = match (kind, light) {
        (Kind::Error, false) => [0xfc, 0xa5, 0xa5],
        (Kind::Warning, false) => [0xfc, 0xd3, 0x4d],
        (Kind::Success, false) => [0x86, 0xef, 0xac],
        (Kind::Error, true) => [0xb9, 0x1c, 0x1c],
        (Kind::Warning, true) => [0x85, 0x4d, 0x0e],
        (Kind::Success, true) => [0x16, 0x65, 0x34],
    };
    let fg = luminance(palette);
    if (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) >= 4.5 {
        palette
    } else if light {
        [0; 3]
    } else {
        [255; 3]
    }
}

impl Frame {
    /// Optional render-only replacement for one visible row. The original
    /// grid, run geometry, cursor, selection and copy text remain unchanged.
    /// Return None if no complete eligible cells matched. No mutation/cache
    /// crosses a frame, pane, scroll epoch or connection generation.
    pub fn keyword_row(&self, row: usize, matcher: &Matcher) -> Option<Vec<Run>> {
        let copy = self.copy_rows.get(row)?;
        let runs = self.rows.get(row)?;
        if matcher.rules.is_empty() || copy.starts.is_empty() || copy.starts.len() > MAX_CELLS {
            return None;
        }
        let mut colors = vec![None; copy.starts.len()];
        let trimmed = copy.text.trim_end();
        for (span, kind) in matcher.matches(trimmed) {
            let start = copy.starts.partition_point(|v| (*v as usize) < span.start);
            let end = copy.starts.partition_point(|v| (*v as usize) < span.end);
            if start >= end
                || copy.starts.get(start).copied().map(|v| v as usize) != Some(span.start)
                || copy
                    .starts
                    .get(end)
                    .map_or(copy.text.len(), |v| *v as usize)
                    != span.end
                || !copy.keyword_eligible.get(start..end)?.iter().all(|v| *v)
            {
                continue;
            }
            // A whole wide/combining cell must be covered, and every cell of
            // the literal eligible, not a partially recolored ANSI token.
            colors[start..end].fill(Some(color(kind, self.default_background)));
        }
        if colors.iter().all(Option::is_none) {
            return None;
        }
        let mut result = Vec::new();
        let mut col = 0;
        for run in runs {
            let limit = col + run.columns;
            if limit > colors.len() {
                return None;
            }
            while col < limit {
                let selected = if run.cursor { None } else { colors[col] };
                let mut end = col + 1;
                while end < limit && (run.cursor || colors[end] == selected) {
                    end += 1;
                }
                let a = copy.starts[col] as usize;
                let b = copy
                    .starts
                    .get(end)
                    .map_or(copy.text.len(), |v| *v as usize);
                let text = copy.text.get(a..b)?.to_owned();
                // Renderer run boundaries already align with complete cells.
                if a == b {
                    return None;
                }
                result.push(Run {
                    text,
                    columns: end - col,
                    foreground: selected.or(run.foreground),
                    background: run.background,
                    cursor: run.cursor,
                });
                col = end;
            }
        }
        (col == colors.len()).then_some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CellPoint, Terminal, Viewport};
    fn rule(text: &str, kind: Kind) -> Rule {
        Rule {
            text: text.into(),
            kind,
        }
    }
    #[test]
    fn literal_unicode_longest_duplicate_and_caps() {
        let m = Matcher::new(vec![
            rule("[err].*", Kind::Error),
            rule("下载", Kind::Success),
            rule("ss", Kind::Warning),
            rule("SSH", Kind::Success),
        ])
        .unwrap();
        let line = "😀[ERR].* 42 下载 ssh";
        assert_eq!(
            m.matches(line)
                .map(|(r, k)| (&line[r], k))
                .collect::<Vec<_>>(),
            vec![
                ("[ERR].*", Kind::Error),
                ("下载", Kind::Success),
                ("ssh", Kind::Success)
            ]
        );
        assert_eq!(m.matches("[err] x").count(), 0);
        assert_eq!(m.matches(&"ssh ".repeat(100)).count(), 64);
        assert!(matches!(
            Matcher::new(vec![
                rule("ſtart", Kind::Error),
                rule("Start", Kind::Warning)
            ]),
            Err(Error::Duplicate)
        ));
        assert!(matches!(
            Matcher::new(vec![rule(" a", Kind::Error)]),
            Err(Error::Text)
        ));
        assert!(matches!(
            Matcher::new(vec![rule("\u{1b}", Kind::Error)]),
            Err(Error::Text)
        ));
        assert!(matches!(
            Matcher::new(vec![rule(&"😀".repeat(33), Kind::Error)]),
            Err(Error::Text)
        ));
    }
    #[test]
    fn actual_terminal_render_copy_wide_combining_ansi_and_cursor_unchanged() {
        let mut t = Terminal::new(Viewport::new(64, 3));
        t.feed(
            "下载 e\u{301} SSH \x1b[31mSSH\x1b[0m \x1b[44mSSH\x1b[0m \x1b[8mSSH\x1b[0m".as_bytes(),
        );
        let f = t.frame();
        let m = Matcher::new(vec![
            rule("下载", Kind::Success),
            rule("e", Kind::Warning),
            rule("ssh", Kind::Error),
        ])
        .unwrap();
        let row = f.keyword_row(0, &m).unwrap();
        let fg = color(Kind::Success, f.default_background);
        assert_eq!(
            row.iter().find(|r| r.foreground == Some(fg)).unwrap().text,
            "下载"
        );
        assert_eq!(
            row.iter()
                .find(|r| r.foreground == Some(fg))
                .unwrap()
                .columns,
            4
        );
        assert_eq!(
            row.iter()
                .filter(|r| r.foreground == Some(color(Kind::Error, f.default_background)))
                .map(|r| r.text.as_str())
                .collect::<Vec<_>>(),
            vec!["SSH"]
        );
        assert!(
            !row.iter()
                .any(|r| r.foreground == Some(color(Kind::Warning, f.default_background)))
        );
        assert_eq!(
            row.iter().map(|r| r.columns).sum::<usize>(),
            f.rows[0].iter().map(|r| r.columns).sum::<usize>()
        );
        assert_eq!(
            row.iter().map(|r| r.text.as_str()).collect::<String>(),
            f.rows[0]
                .iter()
                .map(|r| r.text.as_str())
                .collect::<String>()
        );
        assert_eq!(
            f.selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 3 })
                .as_deref(),
            Some("下载")
        );
        assert_eq!(
            row.iter()
                .filter(|r| r.cursor)
                .map(|r| r.columns)
                .sum::<usize>(),
            f.rows[0]
                .iter()
                .filter(|r| r.cursor)
                .map(|r| r.columns)
                .sum::<usize>()
        );
    }
    #[test]
    fn contrast_and_independent_matchers() {
        assert_eq!(color(Kind::Error, [0x77; 3]), [0; 3]);
        assert_eq!(color(Kind::Error, [0x11; 3]), [0xfc, 0xa5, 0xa5]);
        assert_eq!(color(Kind::Error, [255; 3]), [0xb9, 0x1c, 0x1c]);
        let mut t = Terminal::new(Viewport::new(20, 3));
        t.feed(b"SSH");
        let frame = t.frame();
        assert!(
            frame
                .keyword_row(0, &Matcher::new(vec![rule("ssh", Kind::Success)]).unwrap())
                .is_some()
        );
        assert!(
            frame
                .keyword_row(0, &Matcher::new(vec![]).unwrap())
                .is_none()
        );
    }
}
