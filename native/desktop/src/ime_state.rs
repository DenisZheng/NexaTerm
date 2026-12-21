//! 组合文本只归正在编辑的窗格、连接和焦点代次；放弃的组合先吸收终止回调。

use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImeTicket {
    pub pane: u64,
    pub connection: u64,
    pub focus: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Preedit {
    pub text: String,
    pub selected: Range<usize>,
}

#[derive(Default)]
pub struct ImeState {
    owner: Option<ImeTicket>,
    preedit: Option<Preedit>,
}

impl ImeState {
    pub fn marked(&self, ticket: ImeTicket) -> Option<&Preedit> {
        self.preedit.as_ref().filter(|_| self.owner == Some(ticket))
    }

    #[cfg(any(windows, test))]
    pub fn mark(&mut self, ticket: ImeTicket, text: &str, selected: Option<Range<usize>>) {
        if text.is_empty() {
            self.finish(ticket);
            return;
        }
        if self.owner.is_some_and(|owner| owner != ticket) {
            return;
        }
        let len = text.encode_utf16().count();
        let selected = selected.unwrap_or(len..len);
        let start = selected.start.min(len);
        self.owner = Some(ticket);
        self.preedit = Some(Preedit {
            text: text.into(),
            selected: start..selected.end.clamp(start, len),
        });
    }

    pub fn abandon(&mut self, ticket: ImeTicket) {
        if self.owner == Some(ticket) {
            self.preedit = None;
        }
    }

    // 拆掉的窗格不会再结束组合；按窗格清除，不依赖已推进的焦点代次。
    pub fn retire_pane(&mut self, pane: u64) {
        if self.owner.is_some_and(|owner| owner.pane == pane) {
            self.owner = None;
            self.preedit = None;
        }
    }

    #[cfg(any(windows, test))]
    pub fn forget_stale_result(&mut self, ticket: ImeTicket) {
        if self.owner == Some(ticket) && self.preedit.is_none() {
            self.owner = None;
        }
    }

    // 没有组合时，普通 WM_CHAR 也使用同一个入口。
    #[cfg(any(windows, test))]
    pub fn finish(&mut self, ticket: ImeTicket) -> bool {
        let owner = self.owner.take();
        let live = self.preedit.take().is_some();
        owner.is_none() || (owner == Some(ticket) && live)
    }
}

#[cfg(any(windows, test))]
pub fn utf16_slice(text: &str, range: Range<usize>) -> Option<&str> {
    fn boundary(text: &str, at: usize) -> Option<usize> {
        let mut chars = 0;
        for (byte, c) in text.char_indices() {
            if chars == at {
                return Some(byte);
            }
            chars += c.len_utf16();
            if chars > at {
                return None;
            }
        }
        (chars == at).then_some(text.len())
    }
    text.get(boundary(text, range.start)?..boundary(text, range.end)?)
}

#[cfg(any(windows, test))]
pub fn committed_bytes(text: &str) -> Option<Vec<u8>> {
    (!text.is_empty() && !text.chars().any(char::is_control)).then(|| text.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ImeTicket = ImeTicket {
        pane: 1,
        connection: 1,
        focus: 1,
    };
    const B: ImeTicket = ImeTicket {
        pane: 2,
        connection: 1,
        focus: 1,
    };

    #[test]
    fn composition_consumes_candidate_keys_and_commits_text_without_enter() {
        let mut state = ImeState::default();
        state.mark(A, "nihao", Some(5..5));
        let mut sent = Vec::new();
        // 与桌面按键分发相同：组合键由系统解释，不能传给 SSH。
        if state.marked(A).is_none() {
            sent.push(b"\r".to_vec());
        }
        if state.finish(A) {
            sent.extend(committed_bytes("你好"));
        }
        if state.marked(A).is_none() {
            sent.push(b"\r".to_vec());
        }
        assert_eq!(sent, vec!["你好".as_bytes().to_vec(), b"\r".to_vec()]);
        assert_eq!(committed_bytes("\r"), None);
        assert_eq!(committed_bytes("x\x1b"), None);
    }

    #[test]
    fn stale_composition_cannot_follow_focus_or_reconnection() {
        let mut state = ImeState::default();
        let next_a = ImeTicket {
            connection: 2,
            focus: 2,
            ..A
        };
        state.mark(A, "old", None);
        state.abandon(A);
        state.mark(B, "late from A", None);
        assert!(state.marked(B).is_none());
        assert!(!state.finish(B));
        state.mark(B, "fresh", None);
        state.forget_stale_result(A);
        assert!(state.finish(B));

        state.mark(A, "old", None);
        state.abandon(A);
        assert!(!state.finish(next_a));
        assert!(state.finish(next_a));
    }

    #[test]
    fn document_callbacks_preserve_utf16_boundaries() {
        let mut state = ImeState::default();
        state.mark(A, "中🙂e", Some(1..3));
        assert_eq!(state.marked(A).unwrap().selected, 1..3);
        assert_eq!(utf16_slice("中🙂e", 1..3), Some("🙂"));
        assert_eq!(utf16_slice("中🙂e", 1..2), None);
        assert_eq!(utf16_slice("中🙂e", 4..4), Some(""));
        assert_eq!(utf16_slice("", 0..0), Some(""));
    }
    #[test]
    fn retired_ime_owner_does_not_swallow_the_survivors_fresh_phrase() {
        for (removed, survivor) in [(A, B), (B, A)] {
            for late_completion in [false, true] {
                let mut state = ImeState::default();
                state.mark(removed, "old", None);
                state.abandon(removed);
                state.retire_pane(removed.pane);
                state.mark(survivor, "xin", None);
                if late_completion {
                    // 旧 TerminalInput 的 ticket 不再有效；走拒收分支。
                    state.forget_stale_result(removed);
                }
                assert_eq!(state.marked(survivor).map(|m| m.text.as_str()), Some("xin"));
                assert!(state.finish(survivor));
                assert_eq!(committed_bytes("新词"), Some("新词".as_bytes().to_vec()));
            }
            let mut state = ImeState::default();
            state.mark(survivor, "keep", None);
            state.retire_pane(removed.pane);
            assert!(state.marked(survivor).is_some());
        }
    }
}
