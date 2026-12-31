//! Plain HTML formatting with independent WHATWG parse and raw lexical guard.
//! markup_fmt supplies the formatter; quick-xml is a deliberately conservative
//! lexical check, NOT the HTML parser; html5ever builds the authoritative tree.
//! Inter-tag text, raw script/style/RCDATA, comments and entity spellings
//! remain exact. If a full pretty-print changes text, retain only verified
//! opening-tag layout improvements and revalidate the final reconstruction.
use html5ever::{ParseOpts, QualName, parse_document, parse_fragment, tendril::TendrilSink};
use markup_fmt::{
    Language,
    config::{DoctypeKeywordCase, FormatOptions, Quotes, WhitespaceSensitivity},
};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};
use std::ops::Range;

const MAX: usize = 128 * 1024;
const MAX_NODES: usize = 4096;
const MAX_DEPTH: usize = 64;
const INVALID: &str = "HTML 语法错误或超出保守支持范围；草稿未改变。";
const LIMIT: &str = "HTML 超过格式化资源限制；草稿未改变。";
const DIFFERENT: &str = "无法确认 HTML 文本、属性和文档结构保持一致；草稿未改变。";

type RawAttrs = Vec<(Vec<u8>, Vec<u8>)>;

#[derive(Debug, PartialEq, Eq)]
struct Tag {
    name: Vec<u8>,
    attrs: RawAttrs,
    empty: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Signature<'s> {
    Start(Tag),
    // Every byte outside an opening tag must remain exactly as received.
    Raw(&'s str),
}

struct EventSpan<'s> {
    span: Range<usize>,
    sig: Signature<'s>,
}

struct Lex<'s> {
    events: Vec<EventSpan<'s>>,
    document: bool,
}

fn bounded(source: &str) -> Result<(), &'static str> {
    if source.len() > MAX
        || source.contains(['\0', '\r'])
        || source.starts_with('\u{feff}')
        || source
            .bytes()
            .filter(|&b| b == b'<')
            .take(MAX_NODES + 1)
            .count()
            > MAX_NODES
    {
        return Err(LIMIT);
    }
    Ok(())
}

fn tag(raw: &str, token: &BytesStart<'_>, empty: bool) -> Result<Tag, &'static str> {
    // Confirm the library's byte-position range corresponds exactly to the
    // opening-tag token before it can ever be used for reconstruction.
    let inner = raw
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix(if empty { "/>" } else { ">" }))
        .ok_or(DIFFERENT)?;
    if inner.as_bytes() != &**token {
        return Err(DIFFERENT);
    }
    let name = token.name().as_ref().to_vec();
    // Explicitly refuse context-sensitive foreign/template/legacy dialects
    // that the independent lexical subset cannot reliably reconcile.
    if name.is_empty()
        || [
            b"svg".as_slice(),
            b"math",
            b"template",
            b"noscript",
            b"plaintext",
            b"xmp",
            b"iframe",
            b"noembed",
            b"noframes",
        ]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
    {
        return Err(INVALID);
    }
    let mut attrs: RawAttrs = Vec::new();
    for attr in token.html_attributes().with_checks(true) {
        let attr = attr.map_err(|_| INVALID)?;
        let key = attr.key.as_ref();
        // HTML duplicate comparison is ASCII case-insensitive.
        if attrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
            return Err(INVALID);
        }
        // Never decode/normalize value here. Preserve raw escaped spelling,
        // case and exact attribute order. Quote delimiters may change only
        // if both raw value and WHATWG parsed value remain identical.
        attrs.push((key.to_vec(), attr.value.into_owned()));
    }
    Ok(Tag { name, attrs, empty })
}

fn lex(source: &str) -> Result<Lex<'_>, &'static str> {
    bounded(source)?;
    let mut reader = Reader::from_str(source);
    let config = reader.config_mut();
    config.check_end_names = false; // HTML void tags/omitted closures are not XML
    config.allow_unmatched_ends = true; // the real HTML tree builder checks errors
    config.trim_text(false);
    config.expand_empty_elements = false;
    config.allow_dangling_amp = true;
    let mut events = Vec::new();
    let mut document = false;
    let mut cursor = 0usize;
    loop {
        let event = reader.read_event().map_err(|_| INVALID)?;
        let end = usize::try_from(reader.buffer_position()).map_err(|_| LIMIT)?;
        if matches!(event, Event::Eof) {
            if cursor != source.len() || end != cursor {
                return Err(DIFFERENT);
            }
            break;
        }
        let raw = source.get(cursor..end).ok_or(DIFFERENT)?;
        if raw.is_empty() || events.len() >= MAX_NODES {
            return Err(LIMIT);
        }
        let sig = match event {
            Event::Start(t) => Signature::Start(tag(raw, &t, false)?),
            Event::Empty(t) => Signature::Start(tag(raw, &t, true)?),
            Event::DocType(_) => {
                // No XML DTD, external entity declaration or dialect loading.
                if !raw.eq_ignore_ascii_case("<!doctype html>") {
                    return Err(INVALID);
                }
                document = true;
                Signature::Raw(raw)
            }
            Event::End(_) | Event::Text(_) | Event::GeneralRef(_) | Event::Comment(_) => {
                Signature::Raw(raw)
            }
            _ => return Err(INVALID),
        };
        if let Signature::Start(t) = &sig {
            document |= [b"html".as_slice(), b"head", b"body"]
                .iter()
                .any(|name| t.name.eq_ignore_ascii_case(name));
        }
        events.push(EventSpan {
            span: cursor..end,
            sig,
        });
        cursor = end;
    }
    Ok(Lex { events, document })
}

fn checked_dom(source: &str, document: bool) -> Result<RcDom, &'static str> {
    let mut opts = ParseOpts::default();
    opts.tokenizer.exact_errors = true;
    opts.tree_builder.exact_errors = true;
    // This parser builds a static tree only; it cannot execute scripts.
    // noscript is rejected in the lexical gate because its context varies.
    opts.tree_builder.scripting_enabled = true;
    let dom = if document {
        parse_document(RcDom::default(), opts).one(source)
    } else {
        let context = QualName::new(None, "http://www.w3.org/1999/xhtml".into(), "div".into());
        parse_fragment(RcDom::default(), opts, context, Vec::new()).one(source)
    };
    if !dom.errors.is_empty() {
        return Err(INVALID);
    }
    Ok(dom)
}

fn same_node(
    a: &Handle,
    b: &Handle,
    depth: usize,
    count: &mut usize,
) -> Result<bool, &'static str> {
    *count += 1;
    if depth > MAX_DEPTH || *count > MAX_NODES {
        return Err(LIMIT);
    }
    let equal = match (&a.data, &b.data) {
        (NodeData::Document, NodeData::Document) => true,
        (
            NodeData::Doctype {
                name: an,
                public_id: ap,
                system_id: asys,
            },
            NodeData::Doctype {
                name: bn,
                public_id: bp,
                system_id: bsys,
            },
        ) => an == bn && ap == bp && asys == bsys,
        (NodeData::Text { contents: a }, NodeData::Text { contents: b }) => {
            *a.borrow() == *b.borrow()
        }
        (NodeData::Comment { contents: a }, NodeData::Comment { contents: b }) => a == b,
        (
            NodeData::Element {
                name: na,
                attrs: aa,
                template_contents: ta,
                mathml_annotation_xml_integration_point: ma,
            },
            NodeData::Element {
                name: nb,
                attrs: ab,
                template_contents: tb,
                mathml_annotation_xml_integration_point: mb,
            },
        ) => {
            na == nb
                && *aa.borrow() == *ab.borrow()
                && ta.borrow().is_none()
                && tb.borrow().is_none()
                && ma == mb
        }
        _ => false,
    };
    if !equal {
        return Ok(false);
    }
    let ac = a.children.borrow();
    let bc = b.children.borrow();
    if ac.len() != bc.len() {
        return Ok(false);
    }
    for (x, y) in ac.iter().zip(bc.iter()) {
        if !same_node(x, y, depth + 1, count)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn equal_lex(a: &Lex<'_>, b: &Lex<'_>) -> bool {
    a.document == b.document
        && a.events
            .iter()
            .map(|e| &e.sig)
            .eq(b.events.iter().map(|e| &e.sig))
}

fn verify(old: &Lex<'_>, old_dom: &RcDom, candidate: &str) -> Result<bool, &'static str> {
    let new = lex(candidate)?;
    if !equal_lex(old, &new) {
        return Ok(false);
    }
    let dom = checked_dom(candidate, new.document)?;
    let mut count = 0;
    Ok(old_dom.quirks_mode == dom.quirks_mode
        && same_node(&old_dom.document, &dom.document, 0, &mut count)?)
}

fn opening_tags_only(
    original: &str,
    before: &Lex<'_>,
    formatted: &str,
) -> Result<String, &'static str> {
    let after = lex(formatted)?;
    if before.document != after.document {
        return Err(DIFFERENT);
    }
    // Align only exact ordered opening-tag identities; copy every other byte
    // directly from the original. Never carry formatter-altered text or an
    // unverified opening tag into the reconstruction.
    let left = before
        .events
        .iter()
        .filter(|e| matches!(&e.sig, Signature::Start(_)));
    let mut right = after
        .events
        .iter()
        .filter(|e| matches!(&e.sig, Signature::Start(_)));
    let mut out = String::with_capacity(original.len());
    let mut cursor = 0;
    for a in left {
        let b = right.next().ok_or(DIFFERENT)?;
        if a.sig != b.sig {
            return Err(DIFFERENT);
        }
        out.push_str(original.get(cursor..a.span.start).ok_or(DIFFERENT)?);
        out.push_str(formatted.get(b.span.clone()).ok_or(DIFFERENT)?);
        if out.len() > MAX {
            return Err(LIMIT);
        }
        cursor = a.span.end;
    }
    if right.next().is_some() {
        return Err(DIFFERENT);
    }
    out.push_str(original.get(cursor..).ok_or(DIFFERENT)?);
    bounded(&out)?;
    Ok(out)
}

pub(crate) fn format_html(source: &str) -> Result<Option<String>, &'static str> {
    let old = lex(source)?;
    let dom = checked_dom(source, old.document)?;
    // Also apply the depth/node bound even if the printer returns unchanged.
    let mut count = 0;
    if !same_node(&dom.document, &dom.document, 0, &mut count)? {
        return Err(DIFFERENT);
    }
    for quote in [Quotes::Double, Quotes::Single] {
        let mut options = FormatOptions::default();
        options.layout.print_width = 100;
        options.layout.indent_width = 2;
        options.language.whitespace_sensitivity = WhitespaceSensitivity::Strict;
        options.language.format_comments = false;
        options.language.doctype_keyword_case = DoctypeKeywordCase::Ignore;
        options.language.quotes = quote;
        // Embedded JS/CSS/attribute styles are never reformatted by an
        // external provider, interpreted, or loaded. Return exact source.
        let mut output =
            markup_fmt::format_text(source, Language::Html, &options, |code, _| Ok(code.into()))
                .map_err(|_| INVALID)?;
        let trailing = source.len() - source.trim_end_matches('\n').len();
        output.truncate(output.trim_end_matches('\n').len());
        if output.len().checked_add(trailing).is_none_or(|n| n > MAX) {
            return Err(LIMIT);
        }
        output.extend(std::iter::repeat_n('\n', trailing));
        if verify(&old, &dom, &output) == Ok(true) {
            return Ok((output != source).then_some(output));
        }
        // Useful conservative fallback: preserve exact text and original
        // inter-tag whitespace even if the full pretty-printer would reflow.
        if let Ok(tags) = opening_tags_only(source, &old, &output)
            && verify(&old, &dom, &tags) == Ok(true)
            && tags != source
        {
            return Ok(Some(tags));
        }
    }
    Err(DIFFERENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn equivalent(before: &str, after: &str) -> Result<bool, &'static str> {
        let old = lex(before)?;
        let dom = checked_dom(before, old.document)?;
        verify(&old, &dom, after)
    }

    #[test]
    fn ordinary_markup_changes_opening_tag_layout_without_text_changes() {
        let text =
            "<div  class=\"container\"  id=\"box\"><span>Hello</span> <span>world</span></div>\n";
        let output = format_html(text).unwrap().unwrap();
        assert_ne!(text, output);
        assert!(output.contains("Hello</span> <span>world"));
        assert!(equivalent(text, &output).unwrap());
        assert!(equivalent("<input  disabled name=x>", "<input disabled name=\"x\">").unwrap());
    }

    #[test]
    fn strict_guard_rejects_text_attribute_order_raw_content_and_recovery() {
        for (a, b) in [
            (
                "<span>a</span> <span>b</span>",
                "<span>a</span><span>b</span>",
            ),
            ("<pre> a\n  b</pre>", "<pre>a\n b</pre>"),
            ("<div x=\"a\" y=\"b\"></div>", "<div y=\"b\" x=\"a\"></div>"),
            ("<div title=\"a  b\"></div>", "<div title=\"a b\"></div>"),
            ("<script>let x = 1;</script>", "<script>let x=1;</script>"),
            (
                "<style>.x { color: red; }</style>",
                "<style>.x{color:red}</style>",
            ),
            (
                "<textarea>&amp; x</textarea>",
                "<textarea>&#38; x</textarea>",
            ),
            ("<!-- a --><p>A</p>", "<!-- b --><p>A</p>"),
            ("<p a=1 A=2>x</p>", "<p a=1>x</p>"),
            ("<div><p>x</div></p>", "<div><p>x</p></div>"),
        ] {
            assert_ne!(equivalent(a, b), Ok(true), "{a} -> {b}");
        }
    }

    #[test]
    fn markup_refusal_is_explicit_for_uncertain_syntax_and_resource_limits() {
        assert!(format_html("<div>").is_err());
        assert!(format_html("<svg><text>x</text></svg>").is_err());
        assert!(format_html("<noscript><p>x</p></noscript>").is_err());
        assert!(format_html(&"x".repeat(MAX + 1)).is_err());
    }
}
