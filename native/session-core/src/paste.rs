//! 只编码显式剪贴板文本，不允许内容逃逸出括号式粘贴。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Paste(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasteError {
    TooLarge,
    ControlCharacter,
    NeedsBracketedMode,
}

impl PasteError {
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "剪贴板文本超过 64 KiB，未发送。",
            Self::ControlCharacter => "剪贴板含不支持的控制字符，未发送。",
            Self::NeedsBracketedMode => "远端未启用括号式粘贴，多行或制表符未发送。",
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
        Ok(Some(Self(text.replace("\r\n", "\n").replace('\r', "\n"))))
    }

    pub(crate) fn encode(self, bracketed: bool) -> Result<Vec<u8>, PasteError> {
        if bracketed {
            Ok(format!("\x1b[200~{}\x1b[201~", self.0).into_bytes())
        } else if self.0.contains(['\n', '\t']) {
            Err(PasteError::NeedsBracketedMode)
        } else {
            Ok(self.0.into_bytes())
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
}
