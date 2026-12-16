#![cfg(windows)]

use std::ops::Range;

use gpui_kit::*;

use crate::{
    CELL_WIDTH, LINE_HEIGHT,
    ime_state::{ImeTicket, utf16_slice},
    ssh_view::SshView,
};
use terminal_runtime::CellPoint;

pub struct TerminalInput {
    pub pane: WeakEntity<SshView>,
    pub ticket: ImeTicket,
    pub caret: Bounds<Pixels>,
}

pub fn caret_bounds(bounds: Bounds<Pixels>, cursor: CellPoint) -> Bounds<Pixels> {
    let x =
        px(cursor.col as f32 * CELL_WIDTH).min((bounds.size.width - px(CELL_WIDTH)).max(px(0.0)));
    let y = px(cursor.row as f32 * LINE_HEIGHT)
        .min((bounds.size.height - px(LINE_HEIGHT)).max(px(0.0)));
    Bounds {
        origin: bounds.origin + point(x, y),
        size: size(px(CELL_WIDTH), px(LINE_HEIGHT)),
    }
}

impl TerminalInput {
    fn active(&self, window: &Window, cx: &App) -> Option<Entity<SshView>> {
        self.pane
            .upgrade()
            .filter(|pane| pane.read(cx).accepts_native_input(self.ticket, window))
    }
}

impl InputHandler for TerminalInput {
    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        let pane = self.active(window, cx)?;
        let range = pane
            .read(cx)
            .ime_marked()
            .map_or(0..0, |marked| marked.selected.clone());
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }

    fn marked_text_range(&mut self, window: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        let pane = self.active(window, cx)?;
        pane.read(cx)
            .ime_marked()
            .map(|marked| 0..marked.text.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let pane = self.active(window, cx)?;
        let marked = pane.read(cx).ime_marked();
        let text = marked.as_ref().map_or("", |marked| marked.text.as_str());
        let result = utf16_slice(text, range.clone())?.to_owned();
        *adjusted = Some(range);
        Some(result)
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = self.pane.update(cx, |pane, cx| {
            pane.ime_commit(self.ticket, text, window, cx)
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let _ = self.pane.update(cx, |pane, cx| {
            pane.ime_mark(self.ticket, text, selected, window, cx)
        });
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        let _ = self
            .pane
            .update(cx, |pane, cx| pane.ime_commit(self.ticket, "", window, cx));
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut App) {
        if self.active(window, cx).is_none() {
            return;
        }
        if let Some(text) = item.text() {
            let _ = self
                .pane
                .update(cx, |pane, cx| pane.paste_text(text, window, cx));
        }
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.active(window, cx).map(|_| self.caret)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&mut self, window: &mut Window, cx: &mut App) -> bool {
        self.active(window, cx).is_some()
    }

    fn prefers_ime_for_printable_keys(&mut self, _: &mut Window, _: &mut App) -> bool {
        true
    }
}
