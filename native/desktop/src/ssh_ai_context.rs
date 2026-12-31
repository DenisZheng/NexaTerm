//! Explicit local capture from the actual already-projected visible frame.
//! Rendering an offer holds only a weak frame identity, never copies plaintext.
use super::*;
use std::sync::{Arc, Weak};
use terminal_runtime::Frame;

const MAX_BYTES: usize = 32 * 1024;
const MAX_CHARS: usize = 8000;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum AiContextKind {
    Selection,
    Visible,
}
impl AiContextKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Selection => "选中的终端文字",
            Self::Visible => "当前终端可见画面",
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
}
