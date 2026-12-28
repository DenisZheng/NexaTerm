//! 当前窗格历史的只读查看与显式本地导出。
use std::{
    cell::Cell,
    io::{self, Write},
    path::Path,
    rc::Rc,
    sync::Arc,
};

use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable, WindowExt,
        button::Button,
        input::{Editor, EditorState},
    },
    *,
};
use terminal_runtime::HistoryText;

use crate::ssh_view::SshView;

pub(crate) fn show(
    title: &'static str,
    owner: WeakEntity<SshView>,
    generation: u64,
    snapshot: HistoryText,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if window.has_active_dialog(cx) {
        return false;
    }
    let snapshot = Arc::new(snapshot);
    let editor = cx.new(|cx| EditorState::new(window, cx).default_value(snapshot.as_str()));
    let closed = Rc::new(Cell::new(false));
    let view = cx.new(|_| HistoryView {
        editor: editor.clone(),
        snapshot,
        owner,
        generation,
        closed: closed.clone(),
        saving: false,
        notice: None,
    });
    let initial_focus = Cell::new(true);
    let title = title.trim_end_matches([' ', '·']);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            editor.update(cx, |state, cx| state.focus(window, cx));
        }
        let closed = closed.clone();
        let height = (window.viewport_size().height * 0.48).clamp(px(140.0), px(440.0));
        dialog
            .title(if title.is_empty() {
                "终端历史".to_owned()
            } else {
                format!("终端历史 · {title}")
            })
            .width((window.viewport_size().width - px(80.0)).clamp(px(440.0), px(760.0)))
            .child(div().h(height + px(62.0)).child(view.clone()))
            .on_close(move |_, _, _| closed.set(true))
    });
    true
}

struct HistoryView {
    editor: Entity<EditorState>,
    snapshot: Arc<HistoryText>,
    owner: WeakEntity<SshView>,
    generation: u64,
    closed: Rc<Cell<bool>>,
    saving: bool,
    notice: Option<&'static str>,
}

impl HistoryView {
    fn save(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if !self.current(cx) {
            self.notice = Some("原连接已结束，请重新打开当前窗格的历史。");
            cx.notify();
            return;
        }
        let folder = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let response = cx.prompt_for_new_path(
            folder.as_deref().unwrap_or(Path::new("")),
            Some("nexaterm-history.txt"),
        );
        self.saving = true;
        self.notice = Some("请选择保存位置。");
        cx.notify();
        let background = cx.background_executor().clone();
        cx.spawn_in(window, async move |view, cx| {
            let chosen = response.await;
            let snapshot = view
                .update(cx, |view, cx| {
                    if view.closed.get() {
                        return None;
                    }
                    if !view.current(cx) {
                        view.saving = false;
                        view.notice = Some("原连接已结束，没有保存文件。");
                        cx.notify();
                        return None;
                    }
                    match chosen {
                        Ok(Ok(Some(path))) => Some((path, view.snapshot.clone())),
                        other => {
                            view.saving = false;
                            view.notice = Some(if matches!(other, Ok(Ok(None))) {
                                "已取消保存。"
                            } else {
                                "无法打开系统保存对话框。"
                            });
                            cx.notify();
                            None
                        }
                    }
                })
                .ok()
                .flatten();
            let Some((path, snapshot)) = snapshot else {
                return;
            };
            let result = background
                .spawn(async move { save_new_text(&path, snapshot.as_str()) })
                .await;
            let _ = view.update(cx, |view, cx| {
                view.saving = false;
                view.notice = Some(match result {
                    Ok(()) => "已保存 UTF-8 文本。",
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        "目标文件已存在，请选择新文件名。"
                    }
                    Err(_) => "无法保存历史，请检查目录权限及磁盘空间。",
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn current(&self, cx: &App) -> bool {
        !self.closed.get()
            && self
                .owner
                .upgrade()
                .is_some_and(|pane| pane.read(cx).file_generation() == Some(self.generation))
    }
}

impl Render for HistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let height = (window.viewport_size().height * 0.48).clamp(px(140.0), px(440.0));
        let editor = self.editor.clone();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(Button::new("history-find").label("查找").small().on_click(
                        move |_, _, cx| {
                            editor.update(cx, |state, cx| state.open_search(false, cx));
                        },
                    ))
                    .child(
                        Button::new("history-save")
                            .label("导出 UTF-8…")
                            .small()
                            .disabled(self.saving)
                            .on_click(cx.listener(Self::save)),
                    ),
            )
            .child(Editor::new(&self.editor).readonly(true).h(height))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        self.notice
                            .unwrap_or("此处为打开时的历史快照；导出不覆盖现有文件。"),
                    ),
            )
    }
}

pub(crate) fn save_new_text(path: &Path, text: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| path.is_absolute() && !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid destination"))?;
    let mut pending = tempfile::NamedTempFile::new_in(parent)?;
    pending.write_all(text.as_bytes())?;
    pending.as_file().sync_all()?;
    pending.persist_noclobber(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::save_new_text;
    use std::io;

    #[test]
    fn export_preserves_utf8_and_does_not_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.txt");
        save_new_text(&path, "中e\u{301}\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), "中e\u{301}\n".as_bytes());
        let error = save_new_text(&path, "replace").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), "中e\u{301}\n".as_bytes());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
