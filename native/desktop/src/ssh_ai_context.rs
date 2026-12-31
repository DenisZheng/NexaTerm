//! Explicit local capture from the actual already-projected visible frame.
//! Rendering an offer holds only a weak frame identity, never copies plaintext.
use super::*;
use session_core::{ai_protocol::ContextBlock, terminal_local::SelectAllTask};
use std::sync::{Arc, Weak};
use terminal_runtime::{BufferKind, CopyCompleteness, Frame, SelectAllText, search::GridStamp};

const MAX_BYTES: usize = 32 * 1024;
const MAX_CHARS: usize = 8000;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum AiContextKind {
    Selection,
    Visible,
    Retained,
    Connection,
}
impl AiContextKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Selection => "选中的终端文字",
            Self::Visible => "当前终端可见画面",
            Self::Retained => "当前保留输出尾部",
            Self::Connection => "当前 SSH 连接信息",
        }
    }
}
#[derive(Clone)]
pub(crate) struct AiContextOffer {
    generation: u64,
    kind: AiContextKind,
    frame: Weak<Frame>,
    selection: Option<(CellPoint, CellPoint)>,
}
impl AiContextOffer {
    fn same_snapshot(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.kind == other.kind
            && self.selection == other.selection
            && self.frame.ptr_eq(&other.frame)
            && self.frame.strong_count() != 0
    }
    fn capture(&self, current: &Self) -> Option<String> {
        if !self.same_snapshot(current) {
            return None;
        }
        let frame = current.frame.upgrade()?;
        let selected = match self.kind {
            AiContextKind::Selection => self.selection?,
            AiContextKind::Retained | AiContextKind::Connection => return None,
            AiContextKind::Visible => {
                let (columns, rows) = frame.grid_dimensions();
                (
                    CellPoint { row: 0, col: 0 },
                    CellPoint {
                        row: rows.checked_sub(1)?,
                        col: columns.checked_sub(1)?,
                    },
                )
            }
        };
        let text = frame.selected_text_bounded(selected.0, selected.1, MAX_BYTES)?;
        (!text.trim().is_empty() && text.chars().count() <= MAX_CHARS).then_some(text)
    }
}
impl SshView {
    pub(crate) fn ai_context_owner_live(&self) -> bool {
        self.connected_generation().is_some() && self.quick_search_allowed()
    }
    pub(crate) fn ai_context_offer(&self, kind: AiContextKind) -> Option<AiContextOffer> {
        if !matches!(kind, AiContextKind::Selection | AiContextKind::Visible) {
            return None;
        }
        let generation = self.connected_generation()?;
        if !self.quick_search_allowed()
            || self.remote_drag
            || self.full_selection.is_some()
            || self.selection.as_ref().is_some_and(|s| s.dragging)
        {
            return None;
        }
        // ssh_view::render displays the same frozen selection Arc while it
        // exists. Never mistake a live newer grid for the screen being shown.
        let (frame, selection) = if let Some(selection) = self.selection.as_ref() {
            (&selection.frame, Some((selection.anchor, selection.head)))
        } else {
            if kind == AiContextKind::Selection {
                return None;
            }
            // Clone and downgrade metadata only; no plaintext copying.
            let current = self.session.snapshot();
            current.grid_stamp()?;
            return Some(AiContextOffer {
                generation,
                kind,
                frame: Arc::downgrade(&current),
                selection: None,
            });
        };
        frame.grid_stamp()?;
        Some(AiContextOffer {
            generation,
            kind,
            frame: Arc::downgrade(frame),
            selection,
        })
    }
    pub(crate) fn capture_ai_context(
        &self,
        kind: AiContextKind,
        offer: &AiContextOffer,
    ) -> Option<String> {
        let current = self.ai_context_offer(kind)?;
        offer.capture(&current)
    }
}

/// Retained request is bound to the live worker grid, never raw bytes or a
/// stale frozen mouse-selection frame.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct RetainedOffer {
    pub(crate) generation: u64,
    pub(crate) stamp: GridStamp,
}
impl SshView {
    pub(crate) fn ai_retained_offer(&self) -> Option<RetainedOffer> {
        let generation = self.connected_generation()?;
        if !self.quick_search_allowed()
            || self.remote_drag
            || self.full_selection.is_some()
            || self.selection.as_ref().is_some_and(|s| s.dragging)
        {
            return None;
        }
        Some(RetainedOffer {
            generation,
            stamp: self.session.frame().grid_stamp()?,
        })
    }
    pub(crate) fn start_ai_retained(&self, offered: RetainedOffer) -> Option<SelectAllTask> {
        if self.ai_retained_offer()? != offered {
            return None;
        }
        self.session
            .request_select_all(offered.generation, offered.stamp)
            .ok()
    }
    pub(crate) fn ai_metadata_offer(&self) -> Option<u64> {
        let generation = self.connected_generation()?;
        (self.quick_search_allowed() && self.is_ssh() && self.session.ssh_endpoint().is_some())
            .then_some(generation)
    }
    pub(crate) fn capture_ai_metadata(&self, generation: u64) -> Option<String> {
        if self.ai_metadata_offer()? != generation {
            return None;
        }
        let (user, address) = self.session.ssh_endpoint()?;
        let label = self
            .saved_origin
            .as_ref()
            .map_or(self.label, |s| s.profile.label.as_str());
        let directory = self.session.reported_directories();
        metadata_text(label, user, address, directory.latest.as_deref())
    }
}
fn metadata_text(label: &str, user: &str, address: &str, cwd: Option<&str>) -> Option<String> {
    // Exact safe scalar fields only. Never serialize Profile/Target (contains
    // authentication/key/proxy/vault fields).
    let safe = |value: &str, max: usize| {
        !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
    };
    if !safe(label, 512) || !safe(user, 512) || !safe(address, 512) {
        return None;
    }
    let mut text = format!("连接名称：{label}\nSSH 目标：{user}@{address}");
    // Passive OSC 7 path, not a probe or manually browsed SFTP directory.
    if let Some(path) = cwd.filter(|p| p.starts_with('/') && safe(p, 4096)) {
        text.push_str("\n终端报告目录（未探测验证）：");
        text.push_str(path);
    }
    Some(text)
}
pub(crate) fn ai_retained_block(
    offered: RetainedOffer,
    selection: &SelectAllText,
) -> Option<ContextBlock> {
    if selection.stamp() != offered.stamp {
        return None;
    }
    retained_block(
        selection.completeness(),
        selection.buffer(),
        selection.as_str(),
    )
}
fn retained_block(
    completeness: CopyCompleteness,
    buffer: BufferKind,
    text: &str,
) -> Option<ContextBlock> {
    // Incomplete results are PREFIXES, not recent output.
    if completeness != CopyCompleteness::Complete {
        return None;
    }
    let mut start = text.len();
    for (index, (offset, _)) in text.char_indices().rev().enumerate() {
        if index >= MAX_CHARS || text.len() - offset > MAX_BYTES {
            break;
        }
        start = offset;
    }
    let title = match (buffer, start != 0) {
        (BufferKind::Primary, false) => "主屏当前保留输出（完整）",
        (BufferKind::Primary, true) => "主屏当前保留输出（截取尾部）",
        (BufferKind::Alternate, false) => "备用屏当前保留输出（完整）",
        (BufferKind::Alternate, true) => "备用屏当前保留输出（截取尾部）",
    };
    ContextBlock::new(title.into(), text[start..].into()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use terminal_runtime::{Terminal, Viewport};

    fn offer(
        frame: &Arc<Frame>,
        generation: u64,
        kind: AiContextKind,
        selection: Option<(CellPoint, CellPoint)>,
    ) -> AiContextOffer {
        AiContextOffer {
            generation,
            kind,
            frame: Arc::downgrade(frame),
            selection,
        }
    }
    #[::core::prelude::v1::test]
    fn actual_redacted_visible_and_selection_snapshots() {
        let mut terminal = Terminal::new(Viewport::new(30, 3));
        terminal.feed("甲e\u{301}\x1b[8mHIDDEN_MARKER\x1b[28m末\r\nvisible".as_bytes());
        let shown = Arc::new(terminal.frame());
        let visible = offer(&shown, 3, AiContextKind::Visible, None);
        let text = visible.capture(&visible).unwrap();
        assert!(text.contains("甲e\u{301}") && text.contains("末") && text.contains("visible"));
        assert!(!text.contains("HIDDEN_MARKER"));
        let selection = offer(
            &shown,
            3,
            AiContextKind::Selection,
            Some((CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 2 })),
        );
        assert_eq!(selection.capture(&selection).as_deref(), Some("甲e\u{301}"));
        terminal.feed(b" NEW");
        let next = Arc::new(terminal.frame());
        let changed = offer(&next, 3, AiContextKind::Visible, None);
        assert!(visible.capture(&changed).is_none());
        assert!(
            visible
                .capture(&offer(&shown, 4, AiContextKind::Visible, None))
                .is_none()
        );
        assert!(
            selection
                .capture(&offer(
                    &shown,
                    3,
                    AiContextKind::Selection,
                    Some((CellPoint { row: 0, col: 0 }, CellPoint { row: 0, col: 3 }))
                ))
                .is_none()
        );
        // A user-selected static snapshot remains exact, rather than reading
        // the newer background frame after capture.
        assert_eq!(selection.capture(&selection).as_deref(), Some("甲e\u{301}"));
    }

    #[::core::prelude::v1::test]
    fn empty_and_excessive_visible_output_are_refused_whole() {
        let mut terminal = Terminal::new(Viewport::new(300, 150));
        let blank = Arc::new(terminal.frame());
        let empty = offer(&blank, 1, AiContextKind::Visible, None);
        assert!(empty.capture(&empty).is_none());
        terminal.feed("x".repeat(MAX_CHARS + 1).as_bytes());
        let large = Arc::new(terminal.frame());
        let too_much = offer(&large, 1, AiContextKind::Visible, None);
        assert!(too_much.capture(&too_much).is_none());
    }
    #[::core::prelude::v1::test]
    fn retained_only_complete_exact_active_buffer_tail() {
        let mut terminal = Terminal::new(Viewport::new(20, 3));
        terminal.feed(b"old retained\r\nother\r\n\x1b[8mSECRET_FIXTURE\x1b[28mvisible");
        let stamp = terminal.frame().grid_stamp().unwrap();
        let offered = RetainedOffer {
            generation: 7,
            stamp,
        };
        let complete = terminal.select_all(stamp).unwrap();
        let block = ai_retained_block(offered, &complete).unwrap();
        assert!(block.title().contains("主屏") && block.content().contains("old retained"));
        assert!(block.content().contains("visible") && !block.content().contains("SECRET_FIXTURE"));
        terminal.feed(b"\x1b[?1049hALT_ONLY");
        let alt_stamp = terminal.frame().grid_stamp().unwrap();
        let alt = terminal.select_all(alt_stamp).unwrap();
        assert!(ai_retained_block(offered, &alt).is_none());
        let block = ai_retained_block(
            RetainedOffer {
                generation: 7,
                stamp: alt_stamp,
            },
            &alt,
        )
        .unwrap();
        assert!(block.title().contains("备用屏") && block.content().contains("ALT_ONLY"));
        assert!(!block.content().contains("old retained"));
        let mixed = format!("discard{}", "雪🦀".repeat(MAX_CHARS / 2));
        let tail = retained_block(CopyCompleteness::Complete, BufferKind::Primary, &mixed).unwrap();
        assert!(tail.title().contains("截取尾部"));
        assert_eq!(tail.content(), &mixed["discard".len()..]);
        assert!(tail.content().len() <= MAX_BYTES);
        for reason in [
            terminal_runtime::CopyPartialReason::Bytes,
            terminal_runtime::CopyPartialReason::Cells,
            terminal_runtime::CopyPartialReason::Time,
        ] {
            assert!(
                retained_block(
                    CopyCompleteness::Partial(reason),
                    BufferKind::Primary,
                    &mixed
                )
                .is_none()
            );
        }
    }
    #[::core::prelude::v1::test]
    fn explicit_metadata_safe_scalars_only() {
        let text =
            metadata_text("连接 fixture", "user", "[::1]:2222", Some("/reported/path")).unwrap();
        assert_eq!(
            text,
            "连接名称：连接 fixture\nSSH 目标：user@[::1]:2222\n终端报告目录（未探测验证）：/reported/path"
        );
        assert_eq!(
            metadata_text("fixture", "u", "host:22", Some("relative"))
                .unwrap()
                .lines()
                .count(),
            2
        );
        assert!(metadata_text("fixture", "u\nsecret", "host:22", None).is_none());
    }
}
