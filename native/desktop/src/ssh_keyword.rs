//! Per-pane transient literal keyword highlighting. Editing is local, cancel
//! never changes the renderer, and an old dialog cannot act on a new session.
use super::*;
use gpui_kit::component::{
    WindowExt,
    dialog::DialogId,
    input::{Input as TextInput, InputState},
};
use terminal_runtime::keyword::{Error, Kind, MAX_RULES, Matcher, Rule};

impl SshView {
    pub(super) fn current_keywords(&self) -> Option<&Matcher> {
        let (generation, matcher) = self.keywords.as_ref()?;
        (self.is_ssh()
            && self.session.status() == &PaneStatus::Connected
            && self.session.generation() == *generation)
            .then_some(matcher)
    }
    fn keyword_live(&self, generation: u64) -> bool {
        self.is_ssh()
            && self.session.status() == &PaneStatus::Connected
            && self.session.generation() == generation
    }
    pub(super) fn open_keywords(
        &mut self,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.keyword_live(generation)
            || window.has_active_dialog(cx)
            || !window.is_window_active()
        {
            return;
        }
        self.abandon_ime();
        let rules = self
            .current_keywords()
            .map_or_else(Vec::new, |m| m.rules().to_vec());
        let closed = Rc::new(Cell::new(false));
        let owner = cx.weak_entity();
        let mut rows = Vec::new();
        for (id, rule) in rules.into_iter().enumerate() {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(rule.text));
            rows.push(Row {
                id,
                kind: rule.kind,
                input,
            });
        }
        let next = rows.len();
        let child = cx.new(|_| Draft {
            owner,
            generation,
            rows,
            next,
            closed: closed.clone(),
            dialog: None,
            notice: None,
        });
        let child_render = child.clone();
        let closed_render = closed.clone();
        let dialog = window.open_dialog(cx, move |dialog, window, _cx| {
            let closed = closed_render.clone();
            dialog
                .title("当前 SSH 窗格关键词高亮")
                .width((window.viewport_size().width - px(60.)).clamp(px(360.), px(660.)))
                .child(
                    div()
                        .h((window.viewport_size().height * 0.55).clamp(px(180.), px(440.)))
                        .child(child_render.clone()),
                )
                .on_close(move |_, _, _| closed.set(true))
        });
        child.update(cx, |draft, _| draft.dialog = Some(dialog));
        cx.notify();
    }
}
struct Row {
    id: usize,
    kind: Kind,
    input: Entity<InputState>,
}
struct Draft {
    owner: WeakEntity<SshView>,
    generation: u64,
    rows: Vec<Row>,
    next: usize,
    closed: Rc<Cell<bool>>,
    dialog: Option<DialogId>,
    notice: Option<&'static str>,
}
impl Draft {
    fn live(&self, cx: &App) -> bool {
        !self.closed.get()
            && self
                .owner
                .upgrade()
                .is_some_and(|v| v.read(cx).keyword_live(self.generation))
    }
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.closed.set(true);
        if let Some(id) = self.dialog.take() {
            window.close_dialog_by_id(id, cx);
        }
        cx.notify();
    }
    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(cx) || self.rows.len() >= MAX_RULES {
            return;
        }
        let Some(next) = self.next.checked_add(1) else {
            return;
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("字面关键词"));
        self.rows.push(Row {
            id: self.next,
            kind: Kind::Error,
            input: input.clone(),
        });
        self.next = next;
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.notice = None;
        cx.notify();
    }
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live(cx)
            || !window.is_window_active()
            || self.rows.iter().any(|r| r.input.read(cx).is_composing())
        {
            return;
        }
        let rules = self
            .rows
            .iter()
            .map(|r| Rule {
                text: r.input.read(cx).text().to_string(),
                kind: r.kind,
            })
            .collect();
        let matcher = match Matcher::new(rules) {
            Ok(m) => m,
            Err(e) => {
                self.notice = Some(match e {
                    Error::Count => "最多24条。",
                    Error::Text => "关键词需非空、无首尾空白/控制字符且最多64个UTF-16码元。",
                    Error::Duplicate => "存在不区分大小写的重复关键词。",
                    Error::Pattern => "关键词编译失败。",
                });
                cx.notify();
                return;
            }
        };
        let generation = self.generation;
        let applied = self
            .owner
            .update(cx, |pane, cx| {
                if !pane.keyword_live(generation) {
                    return false;
                }
                pane.keywords = (!matcher.rules().is_empty()).then_some((generation, matcher));
                cx.notify();
                true
            })
            .unwrap_or(false);
        if applied {
            self.close(window, cx);
        } else {
            self.notice = Some("原连接已结束，没有应用。请重新打开。");
            cx.notify();
        }
    }
}
fn label(k: Kind) -> &'static str {
    match k {
        Kind::Error => "错误（红）",
        Kind::Warning => "警告（黄）",
        Kind::Success => "成功（绿）",
    }
}
fn next_kind(k: Kind) -> Kind {
    match k {
        Kind::Error => Kind::Warning,
        Kind::Warning => Kind::Success,
        Kind::Success => Kind::Error,
    }
}
impl Render for Draft {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.live(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .child(div().text_sm().child(
                "仅影响本次 SSH 窗格的显示，断开后清空。已有 ANSI 样式、原始文本及复制内容不变。",
            ))
            .child(
                div()
                    .id("keyword-draft-rows")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(self.rows.iter().map(|row| {
                        let id = row.id;
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .child(TextInput::new(&row.input)),
                            )
                            .child(
                                Button::new(("keyword-kind", id))
                                    .small()
                                    .label(label(row.kind))
                                    .disabled(!live)
                                    .on_click(cx.listener(move |d, _, _, cx| {
                                        if d.live(cx)
                                            && let Some(r) = d.rows.iter_mut().find(|r| r.id == id)
                                        {
                                            r.kind = next_kind(r.kind);
                                            d.notice = None;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("keyword-remove", id))
                                    .small()
                                    .label("删除")
                                    .disabled(!live)
                                    .on_click(cx.listener(move |d, _, _, cx| {
                                        if d.live(cx) {
                                            d.rows.retain(|r| r.id != id);
                                            d.notice = None;
                                            cx.notify();
                                        }
                                    })),
                            )
                    })),
            )
            .child(div().text_xs().child(self.notice.unwrap_or(if live {
                "添加24条以内字面关键词；点击颜色切换。删除所有条目再应用可清空。"
            } else {
                "原窗格连接已结束；无法应用。"
            })))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("keyword-add")
                            .label("添加关键词")
                            .disabled(!live || self.rows.len() >= MAX_RULES)
                            .on_click(cx.listener(|d, _, w, cx| d.add(w, cx))),
                    )
                    .child(
                        Button::new("keyword-apply")
                            .label("应用")
                            .disabled(!live)
                            .on_click(cx.listener(|d, _, w, cx| d.apply(w, cx))),
                    )
                    .child(
                        Button::new("keyword-cancel")
                            .label("取消")
                            .on_click(cx.listener(|d, _, w, cx| d.close(w, cx))),
                    ),
            )
    }
}
