//! Strict JSON formatting for an already-open, normalized UTF-8 local draft.
//! Validate with the locked serde JSON parser, but do not deserialize into a
//! value or reserialize: preserve duplicate keys, order, numeric and string
//! lexemes, Unicode escapes, plus the exact trailing whitespace suffix.
use crate::sftp::TEXT_MAX_BYTES;
use serde::{Deserialize, de::IgnoredAny};

const INDENT: usize = 2;
const MAX_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FormatError {
    InvalidJson,
    Limit,
}
fn whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}
fn structural(byte: u8) -> bool {
    matches!(byte, b'{' | b'}' | b'[' | b']' | b',' | b':' | b'"')
}
fn append(output: &mut String, value: &str) -> Result<(), FormatError> {
    if value.len() > TEXT_MAX_BYTES.saturating_sub(output.len()) {
        return Err(FormatError::Limit);
    }
    output.push_str(value);
    Ok(())
}
fn newline(output: &mut String, depth: usize) -> Result<(), FormatError> {
    let spaces = depth.checked_mul(INDENT).ok_or(FormatError::Limit)?;
    if spaces + 1 > TEXT_MAX_BYTES.saturating_sub(output.len()) {
        return Err(FormatError::Limit);
    }
    output.push('\n');
    output.extend(std::iter::repeat_n(' ', spaces));
    Ok(())
}
fn skip_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while bytes.get(index).is_some_and(|byte| whitespace(*byte)) {
        index += 1;
    }
    index
}
fn string_end(bytes: &[u8], start: usize) -> Result<usize, FormatError> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'"' => return Ok(index + 1),
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
    Err(FormatError::InvalidJson)
}

/// `None` means already formatted, not a change/undo entry. Refuse any
/// invalid grammar, unsupported draft line endings or output beyond 1 MiB.
/// No filesystem, network, editor baseline, credentials or save operation.
pub fn format_json(input: &str) -> Result<Option<String>, FormatError> {
    if input.len() > TEXT_MAX_BYTES {
        return Err(FormatError::Limit);
    }
    // The editor owns BOM/CRLF normalization. Do not silently normalize raw
    // CR, NUL, or a BOM in this core action.
    if input.contains(['\r', '\0']) || input.starts_with('\u{feff}') {
        return Err(FormatError::InvalidJson);
    }
    // IgnoredAny validates grammar without converting lexemes to numbers,
    // collapsing duplicate keys, normalizing escapes, or allocating a Value.
    let mut de = serde_json::Deserializer::from_str(input);
    IgnoredAny::deserialize(&mut de).map_err(|_| FormatError::InvalidJson)?;
    de.end().map_err(|_| FormatError::InvalidJson)?;
    let meaningful = input.trim_end_matches([' ', '\t', '\n']);
    let tail = &input[meaningful.len()..];
    let bytes = meaningful.as_bytes();
    let mut out = String::new();
    out.try_reserve_exact(TEXT_MAX_BYTES)
        .map_err(|_| FormatError::Limit)?;
    let mut depth = 0usize;
    let mut index = 0usize;
    let mut previous = None;
    while index < bytes.len() {
        index = skip_whitespace(bytes, index);
        if index == bytes.len() {
            break;
        }
        let start = index;
        let token = bytes[index];
        match token {
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(FormatError::Limit);
                }
                index += 1;
                append(&mut out, &meaningful[start..index])?;
                let close = if token == b'{' { b'}' } else { b']' };
                if bytes.get(skip_whitespace(bytes, index)) != Some(&close) {
                    newline(&mut out, depth)?;
                }
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1).ok_or(FormatError::InvalidJson)?;
                let opening = if token == b'}' { b'{' } else { b'[' };
                if previous != Some(opening) {
                    newline(&mut out, depth)?;
                }
                index += 1;
                append(&mut out, &meaningful[start..index])?;
            }
            b',' => {
                index += 1;
                append(&mut out, ",")?;
                newline(&mut out, depth)?;
            }
            b':' => {
                index += 1;
                append(&mut out, ": ")?;
            }
            b'"' => {
                index = string_end(bytes, start)?;
                let lexeme = &meaningful[start..index];
                // IgnoredAny consumes hex escapes without requiring valid
                // Unicode scalar pairs. Validate the individual string as
                // UTF-8 text too (then discard decoded text); emit the original
                // raw lexeme unchanged, never the decoded string.
                serde_json::from_str::<String>(lexeme).map_err(|_| FormatError::InvalidJson)?;
                append(&mut out, lexeme)?;
            }
            _ => {
                // Validated primitive (number, true/false/null) without any
                // lexical transformation, including huge exponents, -0, etc.
                index += 1;
                while bytes
                    .get(index)
                    .is_some_and(|b| !whitespace(*b) && !structural(*b))
                {
                    index += 1;
                }
                append(&mut out, &meaningful[start..index])?;
            }
        }
        previous = Some(token);
    }
    if depth != 0 {
        return Err(FormatError::InvalidJson);
    }
    append(&mut out, tail)?;
    if out == input {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_json_format_preserves_duplicate_keys_order_numbers_strings_and_escapes() {
        let input = r#" { "z": -0, "a": [1.000e+009, 1e999999, {"x":"\u4E2D\\\"名","x":" a b\t "}],"z":18446744073709551616000000 }"#;
        let expected = concat!(
            "{\n  \"z\": -0,\n  \"a\": [\n    1.000e+009,\n    1e999999,\n    {\n",
            r#"      "x": "\u4E2D\\\"名","#,
            "\n",
            r#"      "x": " a b\t ""#,
            "\n    }\n  ],\n  \"z\": 18446744073709551616000000\n}"
        );
        let result = format_json(input).unwrap().unwrap();
        assert_eq!(result, expected);
        assert_eq!(format_json(&result), Ok(None));
    }
    #[test]
    fn strict_json_format_preserves_exact_tail_and_compact_empty_containers() {
        assert_eq!(
            format_json(" { \"a\": [ ], \"b\": { } }\t\n\n ")
                .unwrap()
                .unwrap(),
            "{\n  \"a\": [],\n  \"b\": {}\n}\t\n\n "
        );
        assert_eq!(format_json("  true\n").unwrap().unwrap(), "true\n");
        assert_eq!(format_json("null"), Ok(None));
        assert_eq!(format_json("{ }"), Ok(Some("{}".into())));
        assert_eq!(format_json("[ ]\n"), Ok(Some("[]\n".into())));
        assert_eq!(format_json(r#""a\t\n b""#), Ok(None));
        assert_eq!(format_json(r#""\uD83D\uDE00""#), Ok(None));
    }
    #[test]
    fn strict_json_format_invalid_draft_never_returns_partial_output() {
        for bad in [
            "",
            " ",
            "{",
            "[1,]",
            "{\"k\":1,}",
            "{\"k\" 1}",
            "true false",
            "{//comment\n\"x\":1}",
            "{/*comment*/\"x\":1}",
            "01",
            "1e",
            "NaN",
            "Infinity",
            r#""bad\q""#,
            r#""bad\u12x4""#,
            r#""\uD800""#,
            r#""\uDC00""#,
            "\"raw\nnewline\"",
            "\u{feff}{}",
            "{\r\n}",
            "\"\0\"",
            "[\u{00a0}]",
        ] {
            assert_eq!(format_json(bad), Err(FormatError::InvalidJson), "{bad:?}");
        }
    }
    #[test]
    fn strict_json_format_bounded_input_expansion_and_depth() {
        let too_long = " ".repeat(TEXT_MAX_BYTES + 1);
        assert_eq!(format_json(&too_long), Err(FormatError::Limit));
        let input = format!("[{}0]", "0,".repeat(TEXT_MAX_BYTES / 4));
        assert!(input.len() < TEXT_MAX_BYTES);
        assert_eq!(format_json(&input), Err(FormatError::Limit));
        let deep = format!(
            "{}0{}",
            "[".repeat(MAX_DEPTH + 1),
            "]".repeat(MAX_DEPTH + 1)
        );
        assert_eq!(format_json(&deep), Err(FormatError::Limit));
    }
}
