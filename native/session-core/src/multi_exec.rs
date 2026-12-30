//! Explicit one-shot terminal text. These are queue receipts, never shell results.

pub const MAX_COMMAND_BYTES: usize = 4096;
pub const MAX_TARGETS: usize = 16;

/// Raw UTF-8 single-line text, with exactly one optional CR. Unlike Paste,
/// this mirrors Tauri's command-sender bytes, not bracketed paste. No shell
/// parsing, password handling, extra newline or implicit retry.
pub struct CommandText(Vec<u8>);

impl CommandText {
    pub fn new(text: &str, append_enter: bool) -> Option<Self> {
        if text.trim().is_empty()
            || text.len() > MAX_COMMAND_BYTES
            || text.chars().any(char::is_control)
            // Unicode line and paragraph separators are not control chars.
            || text.contains(['\u{2028}', '\u{2029}'])
        {
            return None;
        }
        let mut bytes = text.as_bytes().to_vec();
        if append_enter {
            bytes.push(b'\r');
        }
        Some(Self(bytes))
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueueReceipt {
    Queued,
    Stale,
    NotConnected,
    Full,
    Closed,
    InputBusy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_bytes_preserve_whitespace_and_utf8_only_optional_cr() {
        assert_eq!(
            CommandText::new("  echo 雪  ", false).unwrap().bytes(),
            "  echo 雪  ".as_bytes()
        );
        assert_eq!(
            CommandText::new("  echo 雪  ", true).unwrap().bytes(),
            "  echo 雪  \r".as_bytes()
        );
        for text in [
            "",
            "  ",
            "a\rb",
            "a\nb",
            "a\tb",
            "a\x1bb",
            "a\u{0085}b",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            assert!(CommandText::new(text, true).is_none());
        }
        assert!(CommandText::new(&"x".repeat(MAX_COMMAND_BYTES), true).is_some());
        assert!(CommandText::new(&"x".repeat(MAX_COMMAND_BYTES + 1), false).is_none());
    }
}
