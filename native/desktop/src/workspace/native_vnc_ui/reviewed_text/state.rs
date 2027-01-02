//! Actual bounded text editing and exact one-shot host receipt barrier.
//! No dependency on GPUI, sockets, clipboard, or external data.

pub(super) const MAX_REVIEW_BYTES: usize = 1024;

#[derive(Default)]
pub(super) struct Revision(u64);
impl Revision {
    pub(super) fn advance(&mut self) -> Option<u64> {
        self.0 = self.0.checked_add(1)?;
        Some(self.0)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Edit {
    Append(u8),
    Backspace,
    Clear,
}

pub(super) fn edit_ascii(text: &mut String, edit: Edit) -> bool {
    match edit {
        Edit::Append(byte) if (b' '..=b'~').contains(&byte) && text.len() < MAX_REVIEW_BYTES => {
            text.push(char::from(byte));
            true
        }
        Edit::Backspace => text.pop().is_some(),
        Edit::Clear if !text.is_empty() => {
            text.clear();
            true
        }
        _ => false,
    }
}

// Unambiguous review display: space is the *only* replaced byte; printable
// ASCII never contains the visible space marker itself. No truncation.
pub(super) fn visible_ascii(text: &str) -> String {
    text.bytes()
        .map(|b| if b == b' ' { '␠' } else { char::from(b) })
        .collect()
}

// Actual host close/receipt state. A pending key and a terminal outcome
// mutually exclude another send; only consuming an exact terminal key
// releases the barrier. The type parameter permits deterministic tests
// without creating an authenticated VNC session or opening a socket.
#[derive(Default)]
pub(super) enum ReceiptState<T, D> {
    #[default]
    Idle,
    Pending(T),
    Terminal(T, D),
}
impl<T: Eq, D> ReceiptState<T, D> {
    pub(super) fn blocks(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub(super) fn key(&self) -> Option<&T> {
        match self {
            Self::Pending(key) | Self::Terminal(key, _) => Some(key),
            Self::Idle => None,
        }
    }

    pub(super) fn begin(&mut self, key: T) -> bool {
        if self.blocks() {
            return false;
        }
        *self = Self::Pending(key);
        true
    }

    pub(super) fn finish(&mut self, key: &T, disposition: D) -> bool {
        if !matches!(self, Self::Pending(current) if current == key) {
            return false;
        }
        let Self::Pending(current) = std::mem::take(self) else {
            unreachable!()
        };
        *self = Self::Terminal(current, disposition);
        true
    }

    pub(super) fn acknowledge(&mut self, key: &T) -> bool {
        if !matches!(self, Self::Terminal(current, _) if current == key) {
            return false;
        }
        *self = Self::Idle;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_manual_ascii_buffer_is_bounded_and_display_unambiguous() {
        let mut text = String::new();
        for byte in *b"a  \"\\" {
            assert!(edit_ascii(&mut text, Edit::Append(byte)));
        }
        assert_eq!(visible_ascii(&text), "a␠␠\"\\");
        for byte in [0, b'\n', 0x7f, 0xff] {
            assert!(!edit_ascii(&mut text, Edit::Append(byte)));
        }
        assert!(edit_ascii(&mut text, Edit::Backspace));
        assert!(edit_ascii(&mut text, Edit::Clear));
        for _ in 0..MAX_REVIEW_BYTES {
            assert!(edit_ascii(&mut text, Edit::Append(b'x')));
        }
        assert!(!edit_ascii(&mut text, Edit::Append(b'y')));
        assert_eq!(text.len(), MAX_REVIEW_BYTES);
    }

    #[test]
    fn actual_receipt_barrier_requires_exact_terminal_ack_and_no_replay() {
        struct NonDefault;
        let _: ReceiptState<NonDefault, NonDefault> = ReceiptState::default();
        let mut receipts = ReceiptState::<u64, &str>::default();
        assert!(receipts.begin(1));
        assert!(receipts.blocks());
        assert_eq!(receipts.key(), Some(&1));
        assert!(!receipts.begin(2));
        assert!(!receipts.acknowledge(&1));
        assert!(!receipts.finish(&2, "rejected"));
        assert!(receipts.finish(&1, "unconfirmed"));
        assert!(receipts.blocks());
        assert!(!receipts.begin(2));
        assert!(!receipts.acknowledge(&2));
        assert_example_terminal(&receipts);
        assert!(receipts.acknowledge(&1));
        assert!(!receipts.blocks());
        assert!(!receipts.acknowledge(&1));
        assert_eq!(receipts.key(), None);
    }

    fn assert_example_terminal(receipt: &ReceiptState<u64, &str>) {
        assert!(matches!(receipt, ReceiptState::Terminal(1, "unconfirmed")));
    }

    #[test]
    fn review_revisions_never_wrap() {
        let mut revision = Revision(u64::MAX - 1);
        assert_eq!(revision.advance(), Some(u64::MAX));
        assert_eq!(revision.advance(), None);
        assert_eq!(revision.advance(), None);
    }
}
