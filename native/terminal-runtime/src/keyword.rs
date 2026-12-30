//! Temporary per-SSH-generation keyword renderer. Ported from the fixed
//! Tauri terminalKeywordRules.ts / semantic cell mapping, using Rust regex
//! with escaped literals. Render only: no terminal output/copy mutation.
use crate::{Frame, Run};
use regex::{Regex, RegexBuilder, escape};
use std::{ops::Range, sync::OnceLock};

pub const MAX_RULES: usize = 24;
pub const MAX_UTF16: usize = 64;
const MAX_MATCHES: usize = 64;
const MAX_CELLS: usize = 4096;
const MAX_LINE_BYTES: usize = 64 * 1024;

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

// Fixed Tauri terminalSemanticHighlight.ts priorities and syntax. Rust regex
// has no lookbehind, so standalone numbers use explicit neighboring bytes.
// ASCII word boundaries deliberately mirror JavaScript without the /u flag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Builtin {
    Url,
    Date,
    Ip,
    Version,
    Number,
}
impl Builtin {
    fn priority(self) -> u8 {
        match self {
            Self::Url => 100,
            Self::Date => 90,
            Self::Ip => 80,
            Self::Version => 70,
            Self::Number => 10,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TokenKind {
    Keyword(Kind),
    Builtin(Builtin),
}
impl TokenKind {
    fn priority(self) -> u8 {
        match self {
            Self::Keyword(_) => 110,
            Self::Builtin(k) => k.priority(),
        }
    }
    fn rgb(self, background: [u8; 3]) -> [u8; 3] {
        match self {
            Self::Keyword(k) => color(k, background),
            Self::Builtin(k) => builtin_color(k, background),
        }
    }
}

fn builtin_regexes() -> &'static [(Builtin, Regex)] {
    static MATCHERS: OnceLock<Vec<(Builtin, Regex)>> = OnceLock::new();
    MATCHERS.get_or_init(|| [
        (Builtin::Url, r#"(?-u:\b)(?i-u:https?)://[^\s\u{feff}<>"'\x60]+"#),
        (Builtin::Date, r"(?-u:\b)(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)[\s\u{feff}]+(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)[\s\u{feff}]+[0-9]{1,2}[\s\u{feff}]+[0-9]{2}:[0-9]{2}(?::[0-9]{2})?[\s\u{feff}]+[0-9]{4}(?-u:\b)"),
        (Builtin::Ip, r"(?-u:\b)(?:(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])\.){3}(?:25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])(?::(?:6553[0-5]|655[0-2][0-9]|65[0-4][0-9]{2}|6[0-4][0-9]{3}|[1-5]?[0-9]{1,4}))?(?-u:\b)"),
        (Builtin::Version, r"(?-u:\b)[0-9]+(?:\.[0-9]+){2,}(?:[-+][A-Za-z0-9]+(?:\.[A-Za-z0-9]+)*)?(?-u:\b)"),
        (Builtin::Number, r"[0-9]+"),
    ].into_iter().map(|(k,s)|(k,Regex::new(s).expect("fixed semantic regex"))).collect())
}

fn number_neighbor(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')
}
fn trim_token(text: &str, span: Range<usize>) -> Range<usize> {
    let mut start = span.start;
    let mut end = span.end;
    let bytes = text.as_bytes();
    while start < end && matches!(bytes[start], b'(' | b'[' | b'{' | b'<' | b'"' | b'\'') {
        start += 1;
    }
    while end > start
        && matches!(
            bytes[end - 1],
            b']' | b')' | b',' | b'.' | b';' | b'!' | b'?' | b':' | b'"' | b'\''
        )
    {
        end -= 1;
    }
    start..end
}

fn semantic_matches(
    text: &str,
    matcher: Option<&Matcher>,
    builtins: bool,
) -> Vec<(Range<usize>, TokenKind)> {
    // Limit candidates by visible cell and byte bounds before regex work.
    // Each built-in matcher has at most MAX_CELLS candidates per bounded row.
    if text.len() > MAX_LINE_BYTES {
        return Vec::new();
    }
    let mut matches = Vec::new();
    if let Some(matcher) = matcher {
        matches.extend(
            matcher
                .matches(text)
                .map(|(span, kind)| (span, TokenKind::Keyword(kind))),
        );
    }
    if builtins {
        for &(kind, ref regex) in builtin_regexes() {
            for found in regex.find_iter(text).take(MAX_CELLS) {
                let r = found.range();
                if kind == Builtin::Number
                    && (r
                        .start
                        .checked_sub(1)
                        .and_then(|p| text.as_bytes().get(p))
                        .is_some_and(|b| number_neighbor(*b))
                        || text
                            .as_bytes()
                            .get(r.end)
                            .is_some_and(|b| number_neighbor(*b)))
                {
                    continue;
                }
                let span = trim_token(text, r);
                if !span.is_empty() {
                    matches.push((span, TokenKind::Builtin(kind)));
                }
            }
        }
    }
    // Tauri resolves textual overlaps prior to checking ANSI cell eligibility.
    // Compare UTF-16 lengths (JS string length), then earlier start.
    let mut weighted: Vec<_> = matches
        .into_iter()
        .map(|(r, k)| {
            let len = text[r.clone()].encode_utf16().count();
            (r, k, len)
        })
        .collect();
    weighted.sort_by_key(|(r, k, len)| {
        (
            std::cmp::Reverse(k.priority()),
            std::cmp::Reverse(*len),
            r.start,
        )
    });
    if weighted.is_empty() {
        return Vec::new();
    }
    let mut occupied = vec![false; text.len()];
    let mut selected = Vec::new();
    for (r, k, _) in weighted {
        if occupied[r.clone()].iter().any(|b| *b) {
            continue;
        }
        occupied[r.clone()].fill(true);
        selected.push((r, k));
    }
    selected.sort_by_key(|(r, _)| r.start);
    selected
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
fn builtin_color(kind: Builtin, background: [u8; 3]) -> [u8; 3] {
    // Tauri chooses builtin palette at luminance 0.52; only explicit
    // severity keywords use the separate 4.5 contrast adjustment.
    let light = luminance(background) >= 0.52;
    match (kind, light) {
        (Builtin::Date, false) => [0x22, 0xc5, 0x5e],
        (Builtin::Ip, false) => [0xc0, 0x84, 0xfc],
        (Builtin::Number, false) => [0x38, 0xbd, 0xf8],
        (Builtin::Url, false) => [0xf5, 0x9e, 0x0b],
        (Builtin::Version, false) => [0x22, 0xd3, 0xee],
        (Builtin::Date, true) => [0x15, 0x80, 0x3d],
        (Builtin::Ip, true) => [0x7c, 0x3a, 0xed],
        (Builtin::Number, true) => [0x02, 0x84, 0xc7],
        (Builtin::Url, true) => [0xd9, 0x77, 0x06],
        (Builtin::Version, true) => [0x08, 0x91, 0xb2],
    }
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
        self.overlay_row(row, Some(matcher), false)
    }

    /// Built-in semantic overlay with explicit per-owner keyword priority.
    /// No mutation and no styling on alternate-screen/full-screen apps.
    pub fn semantic_row(&self, row: usize, matcher: Option<&Matcher>) -> Option<Vec<Run>> {
        self.overlay_row(row, matcher, true)
    }
    fn overlay_row(
        &self,
        row: usize,
        matcher: Option<&Matcher>,
        builtins: bool,
    ) -> Option<Vec<Run>> {
        let copy = self.copy_rows.get(row)?;
        let runs = self.rows.get(row)?;
        if self.alternate_screen
            || copy.starts.is_empty()
            || copy.starts.len() > MAX_CELLS
            || copy.text.len() > MAX_LINE_BYTES
            || (!builtins && matcher.is_none_or(|m| m.rules.is_empty()))
        {
            return None;
        }
        let mut colors = vec![None; copy.starts.len()];
        let trimmed = copy.text.trim_end();
        for (span, kind) in semantic_matches(trimmed, matcher, builtins) {
            let eligible = match kind {
                TokenKind::Keyword(_) => &copy.keyword_eligible,
                TokenKind::Builtin(_) => &copy.semantic_eligible,
            };
            let start = copy.starts.partition_point(|v| (*v as usize) < span.start);
            let end = copy.starts.partition_point(|v| (*v as usize) < span.end);
            if start >= end
                || copy.starts.get(start).copied().map(|v| v as usize) != Some(span.start)
                || copy
                    .starts
                    .get(end)
                    .map_or(copy.text.len(), |v| *v as usize)
                    != span.end
                || !eligible.get(start..end)?.iter().all(|v| *v)
            {
                continue;
            }
            // A whole wide/combining cell must be covered, and every cell of
            // the literal eligible, not a partially recolored ANSI token.
            colors[start..end].fill(Some(kind.rgb(self.default_background)));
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
    fn builtins_match_fixed_tauri_overlap_trim_and_number_boundaries() {
        use Builtin::*;
        let line = "https://127.0.0.1:443/a-1), Mon Jan 1 00:00:00 2024 192.168.0.1:65535 1.2.3-beta.1 42 foo42 -12 1.2 200:3";
        let got = semantic_matches(line, None, true)
            .into_iter()
            .map(|(r, k)| (&line[r], k))
            .collect::<Vec<_>>();
        assert_eq!(
            got,
            vec![
                ("https://127.0.0.1:443/a-1", TokenKind::Builtin(Url)),
                ("Mon Jan 1 00:00:00 2024", TokenKind::Builtin(Date)),
                ("192.168.0.1:65535", TokenKind::Builtin(Ip)),
                ("1.2.3-beta.1", TokenKind::Builtin(Version)),
                ("42", TokenKind::Builtin(Number)),
            ]
        );
        // JS word boundary is ASCII; a Chinese neighbor does not turn
        // an otherwise standalone decimal into a JS word.
        let line = "雪42 http://a.invalid/x! 01.2.3.4 10.20.30.40:65536";
        let got = semantic_matches(line, None, true)
            .into_iter()
            .map(|(r, k)| (&line[r], k))
            .collect::<Vec<_>>();
        assert_eq!(
            got,
            vec![
                ("42", TokenKind::Builtin(Number)),
                ("http://a.invalid/x", TokenKind::Builtin(Url)),
                ("01.2.3.4", TokenKind::Builtin(Version)),
                ("10.20.30.40", TokenKind::Builtin(Ip)),
            ]
        );
        let text = "https://127.0.0.1:443/a";
        let kw = Matcher::new(vec![rule("127.0.0.1", Kind::Warning)]).unwrap();
        let matches = semantic_matches(text, Some(&kw), true);
        assert_eq!(matches.len(), 1);
        assert_eq!(&text[matches[0].0.clone()], "127.0.0.1");
        assert_eq!(matches[0].1, TokenKind::Keyword(Kind::Warning));
        assert!(semantic_matches(&"1 ".repeat(MAX_LINE_BYTES), None, true).is_empty());
    }

    #[test]
    fn real_frame_semantic_colors_preserve_ansi_background_geometry_and_copy() {
        let mut t = Terminal::new(Viewport::new(110, 3));
        t.feed("42 \x1b[31m42\x1b[0m \x1b[44m42\x1b[0m \x1b[7m42\x1b[0m \x1b[8m42\x1b[0m 4\u{301} https://example.invalid/雪".as_bytes());
        let f = t.frame();
        let line = f.rows[0]
            .iter()
            .map(|r| r.text.as_str())
            .collect::<String>();
        let initial_copy =
            f.selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 109 });
        let rows = f.semantic_row(0, None).unwrap();
        let num = builtin_color(Builtin::Number, f.default_background);
        let url = builtin_color(Builtin::Url, f.default_background);
        let numbers = rows
            .iter()
            .filter(|r| r.foreground == Some(num))
            .collect::<Vec<_>>();
        assert_eq!(
            numbers.len(),
            2,
            "only whole default-foreground numbers; ANSI FG/inverse/hidden/partial combining excluded"
        );
        assert!(numbers.iter().all(|r| r.text == "42"));
        assert_eq!(numbers.iter().filter(|r| r.background.is_some()).count(), 1);
        let unicode_url = rows.iter().find(|r| r.foreground == Some(url)).unwrap();
        assert_eq!(unicode_url.text, "https://example.invalid/雪");
        assert_eq!(unicode_url.columns, unicode_url.text.chars().count() + 1);
        assert_eq!(
            rows.iter().map(|r| r.columns).sum::<usize>(),
            f.rows[0].iter().map(|r| r.columns).sum::<usize>()
        );
        assert_eq!(
            rows.iter().map(|r| r.text.as_str()).collect::<String>(),
            line
        );
        assert_eq!(
            f.selected_text(CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 109 }),
            initial_copy
        );
        assert_eq!(
            rows.iter().filter(|r| r.cursor).collect::<Vec<_>>(),
            f.rows[0].iter().filter(|r| r.cursor).collect::<Vec<_>>()
        );
        let kw = Matcher::new(vec![rule("42", Kind::Error)]).unwrap();
        let styled = f.semantic_row(0, Some(&kw)).unwrap();
        assert_eq!(
            styled
                .iter()
                .filter(|r| r.foreground == Some(color(Kind::Error, f.default_background)))
                .count(),
            1,
            "keyword requires default background, unlike semantic builtins"
        );
        assert!(!styled.iter().any(|r| r.foreground == Some(num)));
    }

    #[test]
    fn real_frame_alternate_screen_and_cursor_inherit_no_semantic_override() {
        let mut t = Terminal::new(Viewport::new(24, 3));
        t.feed(b"42 1.2.3\x1b[1;2H");
        let f = t.frame();
        let row = f.semantic_row(0, None).unwrap();
        let orig_cursor = f.rows[0].iter().find(|r| r.cursor).unwrap();
        let styled_cursor = row.iter().find(|r| r.cursor).unwrap();
        assert_eq!(orig_cursor, styled_cursor);
        let kw = Matcher::new(vec![rule("42", Kind::Success)]).unwrap();
        t.feed(b"\x1b[?1049h42 http://a.invalid");
        let alt = t.frame();
        assert!(alt.semantic_row(0, Some(&kw)).is_none());
        assert!(alt.keyword_row(0, &kw).is_none());
        t.feed(b"\x1b[?1049l");
        let restored = t.frame();
        assert!(restored.semantic_row(0, None).is_some());
        // Exact source palette threshold differs from severity contrast.
        assert_eq!(
            builtin_color(Builtin::Number, [0xbe; 3]),
            [0x38, 0xbd, 0xf8]
        );
        assert_eq!(
            builtin_color(Builtin::Number, [0xc0; 3]),
            [0x02, 0x84, 0xc7]
        );
        assert_eq!(color(Kind::Error, [0x77; 3]), [0; 3]);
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
