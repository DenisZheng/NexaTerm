//! SSH 连接、远端路径与编辑稿的独立生命周期。
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Editor, EditorState, Input, InputEvent, InputState},
    },
    prelude::FluentBuilder,
    *,
};
use session_core::sftp::{TEXT_MAX_BYTES, TextTask, UploadState, UploadTask};

use crate::ssh_view::SshView;

#[derive(Clone, Copy)]
struct Format {
    bom: bool,
    crlf: bool,
}

impl Format {
    fn decode(bytes: String) -> Result<(Self, String), &'static str> {
        let body = bytes.strip_prefix('\u{feff}').unwrap_or(&bytes);
        let crlf = body.contains("\r\n");
        let normalized = body.replace("\r\n", "\n");
        if normalized.contains('\0') {
            return Err("仅支持不含 NUL 的 UTF-8 文本。");
        }
        if normalized.contains('\r')
            || (crlf
                && body.bytes().filter(|b| *b == b'\n').count() != body.matches("\r\n").count())
        {
            return Err("暂不支持混合换行或单独的 CR。");
        }
        Ok((
            Self {
                bom: body.len() != bytes.len(),
                crlf,
            },
            normalized,
        ))
    }

    fn encode(self, text: &str) -> Result<String, &'static str> {
        if text.len() > TEXT_MAX_BYTES || text.contains(['\r', '\0']) {
            return Err("仅支持 1 MiB 以内的 UTF-8 文本；稿件包含不支持的字符或换行。");
        }
        let length = text.len()
            + usize::from(self.bom) * 3
            + if self.crlf {
                text.bytes().filter(|b| *b == b'\n').count()
            } else {
                0
            };
        if length > TEXT_MAX_BYTES {
            return Err("按原换行格式保存后超过 1 MiB。");
        }
        let mut output = String::with_capacity(length);
        if self.bom {
            output.push('\u{feff}');
        }
        if self.crlf {
            for (index, line) in text.split('\n').enumerate() {
                if index > 0 {
                    output.push_str("\r\n");
                }
                output.push_str(line);
            }
        } else {
            output.push_str(text);
        }
        Ok(output)
    }
}

fn sibling(path: &str, name: &str) -> Option<String> {
    if name.is_empty()
        || name.trim() != name
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    let (dir, _) = path.rsplit_once('/')?;
    let candidate = format!("{dir}/{name}");
    (candidate != path).then_some(candidate)
}

struct FileVersion {
    generation: u64,
    path: String,
    saved: String,
}

impl FileVersion {
    fn acknowledge_copy(&mut self, current: Option<u64>, path: String, submitted: String) -> bool {
        if current != Some(self.generation) {
            return false;
        }
        self.path = path;
        self.saved = submitted;
        true
    }
}

struct Save {
    path: String,
    text: String,
    work: UploadTask,
    observed: UploadState,
}

struct Comparison {
    remote: Entity<EditorState>,
    draft: Entity<EditorState>,
    first_difference: Option<usize>,
}

fn first_difference(remote: &str, draft: &str) -> Option<usize> {
    // split 保留结尾空行，方便指出只相差末尾换行的文件。
    let mut remote = remote.split('\n');
    let mut draft = draft.split('\n');
    for line in 1.. {
        match (remote.next(), draft.next()) {
            (None, None) => return None,
            (Some(left), Some(right)) if left == right => {}
            _ => return Some(line),
        }
    }
    unreachable!()
}

pub(crate) struct Document {
    owner: WeakEntity<SshView>,
    version: FileVersion,
    format: Format,
    editor: Entity<EditorState>,
    focus: FocusHandle,
    naming: Option<Entity<InputState>>,
    saving: Option<Save>,
    compare_read: Option<(String, TextTask)>,
    compared: Option<Comparison>,
    notice: String,
    _changes: Subscription,
}

impl Document {
    pub(crate) fn open(
        owner: &Entity<SshView>,
        generation: u64,
        path: String,
        text: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>, &'static str> {
        let (format, saved) = Format::decode(text)?;
        Ok(cx.new(|cx| {
            let editor = cx.new(|cx| EditorState::new(window, cx).default_value(saved.as_str()));
            let changes = cx.subscribe(&editor, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            Self {
                owner: owner.downgrade(),
                version: FileVersion {
                    generation,
                    path,
                    saved,
                },
                format,
                editor,
                focus: cx.focus_handle(),
                naming: None,
                saving: None,
                compare_read: None,
                compared: None,
                notice: String::new(),
                _changes: changes,
            }
        }))
    }

    pub(crate) fn path(&self) -> &str {
        &self.version.path
    }

    pub(crate) fn generation(&self) -> u64 {
        self.version.generation
    }

    pub(crate) fn buffer(&self, cx: &App) -> SharedString {
        self.editor.read(cx).value()
    }

    fn capture_draft(&self, cx: &App) -> Result<SharedString, &'static str> {
        let editor = self.editor.read(cx);
        if editor.text().len() > TEXT_MAX_BYTES {
            return Err("草稿超过 1 MiB，请缩短后再另存为或比较。");
        }
        Ok(editor.value())
    }

    pub(crate) fn dirty(&self, cx: &App) -> bool {
        !self.editor.read(cx).text().eq(self.version.saved.as_str())
    }

    pub(crate) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self
            .compared
            .as_ref()
            .map_or(&self.editor, |comparison| &comparison.remote);
        editor.update(cx, |state, cx| state.focus(window, cx));
    }

    fn current_owner(&self, cx: &App) -> Option<Entity<SshView>> {
        self.owner
            .upgrade()
            .filter(|pane| pane.read(cx).file_generation() == Some(self.version.generation))
    }

    fn begin_save_as(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving() || self.naming.is_some() || self.current_owner(cx).is_none() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("新文件名"));
        input.update(cx, |state, cx| state.focus(window, cx));
        self.naming = Some(input);
        self.notice.clear();
        cx.notify();
    }

    fn submit_as(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(input), Some(owner)) = (&self.naming, self.current_owner(cx)) else {
            return;
        };
        if self.saving() {
            return;
        }
        let Some(path) = sibling(&self.version.path, &input.read(cx).value()) else {
            self.notice = "请输入同目录的新文件名，不能使用原文件名、分隔符或控制字符。".into();
            cx.notify();
            return;
        };
        // GPUI 粘贴可带 CRLF；先规范化，再按文档格式写回。
        let submitted = match self.capture_draft(cx) {
            Ok(text) => text,
            Err(error) => {
                self.notice = error.into();
                cx.notify();
                return;
            }
        };
        let text = submitted.replace("\r\n", "\n");
        let result = self
            .format
            .encode(&text)
            .map_err(str::to_owned)
            .and_then(|bytes| owner.read(cx).save_text_as(&path, bytes));
        match result {
            Ok(work) => {
                self.naming = None;
                self.saving = Some(Save {
                    path,
                    text: submitted.to_string(),
                    work,
                    observed: UploadState::Queued,
                });
                self.notice = "另存为已排队。".into();
                self.focus(window, cx);
            }
            Err(error) => self.notice = error,
        }
        cx.notify();
    }

    fn cancel_copy(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(save) = &self.saving {
            save.work.cancel();
            self.notice = "正在确认取消状态…".into();
            cx.notify();
        }
    }

    fn begin_compare(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.current_owner(cx) else {
            return;
        };
        if self.saving() || self.naming.is_some() || self.compare_read.is_some() {
            return;
        }
        let draft = match self.capture_draft(cx) {
            Ok(text) => text,
            Err(error) => {
                self.notice = error.into();
                cx.notify();
                return;
            }
        };
        match owner.read(cx).read_text(&self.version.path) {
            Ok(work) => {
                self.compare_read = Some((draft.to_string(), work));
                self.notice = "正在读取远端版本…".into();
            }
            Err(error) => self.notice = error,
        }
        cx.notify();
    }

    /// 返回新文件路径供原 pane 刷新列表。失败或失联都不修改已保存基线。
    pub(crate) fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let current = self
            .owner
            .upgrade()
            .and_then(|owner| owner.read(cx).file_generation());
        let connected = current == Some(self.version.generation);
        let mut published = None;
        if let Some(save) = &mut self.saving {
            let state = save.work.state();
            if state != save.observed && !state.is_finished() {
                self.notice = match state {
                    UploadState::Publishing => "正在发布到目标目录，等待远端确认。".into(),
                    UploadState::Running { .. } => "正在传输另存为文件…".into(),
                    _ => "另存为已排队。".into(),
                };
                save.observed = state;
                cx.notify();
            }
        }
        if let Some(state) = self.saving.as_ref().map(|save| save.work.state())
            && state.is_finished()
        {
            let save = self.saving.take().unwrap();
            match state {
                UploadState::Complete => {
                    if self
                        .version
                        .acknowledge_copy(current, save.path.clone(), save.text)
                    {
                        published = Some(save.path);
                        self.notice = if self.dirty(cx) {
                            "已创建新文件；之后的编辑尚未保存。".into()
                        } else {
                            "已创建新文件。".into()
                        };
                    } else {
                        self.notice = format!("旧连接已创建 {}；当前草稿未改绑。", save.path);
                    }
                }
                UploadState::Failed(error) => self.notice = error,
                _ => self.notice = "已取消另存为，草稿仍保留。".into(),
            }
            cx.notify();
        }
        if !connected {
            let interrupted = self.compare_read.take().is_some() | self.naming.take().is_some();
            if interrupted {
                self.notice = "原连接已结束，草稿仍保留。".into();
                cx.notify();
            }
        } else if let Some(result) = self.compare_read.as_mut().and_then(|(_, work)| work.poll()) {
            let (draft, _) = self.compare_read.take().unwrap();
            match result.and_then(|text| Format::decode(text).map_err(str::to_owned)) {
                Ok((_, remote)) => {
                    let draft = draft.replace("\r\n", "\n");
                    let first_difference = first_difference(&remote, &draft);
                    let left = cx.new(|cx| EditorState::new(window, cx).default_value(remote));
                    let right = cx.new(|cx| EditorState::new(window, cx).default_value(draft));
                    let was_editing = self.focus.contains_focused(window, cx);
                    self.compared = Some(Comparison {
                        remote: left,
                        draft: right,
                        first_difference,
                    });
                    if was_editing {
                        self.focus(window, cx);
                    }
                    self.notice.clear();
                }
                Err(error) => self.notice = error,
            }
            cx.notify();
        }
        published
    }
}

impl Render for Document {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.current_owner(cx).is_some();
        let dirty = self.dirty(cx);
        let wrap = |id: &'static str, editor: &Entity<EditorState>, caption: &'static str| {
            div()
                .id(id)
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(div().text_sm().px_2().child(caption))
                .child(
                    div().flex_1().min_h(px(0.)).child(
                        Editor::new(editor)
                            .aria_label(caption)
                            .readonly(true)
                            .h_full(),
                    ),
                )
        };
        let frame = div()
            .id("remote-document")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(div().text_sm().truncate().child(self.version.path.clone()))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(if !connected {
                        "原连接已结束，无法保存到新连接。"
                    } else if dirty {
                        "有未保存修改"
                    } else {
                        "UTF-8 · 预览仅支持不覆盖另存为"
                    }),
            );
        if let Some(comparison) = &self.compared {
            let summary = comparison.first_difference.map_or_else(
                || "两个文本快照内容相同（忽略 BOM 和 CRLF/LF 差异）。".to_owned(),
                |line| format!("第一个不同处位于第 {line} 行。"),
            );
            return frame
                .child(div().text_sm().child(summary))
                .child(
                    div().child(
                        Button::new("compare-back")
                            .small()
                            .label("返回编辑")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.compared = None;
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .flex()
                        .gap_2()
                        .child(wrap(
                            "compare-remote",
                            &comparison.remote,
                            "远端快照（只读）",
                        ))
                        .child(wrap(
                            "compare-draft",
                            &comparison.draft,
                            "发起对比时的草稿（只读）",
                        )),
                );
        }
        let editor = self.editor.clone();
        let replace_editor = editor.clone();
        let busy = self.saving() || self.naming.is_some() || self.compare_read.is_some();
        let cancellable = self.saving.as_ref().is_some_and(|save| {
            matches!(
                save.observed,
                UploadState::Queued | UploadState::Running { .. }
            )
        });
        frame
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("editor-find")
                            .small()
                            .ghost()
                            .label("查找")
                            .on_click(move |_, _, cx| {
                                editor.update(cx, |state, cx| state.open_search(false, cx));
                            }),
                    )
                    .child(
                        Button::new("editor-replace")
                            .small()
                            .ghost()
                            .label("替换")
                            .on_click(move |_, _, cx| {
                                replace_editor.update(cx, |state, cx| state.open_search(true, cx));
                            }),
                    )
                    .child(
                        Button::new("editor-save-as")
                            .small()
                            .label("另存为…")
                            .disabled(!connected || busy)
                            .on_click(cx.listener(Self::begin_save_as)),
                    )
                    .when(cancellable, |row| {
                        row.child(
                            Button::new("editor-copy-cancel")
                                .small()
                                .ghost()
                                .label("取消另存为")
                                .on_click(cx.listener(Self::cancel_copy)),
                        )
                    })
                    .child(
                        Button::new("editor-compare")
                            .small()
                            .ghost()
                            .label("与远端比较")
                            .disabled(!connected || busy)
                            .on_click(cx.listener(Self::begin_compare)),
                    ),
            )
            .children(self.naming.as_ref().filter(|_| connected).map(|input| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .child(Input::new(input).small()),
                    )
                    .child(
                        Button::new("editor-as-confirm")
                            .small()
                            .label("创建新文件")
                            .on_click(cx.listener(Self::submit_as)),
                    )
                    .child(
                        Button::new("editor-as-cancel")
                            .small()
                            .ghost()
                            .label("取消")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.naming = None;
                                this.notice.clear();
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    )
            }))
            .when(!self.notice.is_empty(), |x| {
                x.child(div().text_sm().child(self.notice.clone()))
            })
            .child(
                div().flex_1().min_h(px(0.)).child(
                    Editor::new(&self.editor)
                        .aria_label("远程文本编辑器")
                        .h_full(),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{FileVersion, Format, TEXT_MAX_BYTES, first_difference, sibling};

    #[test]
    fn bom_and_crlf_round_trip_and_keep_original_convention() {
        let initial = "\u{feff}中\r\ne\u{301}\t\r\n";
        let (format, text) = Format::decode(initial.into()).unwrap();
        assert_eq!(text, "中\ne\u{301}\t\n");
        assert_eq!(format.encode(&text).unwrap(), initial);
        assert_eq!(
            format.encode(&(text + "末\n")).unwrap(),
            format!("{initial}末\r\n")
        );
    }

    #[test]
    fn refuses_lossy_newline_and_encoded_overflow() {
        assert!(Format::decode("a\r\nb\n".into()).is_err());
        assert!(Format::decode("a\rb".into()).is_err());
        let (format, _) = Format::decode("\u{feff}\r\n".into()).unwrap();
        assert!(format.encode(&"\n".repeat(TEXT_MAX_BYTES / 2)).is_err());
        assert!(format.encode("a\r\nb").is_err());
        assert!(format.encode("a\0b").is_err());
    }

    #[test]
    fn compare_marks_first_text_or_final_newline_difference() {
        assert_eq!(first_difference("甲\n乙\n", "甲\n乙\n"), None);
        assert_eq!(first_difference("甲\n乙\n", "甲\n丙\n"), Some(2));
        assert_eq!(first_difference("甲\n乙", "甲\n乙\n"), Some(3));
        assert_eq!(first_difference("甲\n乙", "甲"), Some(2));
    }

    #[test]
    fn copy_acknowledges_only_submitted_text_and_original_generation() {
        let mut version = FileVersion {
            generation: 3,
            path: "/x/original".into(),
            saved: "original".into(),
        };
        assert!(!version.acknowledge_copy(Some(4), "/x/stale".into(), "stale".into()));
        assert_eq!(version.path, "/x/original");
        assert_eq!(version.saved, "original");
        assert!(version.acknowledge_copy(Some(3), "/x/new".into(), "submitted".into()));
        assert_eq!(version.path, "/x/new");
        assert_eq!(version.saved, "submitted");
        assert_ne!(version.saved, "edited again during save");
        assert_ne!(version.saved, "original");
    }

    #[test]
    fn save_as_target_is_a_different_sibling() {
        assert_eq!(sibling("/a", "新.txt").as_deref(), Some("/新.txt"));
        assert_eq!(
            sibling("/mnt/home/a", "x y").as_deref(),
            Some("/mnt/home/x y")
        );
        for bad in ["a", ".", "..", "", " x", "x ", "x/y", "x\\y", "x\n"] {
            assert_eq!(sibling("/dir/a", bad), None);
        }
    }
}
