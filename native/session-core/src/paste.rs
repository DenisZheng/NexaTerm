//! 只编码显式粘贴文本，不允许内容逃逸出括号式粘贴。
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
}

impl PasteError {
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "剪贴板文本超过 64 KiB，未发送。",
            Self::ControlCharacter => "剪贴板含不支持的控制字符，未发送。",
            Self::NeedsBracketedMode => "远端未启用括号式粘贴，多行或制表符未发送。",
            Self::InvalidPathToken => "路径含不支持的控制字符或分行符，未发送。",
            Self::PathNeedsBracketedMode => "远端未启用括号式粘贴，路径未发送。",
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

    pub(crate) fn encode(self, bracketed: bool) -> Result<Vec<u8>, PasteError> {
        if bracketed {
            Ok(format!("\x1b[200~{}\x1b[201~", self.text).into_bytes())
        } else if self.requires_bracketed {
            Err(PasteError::PathNeedsBracketedMode)
        } else if self.text.contains(['\n', '\t']) {
            Err(PasteError::NeedsBracketedMode)
        } else {
            Ok(self.text.into_bytes())
        }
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
