use dprint_plugin_typescript::{
    FormatTextOptions,
    configuration::{
        ConfigurationBuilder, JsxClassNamesSortOrder, NamedTypeImportsExportsOrder, QuoteProps,
        QuoteStyle, Semicolons, SortOrder, UseParentheses,
    },
    dprint_swc_ext::{
        common::StartSourcePos,
        swc::common::{EqIgnoreSpan, Span},
    },
    format_text,
    parsing::{ParseOptions, ParsedSource, parse_program},
};
use std::{path::Path, sync::Arc};

const MAX_BYTES: usize = 128 * 1024; // deliberately lower than editor physical cap
const MAX_TOKENS: usize = 8192;
const MAX_PUNCT: usize = 4096;
const INVALID: &str = "JS/TS 语法错误或暂不支持；草稿未改变。";
const LIMIT: &str = "JS/TS 格式化超过保守资源限制；草稿未改变。";
const DIFFERENT: &str = "无法验证格式化前后语法结构和源字面量一致；草稿未改变。";

fn bounded(text: &str) -> Result<(), &'static str> {
    if text.len() > MAX_BYTES || text.contains(['\0', '\r']) || text.starts_with('\u{feff}') {
        return Err(LIMIT);
    }
    if text
        .bytes()
        .filter(|b| {
            matches!(
                b,
                b'(' | b')'
                    | b'{'
                    | b'}'
                    | b'['
                    | b']'
                    | b'!'
                    | b'~'
                    | b'?'
                    | b':'
                    | b'<'
                    | b'>'
                    | b'+'
                    | b'-'
            )
        })
        .take(MAX_PUNCT + 1)
        .count()
        > MAX_PUNCT
    {
        return Err(LIMIT);
    }
    Ok(())
}
fn parse(path: &Path, text: &str) -> Result<ParsedSource, &'static str> {
    bounded(text)?;
    let source = parse_program(ParseOptions {
        path,
        extension: None,
        text: Arc::from(text),
    })
    .map_err(|_| INVALID)?;
    if !source.diagnostics().is_empty() {
        return Err(INVALID);
    }
    if source.tokens().len() > MAX_TOKENS {
        return Err(LIMIT);
    }
    Ok(source)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Event<'a> {
    start: usize,
    end: usize,
    raw: &'a str,
    comment: bool,
}
fn event(text: &str, span: Span, comment: bool) -> Result<Event<'_>, &'static str> {
    let base = StartSourcePos::START_SOURCE_POS.as_byte_pos().0;
    let start = span.lo.0.checked_sub(base).ok_or(DIFFERENT)? as usize;
    let end = span.hi.0.checked_sub(base).ok_or(DIFFERENT)? as usize;
    let raw = text.get(start..end).ok_or(DIFFERENT)?;
    Ok(Event {
        start,
        end,
        raw,
        comment,
    })
}
fn events(source: &ParsedSource) -> Result<Vec<Event<'_>>, &'static str> {
    let text: &str = source.text();
    let mut out = Vec::new();
    for t in source.tokens() {
        let item = event(text, t.span, false)?;
        if !item.raw.is_empty() {
            out.push(item)
        }
    }
    for map in [
        source.comments().leading_map(),
        source.comments().trailing_map(),
    ] {
        for values in map.values() {
            for item in values {
                out.push(event(text, item.span, true)?);
            }
        }
    }
    out.sort_unstable_by_key(|e| (e.start, e.end, e.comment));
    out.dedup(); // same comment can be mapped twice, exact span dedup only
    if out.len() > MAX_TOKENS {
        return Err(LIMIT);
    }
    let mut prev = 0;
    for e in &out {
        // Every non-whitespace source byte accounted for. Conservative refusal
        // if Capturing misses token, shebang or overlaps from speculation.
        let gap = text.get(prev..e.start).ok_or(DIFFERENT)?;
        if !gap.chars().all(char::is_whitespace) {
            return Err(DIFFERENT);
        }
        prev = e.end;
    }
    if !text
        .get(prev..)
        .ok_or(DIFFERENT)?
        .chars()
        .all(char::is_whitespace)
    {
        return Err(DIFFERENT);
    }
    Ok(out)
}
#[derive(Debug, Eq, PartialEq)]
struct Shape<'a> {
    tokens: Vec<&'a str>,
    comments: Vec<CommentAnchor<'a>>,
}
#[derive(Debug, Eq, PartialEq)]
struct CommentAnchor<'a> {
    raw: &'a str,
    before: usize,
    prev_breaks: usize,
    next_breaks: usize,
}
fn shape(source: &ParsedSource) -> Result<Shape<'_>, &'static str> {
    let text: &str = source.text();
    let all = events(source)?;
    let retained: Vec<_> = all
        .iter()
        .enumerate()
        .filter(|(i, e)| {
            if e.comment || e.raw == ";" {
                return false;
            }
            // Only trailing-comma before close punctuation may disappear/appear.
            !(e.raw == ","
                && all[*i + 1..]
                    .iter()
                    .find(|r| !r.comment)
                    .is_some_and(|r| matches!(r.raw, ")" | "]" | "}")))
        })
        .map(|(_, e)| *e)
        .collect();
    // Logical line terminators, including U+2028/U+2029, O(n log n) anchors.
    let breaks: Vec<_> = text
        .char_indices()
        .filter(|(_, c)| matches!(c, '\n' | '\u{2028}' | '\u{2029}'))
        .map(|(i, _)| i)
        .collect();
    let count =
        |start, end| breaks.partition_point(|&p| p < end) - breaks.partition_point(|&p| p < start);
    let mut comments = Vec::new();
    for c in all.iter().filter(|e| e.comment) {
        // Source maps and source URLs are external position-sensitive tooling
        // metadata. Without updating the map, do not change the document.
        if c.raw.contains("sourceMappingURL") || c.raw.contains("sourceURL") {
            return Err(DIFFERENT);
        }
        let before = retained.partition_point(|e| e.end <= c.start);
        let previous = before.checked_sub(1).map_or(0, |i| retained[i].end);
        let next = retained.get(before).map_or(text.len(), |e| e.start);
        comments.push(CommentAnchor {
            raw: c.raw,
            before,
            prev_breaks: count(previous, c.start),
            next_breaks: count(c.end, next),
        });
    }
    Ok(Shape {
        tokens: retained.iter().map(|e| e.raw).collect(),
        comments,
    })
}
fn preserved(before: &ParsedSource, after: &ParsedSource) -> Result<bool, &'static str> {
    Ok(before.program().eq_ignore_span(after.program()) && shape(before)? == shape(after)?)
}
pub(crate) fn format_js_ts(text: &str, is_ts: bool) -> Result<Option<String>, &'static str> {
    format_js_family(text, if is_ts { "ts" } else { "js" })
}

pub(crate) fn format_js_family(
    text: &str,
    extension: &str,
) -> Result<Option<String>, &'static str> {
    let path = Path::new(match extension {
        "js" => "document.js",
        "mjs" => "document.mjs",
        "cjs" => "document.cjs",
        "jsx" => "document.jsx",
        "ts" => "document.ts",
        "tsx" => "document.tsx",
        _ => return Err(INVALID),
    });
    let before = parse(path, text)?;
    let _ = shape(&before)?;
    for quotes in [QuoteStyle::PreferDouble, QuoteStyle::PreferSingle] {
        let config = ConfigurationBuilder::new()
            .indent_width(2)
            .line_width(100)
            .use_tabs(false)
            .quote_style(quotes)
            .quote_props(QuoteProps::Preserve)
            .semicolons(Semicolons::Prefer)
            .arrow_function_use_parentheses(UseParentheses::Maintain)
            .module_sort_import_declarations(SortOrder::Maintain)
            .module_sort_export_declarations(SortOrder::Maintain)
            .import_declaration_sort_named_imports(SortOrder::Maintain)
            .export_declaration_sort_named_exports(SortOrder::Maintain)
            .import_declaration_sort_type_only_imports(NamedTypeImportsExportsOrder::Inline)
            .export_declaration_sort_type_only_exports(NamedTypeImportsExportsOrder::Inline)
            .jsx_sort_class_names(JsxClassNamesSortOrder::Maintain)
            .build();
        let Some(mut formatted) = format_text(FormatTextOptions {
            path,
            extension: None,
            text: Arc::from(text),
            config: &config,
            external_formatter: None,
            arena_pool: None,
        })
        .map_err(|_| INVALID)?
        else {
            return Ok(None);
        };
        let trailing = text.len() - text.trim_end_matches('\n').len();
        formatted.truncate(formatted.trim_end_matches('\n').len());
        if formatted
            .len()
            .checked_add(trailing)
            .is_none_or(|n| n > MAX_BYTES)
        {
            return Err(LIMIT);
        }
        formatted.extend(std::iter::repeat_n('\n', trailing));
        let after = parse(path, &formatted)?;
        if preserved(&before, &after)? {
            return Ok((formatted != text).then_some(formatted));
        }
    }
    Err(DIFFERENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(text: &str, ts: bool) -> String {
        let output = format_js_ts(text, ts)
            .expect("must format without semantic changes")
            .expect("ordinary unformatted fixture changes");
        let path = Path::new(if ts { "document.ts" } else { "document.js" });
        assert!(preserved(&parse(path, text).unwrap(), &parse(path, &output).unwrap()).unwrap());
        output
    }

    #[test]
    fn ordinary_js_ts_and_homogeneous_single_quote_sources_format() {
        let js = "const a={x:1,y:2};\nfunction f(a){return a+1;}\n";
        let ts = "interface A{foo:string;bar:number}\nconst a:A={foo:\"x\",bar:1};\n";
        assert_ne!(changed(js, false), js);
        assert_ne!(changed(ts, true), ts);
        let single = "const a={key:'v',second:'w'};\n";
        assert!(changed(single, false).contains("'v'"));
    }

    #[test]
    fn preserves_import_order_duplicate_object_keys_regex_and_tagged_templates() {
        let source = r#"import "z";
import "a";
import { z,a } from "m";
const o={a:1,a:2};
const r=/a+/g;const q=8/2;
const tagged=String.raw`a\n`;
"#;
        let formatted = changed(source, false);
        assert!(formatted.find("import \"z\"").unwrap() < formatted.find("import \"a\"").unwrap());
        assert!(formatted.contains("/a+/g"));
        assert!(formatted.contains(r#"a\n"#));
    }

    #[test]
    fn direct_semantic_guard_refuses_asi_import_raw_token_comment_and_array_hole_changes() {
        let path = Path::new("document.js");
        for (before, after) in [
            ("function f(){return\nx;}", "function f(){return x;}"),
            ("x\n++y", "x++\ny"),
            ("import \"z\";import \"a\";", "import \"a\";import \"z\";"),
            (r#"const a=String.raw`\n`;"#, r#"const a=String.raw`\x0a`;"#),
            ("const r=/a+/g;", "const r=/a*/g;"),
            ("const a=[1,,];", "const a=[1,];"),
            ("// keep\nconst a=1;", "const a=1;"),
            (
                "// @ts-expect-error\nconst a=1;",
                "// @ts-expect-error\n\nconst a=1;",
            ),
        ] {
            let before = parse(path, before).expect("valid source fixture");
            let after = parse(path, after).expect("valid candidate fixture");
            assert!(!preserved(&before, &after).unwrap_or(false));
        }
    }

    #[test]
    fn recovered_and_unfinished_syntax_is_never_accepted() {
        for (source, ts) in [
            ("const x=;", false),
            ("const x=\"missing", false),
            ("const x=`missing", false),
            ("const x=/missing", false),
            ("/*", false),
            ("const Methods { f: 1 };", true),
            ("interface X { value: string", true),
        ] {
            assert!(
                format_js_ts(source, ts).is_err(),
                "unexpected accepted {source:?}"
            );
        }
    }

    #[test]
    fn source_limits_and_mapped_comments_fail_closed() {
        assert!(format_js_ts(&" ".repeat(MAX_BYTES + 1), false).is_err());
        assert!(format_js_ts(&format!("const a={}1;", "!".repeat(MAX_PUNCT + 1)), false).is_err());
        assert!(format_js_ts("const a={x:1};\n//# sourceMappingURL=app.js.map\n", false).is_err());
    }
}

#[cfg(test)]
mod dialect_tests {
    use super::*;
    #[test]
    fn explicit_js_family_dialects_keep_ast_and_raw_tokens() {
        for (ext, source) in [
            ("mjs", "export const a={x:1,y:2};\n"),
            ("cjs", "module.exports={x:1,y:2};\n"),
            ("jsx", "const view=<div id=\"x\">{n+1}</div>;\n"),
            ("tsx", "const view=(x:number)=><div>{x+1}</div>;\n"),
        ] {
            let result = format_js_family(source, ext)
                .unwrap_or_else(|e| panic!("{ext}: {e}"))
                .expect("ordinary dialect should format");
            let name = format!("document.{ext}");
            let path = Path::new(&name);
            assert!(
                preserved(
                    &parse(path, source).unwrap(),
                    &parse(path, &result).unwrap()
                )
                .unwrap()
            );
        }
    }
}
