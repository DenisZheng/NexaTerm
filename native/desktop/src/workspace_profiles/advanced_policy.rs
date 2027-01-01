//! Pure advanced settings draft policy. No GPUI, profile storage or transport.
use session_core::{
    ssh_advanced::{AdvancedOptions, Error as AdvancedError},
    terminal_encoding::TerminalEncoding,
};
use std::rc::Rc;

pub(super) const EDIT_ENCODINGS: [TerminalEncoding; 7] = [
    TerminalEncoding::Utf8,
    TerminalEncoding::Gbk,
    TerminalEncoding::Gb18030,
    TerminalEncoding::Big5,
    TerminalEncoding::EucJp,
    TerminalEncoding::ShiftJis,
    TerminalEncoding::EucKr,
];

pub(super) fn enable_defaults() -> AdvancedOptions {
    AdvancedOptions::new(30_000, 45_000, 20_000, TerminalEncoding::Utf8)
        .expect("explicit Tauri-compatible defaults")
}

pub(super) fn parse_draft(
    values: [&str; 3],
    encoding: TerminalEncoding,
) -> Result<AdvancedOptions, AdvancedError> {
    fn milliseconds(value: &str, error: AdvancedError) -> Result<u32, AdvancedError> {
        if value.is_empty() || value.len() > 6 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(error);
        }
        value.parse().map_err(|_| error)
    }
    let connect = milliseconds(values[0], AdvancedError::ConnectTimeout)?;
    let auth = milliseconds(values[1], AdvancedError::AuthTimeout)?;
    let keepalive = milliseconds(values[2], AdvancedError::KeepaliveInterval)?;
    AdvancedOptions::new(connect, auth, keepalive, encoding)
}

pub(super) fn edit_seed(old: Option<AdvancedOptions>) -> AdvancedOptions {
    old.unwrap_or_else(enable_defaults)
}

/// Exact parent/draft and applied typed value, independent of widget lifetime.
pub(super) struct DraftIdentity {
    form: Rc<()>,
    draft: Rc<()>,
    old: Option<AdvancedOptions>,
}
impl DraftIdentity {
    pub(super) fn new(form: Rc<()>, old: Option<AdvancedOptions>) -> Self {
        Self {
            form,
            draft: Rc::new(()),
            old,
        }
    }
    pub(super) fn ticket(&self) -> &Rc<()> {
        &self.draft
    }
    pub(super) fn matches(
        &self,
        form: &Rc<()>,
        draft: &Rc<()>,
        applied: Option<AdvancedOptions>,
    ) -> bool {
        Rc::ptr_eq(&self.form, form) && Rc::ptr_eq(&self.draft, draft) && self.old == applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn draft_identity_requires_exact_form_subdraft_and_applied_policy() {
        let a = Rc::new(());
        let b = Rc::new(());
        let old = parse_draft(["12000", "34000", "9000"], TerminalEncoding::Big5).unwrap();
        assert_eq!(edit_seed(Some(old)), old);
        assert_eq!(edit_seed(None), enable_defaults());
        let initial = DraftIdentity::new(a.clone(), None);
        let reopened = DraftIdentity::new(a.clone(), None);
        assert!(initial.matches(&a, initial.ticket(), None));
        assert!(!initial.matches(&b, initial.ticket(), None));
        assert!(!reopened.matches(&a, initial.ticket(), None));
        assert!(!initial.matches(&a, initial.ticket(), Some(old)));
        let edited = DraftIdentity::new(a.clone(), Some(old));
        assert!(edited.matches(&a, edited.ticket(), Some(old)));
        assert!(!edited.matches(&a, edited.ticket(), None));
        assert!(!edited.matches(&a, edited.ticket(), Some(enable_defaults())));
    }

    #[::core::prelude::v1::test]
    fn advanced_draft_parses_exact_ranges_and_supported_choices_without_defaults() {
        assert_eq!(
            parse_draft(["30000", "45000", "20000"], TerminalEncoding::Utf8),
            Ok(enable_defaults())
        );
        for encoding in EDIT_ENCODINGS {
            let min = parse_draft(["1000", "1000", "5000"], encoding).unwrap();
            let max = parse_draft(["300000", "300000", "600000"], encoding).unwrap();
            assert_eq!(min.encoding(), encoding);
            assert_eq!(max.keepalive_interval().as_millis(), 600_000);
        }
        for bad in [
            "",
            "0",
            "999",
            "300001",
            "1000000",
            "+1000",
            "-1000",
            "1000 ",
            "１０００",
            "1e3",
            "1.5",
        ] {
            assert_eq!(
                parse_draft([bad, "1000", "5000"], TerminalEncoding::Gbk),
                Err(AdvancedError::ConnectTimeout)
            );
            assert_eq!(
                parse_draft(["1000", bad, "5000"], TerminalEncoding::Gbk),
                Err(AdvancedError::AuthTimeout)
            );
        }
        for bad in ["4999", "600001", "", "٥٠٠٠"] {
            assert_eq!(
                parse_draft(["1000", "1000", bad], TerminalEncoding::Utf8),
                Err(AdvancedError::KeepaliveInterval)
            );
        }
        assert_eq!(
            parse_draft(["1000", "1000", "5000"], TerminalEncoding::Iso2022Jp),
            Err(AdvancedError::UnsupportedEncoding)
        );
    }
}
