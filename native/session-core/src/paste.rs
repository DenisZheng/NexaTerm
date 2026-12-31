//! 只编码显式粘贴文本，不允许内容逃逸出括号式粘贴。
use crate::terminal_encoding::{CodecError, TerminalEncoding, TerminalText};
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paste {
    text: String,
    requires_bracketed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasteError {
    TooLarge,
    ControlCharacter,
    NeedsBracketedMode,
    InvalidPathToken,
    PathNeedsBracketedMode,
    EncodingText,
    LegacyRawBytes,
    LegacyPathUnsupported,
    LegacyOutputEnded,
}

impl PasteError {
    pub(crate) fn from_codec(error: CodecError) -> Self {
        match error {
            CodecError::InputTooLarge | CodecError::OutputLimit => Self::TooLarge,
            _ => Self::EncodingText,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "剪贴板文本超过 64 KiB，未发送。",
            Self::ControlCharacter => "剪贴板含不支持的控制字符，未发送。",
            Self::NeedsBracketedMode => "远端未启用括号式粘贴，多行或制表符未发送。",
            Self::InvalidPathToken => "路径含不支持的控制字符或分行符，未发送。",
            Self::PathNeedsBracketedMode => "远端未启用括号式粘贴，路径未发送。",
            Self::EncodingText => "文本无法无损编码为当前终端字符集，未发送。",
            Self::LegacyRawBytes => {
                "非 UTF-8 终端的原始输入仅接受 ASCII 字节；非 ASCII 请使用文本输入。"
            }
            Self::LegacyPathUnsupported => "非 UTF-8 终端暂不支持自动插入 SFTP 路径，未发送。",
            Self::LegacyOutputEnded => "远端终端输出已结束，本次输入未发送。",
        }
    }
}

impl Paste {
    pub fn new(text: String) -> Result<Option<Self>, PasteError> {
        if text.is_empty() {
            return Ok(None);
        }
        if text.len() > 64 * 1024 {
            return Err(PasteError::TooLarge);
        }
        if text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            return Err(PasteError::ControlCharacter);
        }
        Ok(Some(Self {
            text: text.replace("\r\n", "\n").replace('\r', "\n"),
            requires_bracketed: false,
        }))
    }

    /// The caller supplies an already quoted POSIX shell token. Unlike a regular
    /// clipboard paste, path insertion must never fall back to raw PTY input.
    pub fn path_token(text: String) -> Result<Option<Self>, PasteError> {
        if text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(PasteError::InvalidPathToken);
        }
        Ok(Self::new(text)?.map(|mut paste| {
            paste.requires_bracketed = true;
            paste
        }))
    }

    #[cfg(test)]
    pub(crate) fn encode(self, bracketed: bool) -> Result<Vec<u8>, PasteError> {
        self.encode_with_encoding(bracketed, TerminalEncoding::Utf8)
    }
    pub(crate) fn encode_with_encoding(
        self,
        bracketed: bool,
        encoding: TerminalEncoding,
    ) -> Result<Vec<u8>, PasteError> {
        // SFTP path tokens are not interactive text on a legacy filesystem.
        // Never guess their on-wire filename encoding.
        if self.requires_bracketed && encoding != TerminalEncoding::Utf8 {
            return Err(PasteError::LegacyPathUnsupported);
        }
        if !bracketed {
            if self.requires_bracketed {
                return Err(PasteError::PathNeedsBracketedMode);
            }
            if self.text.contains(['\n', '\t']) {
                return Err(PasteError::NeedsBracketedMode);
            }
        }
        // Strictly encode the entire payload BEFORE adding either raw
        // bracketed-paste delimiter, so failure sends zero bytes.
        let payload = encoding
            .encode_text(TerminalText::new(self.text).map_err(PasteError::from_codec)?)
            .map_err(PasteError::from_codec)?
            .into_bytes();
        if !bracketed {
            return Ok(payload);
        }
        let mut bytes = Vec::with_capacity(payload.len() + 12);
        bytes.extend_from_slice(b"\x1b[200~");
        bytes.extend(payload);
        bytes.extend_from_slice(b"\x1b[201~");
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pastes_only_safe_text_and_never_appends_enter() {
        let paste = |text: &str| Paste::new(text.into()).unwrap().unwrap();
        assert_eq!(paste("中文").encode(false).unwrap(), "中文".as_bytes());
        assert_eq!(
            paste("一\r\n二\r三\t").encode(true).unwrap(),
            "\x1b[200~一\n二\n三\t\x1b[201~".as_bytes()
        );
        assert_eq!(
            paste("a\r\nb").encode(false),
            Err(PasteError::NeedsBracketedMode)
        );
        assert_eq!(
            Paste::new("danger\x1b[201~".into()),
            Err(PasteError::ControlCharacter)
        );
        assert_eq!(Paste::new("a".repeat(65_537)), Err(PasteError::TooLarge));
    }

    #[test]
    fn strict_legacy_paste_payload_and_wrapper_are_atomic() {
        let paste = |text: &str| Paste::new(text.into()).unwrap().unwrap();
        assert_eq!(
            paste("你好")
                .encode_with_encoding(false, TerminalEncoding::Gbk)
                .unwrap(),
            [0xc4, 0xe3, 0xba, 0xc3]
        );
        assert_eq!(
            paste("你好\r\n")
                .encode_with_encoding(true, TerminalEncoding::Gbk)
                .unwrap(),
            b"\x1b[200~\xc4\xe3\xba\xc3\n\x1b[201~"
        );
        assert_eq!(
            paste("🙂").encode_with_encoding(true, TerminalEncoding::Gbk),
            Err(PasteError::EncodingText)
        );
        assert_eq!(
            paste("¥").encode_with_encoding(true, TerminalEncoding::ShiftJis),
            Err(PasteError::EncodingText)
        );
        assert_eq!(
            paste("你好\n").encode_with_encoding(false, TerminalEncoding::Gbk),
            Err(PasteError::NeedsBracketedMode)
        );
        assert_eq!(
            Paste::path_token("'/path'".into())
                .unwrap()
                .unwrap()
                .encode_with_encoding(true, TerminalEncoding::Gbk),
            Err(PasteError::LegacyPathUnsupported)
        );
    }

    #[test]
    fn quoted_path_requires_live_bracketed_mode_and_never_includes_a_separator() {
        let path = "'/目录/a b'";
        let paste = Paste::path_token(path.into()).unwrap().unwrap();
        assert_eq!(
            paste.clone().encode(false),
            Err(PasteError::PathNeedsBracketedMode)
        );
        assert_eq!(
            paste.encode(true).unwrap(),
            "\x1b[200~'/目录/a b'\x1b[201~".as_bytes()
        );
        for c in ['\n', '\r', '\t', '\u{2028}', '\u{2029}', '\x1b'] {
            assert_eq!(
                Paste::path_token(format!("'/foo{c}bar'")),
                Err(PasteError::InvalidPathToken)
            );
        }
        // Ordinary single-line clipboard contents still work without mode 2004.
        assert_eq!(
            Paste::new(path.into())
                .unwrap()
                .unwrap()
                .encode(false)
                .unwrap(),
            path.as_bytes()
        );
    }
}
