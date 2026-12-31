use dprint_plugin_json::configuration::{ConfigurationBuilder, TrailingCommaKind};
use jsonc_parser::{
    CollectOptions, ParseOptions, Scanner, ScannerOptions, parse_to_ast, tokens::Token,
};
use std::path::Path;

const MAX_BYTES: usize = 1024 * 1024;
const MAX_TOKENS: usize = 32_768;
const MAX_DEPTH: usize = 64;
const INVALID: &str = "JSON 格式不合法；草稿未改变。";
const LIMIT: &str = "JSON 文本过大、嵌套过深或项目数过多；草稿未改变。";
const TOKEN_CHANGE: &str = "格式化结果非纯空白改变；草稿未改变。";

fn json_space(gap: &str) -> bool {
    gap.bytes()
        .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
struct LexToken<'a> {
    raw: &'a str,
    comment: bool,
    newline_before: bool,
}

fn scan_json(text: &str, jsonc: bool) -> Result<Vec<LexToken<'_>>, &'static str> {
    if text.len() > MAX_BYTES || text.contains('\0') {
        return Err(LIMIT);
    }
    let opts = ScannerOptions {
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    };
    let mut scan = Scanner::new(text, &opts);
    let mut tokens = Vec::new();
    let mut prev_end = 0;
    let mut depth = 0usize;
    while let Some(token) = scan.scan().map_err(|_| INVALID)? {
        let start = scan.token_start();
        let end = scan.token_end();
        let gap = text.get(prev_end..start).ok_or(INVALID)?;
        let raw = text.get(start..end).ok_or(INVALID)?;
        let comment = matches!(&token, Token::CommentLine(_) | Token::CommentBlock(_));
        if !json_space(gap)
            || raw.is_empty()
            || raw
                .bytes()
                .any(|b| b < 0x20 && !(comment && jsonc && matches!(b, b'\n' | b'\t')))
        {
            return Err(INVALID);
        }
        match token {
            Token::OpenBrace | Token::OpenBracket => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(LIMIT);
                }
            }
            Token::CloseBrace | Token::CloseBracket => {
                depth = depth.checked_sub(1).ok_or(INVALID)?;
            }
            Token::CommentLine(_) | Token::CommentBlock(_) if !jsonc => return Err(INVALID),
            Token::Word(_) => return Err(INVALID),
            _ => {}
        }
        if tokens.len() >= MAX_TOKENS {
            return Err(LIMIT);
        }
        tokens.push(LexToken {
            raw,
            comment,
            newline_before: gap.contains('\n'),
        });
        prev_end = end;
    }
    if tokens.is_empty() || depth != 0 || !json_space(&text[prev_end..]) {
        return Err(INVALID);
    }
    let options = ParseOptions {
        allow_comments: jsonc,
        allow_loose_object_property_names: false,
        allow_trailing_commas: jsonc,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    };
    let ast = parse_to_ast(text, &CollectOptions::default(), &options).map_err(|_| INVALID)?;
    if ast.value.is_none() {
        return Err(INVALID);
    }
    Ok(tokens)
}
#[derive(PartialEq, Eq, Debug)]
struct JsoncShape<'a> {
    raw: Vec<&'a str>,
    comment_anchors: Vec<(usize, bool, bool)>,
}
fn jsonc_shape(text: &str) -> Result<JsoncShape<'_>, &'static str> {
    let tokens = scan_json(text, true)?;
    let anchors = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.comment)
        .map(|(i, t)| {
            (
                i,
                t.newline_before,
                tokens
                    .get(i + 1)
                    .map_or(text.ends_with('\n'), |next| next.newline_before),
            )
        })
        .collect();
    Ok(JsoncShape {
        raw: tokens.iter().map(|t| t.raw).collect(),
        comment_anchors: anchors,
    })
}

/// JSONC permits comments and trailing commas, but preserves every raw
/// token and each comment's line relationship to adjacent tokens.
pub(crate) fn format_jsonc(text: &str) -> Result<Option<String>, &'static str> {
    if text.contains('\r') || text.starts_with('\u{feff}') {
        return Err(INVALID);
    }
    let before = jsonc_shape(text)?;
    let config = ConfigurationBuilder::new()
        .indent_width(2)
        .line_width(100)
        .use_tabs(false)
        .trailing_commas(TrailingCommaKind::Maintain)
        .build();
    let Some(mut formatted) =
        dprint_plugin_json::format_text(Path::new("document.jsonc"), text, &config)
            .map_err(|_| INVALID)?
    else {
        return Ok(None);
    };
    if formatted.len() > MAX_BYTES || formatted.contains(['\r', '\0']) {
        return Err(LIMIT);
    }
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
    if jsonc_shape(&formatted)? != before {
        return Err(TOKEN_CHANGE);
    }
    Ok((formatted != text).then_some(formatted))
}

#[cfg(test)]
mod jsonc_tests {
    use super::*;
    #[test]
    fn comments_trailing_commas_and_duplicate_tokens_are_guarded() {
        let source = "{\n// keep this\n\"a\":1,\"a\":2,\n}\n";
        let out = format_jsonc(source)
            .unwrap()
            .expect("ordinary JSONC format");
        assert_eq!(jsonc_shape(source).unwrap(), jsonc_shape(&out).unwrap());
        assert_eq!(format_jsonc(&out).unwrap(), None);
        assert_ne!(
            jsonc_shape("{\"a\":1, /* note */ \"b\":2}").unwrap(),
            jsonc_shape("{\"a\":1,\n /* note */ \"b\":2}").unwrap()
        );
        assert!(session_core::editor_format::format_json(source).is_err());
        assert!(format_jsonc("{foo:2}").is_err());
    }
}
