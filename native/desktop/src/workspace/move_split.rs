use std::rc::Rc;

use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable,
        button::{Button, ButtonVariants},
    },
    *,
};

use super::{Close, TabId, TerminalTab, Workspace};
use crate::split_view::SplitView;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Member {
    tab: TabId,
    pane: EntityId,
    generation: u64,
}

pub(super) struct MoveDraft {
    anchor: Member,
    ticket: Rc<()>,
    selected: Option<Member>,
}

impl MoveDraft {
    fn matches(
        &self,
        ticket: &Rc<()>,
        anchor: Option<Member>,
        source: Option<Member>,
        expected: Member,
    ) -> bool {
        Rc::ptr_eq(&self.ticket, ticket)
            && anchor == Some(self.anchor)
            && self.anchor.tab != expected.tab
            && self.anchor.pane != expected.pane
            && self.selected == Some(expected)
            && source == Some(expected)
    }
}

impl Workspace {
    fn move_member(&self, id: TabId, cx: &App) -> Option<Member> {
        let tab = self.tabs.iter().find(|tab| tab.id == id)?;
        let TerminalTab::One(pane) = &tab.view else {
            return None;
        };
        if pane.read(cx).is_saved_jump()
            || pane.read(cx).is_saved_advanced()
            || pane.read(cx).is_saved_x11()
        {
            return None;
        }
        if self.close_state(Close::Tab(id), cx).0.is_some() {
            return None;
        }
        Some(Member {
            tab: id,
            pane: pane.entity_id(),
            generation: pane.read(cx).file_generation()?,
        })
    }

    fn move_anchor(&self, cx: &App) -> Option<Member> {
        if !self.allows_open_connection()
            || self.shown_editor.is_some()
            || self.grow.is_some()
            || self.serial.is_some()
            || self.wsl_selecting()
            || !self.profiles.selection_idle()
        {
            return None;
        }
        self.move_member(self.active_tab?, cx)
    }

    pub(super) fn move_button(&self, cx: &Context<Self>) -> Option<Button> {
        let anchor = self.move_anchor(cx)?;
        let candidate = self
            .tabs
            .iter()
            .any(|tab| tab.id != anchor.tab && self.move_member(tab.id, cx).is_some());
        if !candidate && self.moving.is_none() {
            return None;
        }
        Some(
            Button::new("move-open-session")
                .label("移入会话…")
                .xsmall()
                .ghost()
                .disabled(self.moving.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.moving.is_none() && this.move_anchor(cx) == Some(anchor) {
                        this.invalidate_owner_transition(window);
                        this.advance_files_context();
                        this.moving = Some(MoveDraft {
                            anchor,
                            ticket: Rc::new(()),
                            selected: None,
                        });
                        cx.notify();
                    }
                })),
        )
    }

    fn confirm_move(
        &mut self,
        ticket: &Rc<()>,
        expected: Member,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.move_anchor(cx);
        let source = self.move_member(expected.tab, cx);
        let Some(draft) = self
            .moving
            .as_ref()
            .filter(|draft| draft.matches(ticket, anchor, source, expected))
        else {
            return;
        };
        let anchor_id = draft.anchor.tab;
        let source_index = self
            .tabs
            .iter()
            .position(|tab| tab.id == expected.tab)
            .expect("已核对来源标签");
        // 只释放旧标签及焦点监听。窗格和文件／传输状态按原 EntityId 保留。
        self.invalidate_owner_transition(window);
        let mut old = self.tabs.remove(source_index);
        old.focus_hooks.clear();
        let right = old.panes.pop().expect("已核对来源窗格");
        let right_title = old.title;
        let left = self.active_pane().expect("已核对目标窗格").clone();
        let ime = left.read(cx).shared_ime();
        right.update(cx, |view, cx| view.join_split_right(ime, cx));
        let hook = Self::bind_pane_focus(anchor_id, &right, window, cx);
        let split = cx.new(|cx| SplitView::from_panes(left.clone(), right.clone(), cx));
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == anchor_id)
            .expect("目标标签仍存在");
        tab.panes.push(right);
        tab.focus_hooks.push(hook);
        tab.view = TerminalTab::Split(split);
        tab.split_titles = Some([tab.title.clone(), right_title]);
        if self.close_notice == Some(Close::Tab(expected.tab)) {
            self.close_notice = None;
        }
        self.moving = None;
        self.advance_files_context();
        left.update(cx, |view, cx| view.mark_split_left(cx));
        left.read(cx).focus_handle().focus(window, cx);
        cx.notify();
    }

    pub(super) fn render_move_panel(&self, draft: &MoveDraft, cx: &Context<Self>) -> AnyElement {
        let anchor = self.move_anchor(cx);
        let valid = anchor == Some(draft.anchor);
        let selected = draft.selected;
        let can_commit = selected.is_some_and(|source| {
            draft.matches(
                &draft.ticket,
                anchor,
                self.move_member(source.tab, cx),
                source,
            )
        });
        let cancel = draft.ticket.clone();
        let confirm = draft.ticket.clone();
        let choices = self
            .tabs
            .iter()
            .filter(|tab| tab.id != draft.anchor.tab)
            .filter_map(|tab| {
                self.move_member(tab.id, cx)
                    .map(|member| (member, tab.title.clone()))
            });
        div()
            .id("move-open-session-panel")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .p_2()
            .child(div().text_sm().child(if valid {
                "选择已有的连接，移入当前标签成为窗格 B。"
            } else {
                "原会话已变化，请取消后重试。"
            }))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("move-open-session-confirm")
                            .small()
                            .label("确认移入")
                            .disabled(!can_commit)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(expected) = selected {
                                    this.confirm_move(&confirm, expected, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("move-open-session-cancel")
                            .small()
                            .ghost()
                            .label("取消")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .moving
                                    .as_ref()
                                    .is_some_and(|draft| Rc::ptr_eq(&draft.ticket, &cancel))
                                {
                                    this.invalidate_owner_transition(window);
                                    this.moving = None;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(choices.map(|(member, title)| {
                let ticket = draft.ticket.clone();
                div().child(
                    Button::new(("move-open-session-choice", member.tab.0))
                        .small()
                        .label(title)
                        .selected(selected == Some(member))
                        .disabled(!valid)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let anchor = this.move_anchor(cx);
                            let source = this.move_member(member.tab, cx);
                            if let Some(draft) = &mut this.moving
                                && Rc::ptr_eq(&ticket, &draft.ticket)
                                && anchor == Some(draft.anchor)
                                && source == Some(member)
                                && member.tab != draft.anchor.tab
                            {
                                draft.selected = Some(member);
                                cx.notify();
                            }
                        })),
                )
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{EntityId, Member, MoveDraft, Rc, TabId};

    #[test]
    fn move_rejects_stale_source_destination_and_reopened_draft() {
        let a = Member {
            tab: TabId(1),
            pane: EntityId::from(11_u64),
            generation: 1,
        };
        let b = Member {
            tab: TabId(2),
            pane: EntityId::from(22_u64),
            generation: 1,
        };
        let ticket = Rc::new(());
        let draft = MoveDraft {
            anchor: a,
            ticket: ticket.clone(),
            selected: Some(b),
        };
        assert!(draft.matches(&ticket, Some(a), Some(b), b));
        assert!(!draft.matches(&Rc::new(()), Some(a), Some(b), b));
        assert!(!draft.matches(&ticket, Some(a), None, b));
        assert!(!draft.matches(&ticket, Some(a), Some(Member { generation: 2, ..b }), b));
        assert!(!draft.matches(&ticket, Some(Member { pane: b.pane, ..a }), Some(b), b));
        assert!(!draft.matches(&ticket, Some(a), Some(a), a));
    }
}
