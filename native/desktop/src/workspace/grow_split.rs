use std::rc::Rc;

use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable,
        button::{Button, ButtonVariants},
        input::Input,
    },
    *,
};
use session_core::profiles::SavedProfile;

use super::{TabId, TerminalTab, Workspace};
use crate::{
    localization::{UiMessage as M, tr},
    split_view::SplitView,
    ssh_view::SshView,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Origin {
    tab: TabId,
    pane: EntityId,
    generation: u64,
}

pub(super) struct GrowDraft {
    origin: Origin,
    ticket: Rc<()>,
    selected: Option<SavedProfile>,
    message: Option<String>,
}

impl GrowDraft {
    fn is_current(&self, ticket: &Rc<()>, origin: Option<Origin>) -> bool {
        Rc::ptr_eq(&self.ticket, ticket) && origin == Some(self.origin)
    }
}

impl Workspace {
    fn grow_origin(&self, cx: &App) -> Option<Origin> {
        if !self.allows_open_connection()
            || self.moving.is_some()
            || self.shown_editor.is_some()
            || self.serial.is_some()
            || self.wsl_selecting()
            || !self.profiles.available_for_grow()
        {
            return None;
        }
        let tab = self.active()?;
        let TerminalTab::One(pane) = &tab.view else {
            return None;
        };
        if pane.read(cx).is_saved_jump()
            || pane.read(cx).is_saved_advanced()
            || pane.read(cx).is_saved_vault()
            || pane.read(cx).is_saved_x11()
        {
            return None;
        }
        Some(Origin {
            tab: tab.id,
            pane: pane.entity_id(),
            generation: pane.read(cx).file_generation()?,
        })
    }

    pub(super) fn grow_button(&self, cx: &Context<Self>) -> Option<Button> {
        let origin = self.grow_origin(cx)?;
        Some(
            Button::new("native-grow-split")
                .label("新增窗格…")
                .xsmall()
                .ghost()
                .disabled(self.grow.is_some())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.grow.is_none() && this.grow_origin(cx) == Some(origin) {
                        this.invalidate_owner_transition(window);
                        this.advance_files_context();
                        this.grow = Some(GrowDraft {
                            origin,
                            ticket: Rc::new(()),
                            selected: None,
                            message: None,
                        });
                        cx.notify();
                    }
                })),
        )
    }

    fn choose_grow_profile(
        &mut self,
        ticket: &Rc<()>,
        selected: &SavedProfile,
        cx: &mut Context<Self>,
    ) {
        let origin = self.grow_origin(cx);
        let valid = self.profiles.current_profile(&selected.id) == Some(selected);
        if let Some(draft) = &mut self.grow
            && draft.is_current(ticket, origin)
        {
            if valid && selected.profile.advanced_options().is_some() {
                // Keep an existing selection intact; do not replace it with
                // an unsupported row, even if a stale click is delivered.
                draft.message = Some(tr(cx, M::AdvancedSshMultiPaneUnsupported).into());
            } else {
                draft.selected = valid.then(|| selected.clone());
                draft.message = (!valid).then(|| "配置已变化，请重新选择。".into());
            }
            cx.notify();
        }
    }

    fn confirm_grow(
        &mut self,
        ticket: &Rc<()>,
        expected: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = self.grow_origin(cx);
        let Some(draft) = self.grow.as_mut().filter(|d| d.is_current(ticket, origin)) else {
            return;
        };
        if draft.selected.as_ref() != Some(expected) {
            return;
        }
        let Some(current) = self
            .profiles
            .current_profile(&expected.id)
            .filter(|p| *p == expected)
        else {
            draft.selected = None;
            draft.message = Some("配置已变化，请重新选择。".into());
            cx.notify();
            return;
        };
        if let Err(error) = self
            .profiles
            .verify_profile_selection(std::slice::from_ref(expected))
        {
            draft.selected = None;
            draft.message = Some(error.to_string());
            cx.notify();
            return;
        }
        if current.profile.advanced_options().is_some() {
            draft.message = Some(tr(cx, M::AdvancedSshMultiPaneUnsupported).into());
            cx.notify();
            return;
        }
        let target = match current.profile.target() {
            Ok(value) => value,
            Err(error) => {
                draft.message = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let initial_dir = current.profile.initial_dir.clone();
        let right_title = current.profile.label.clone();
        let tab_id = draft.origin.tab;
        self.invalidate_owner_transition(window);
        let left = self.active_pane().expect("已核对原窗格").clone();
        let ime = left.read(cx).shared_ime();
        let right = cx.new(|cx| SshView::new(target, "窗格 B · ", false, ime, window, cx));
        right.update(cx, |pane, _| pane.bind_saved_origin(expected.clone()));
        let hook = self.register_pane(tab_id, &right, initial_dir, window, cx);
        let split = cx.new(|cx| SplitView::from_panes(left.clone(), right.clone(), cx));
        let tab = self
            .tabs
            .iter_mut()
            .find(|tab| tab.id == tab_id)
            .expect("已核对原标签");
        tab.panes.push(right);
        tab.focus_hooks.push(hook);
        tab.view = TerminalTab::Split(split);
        tab.split_titles = Some([tab.title.clone(), right_title]);
        self.grow = None;
        left.update(cx, |pane, cx| pane.mark_split_left(cx));
        left.read(cx).focus_handle().focus(window, cx);
        cx.notify();
    }

    pub(super) fn render_grow_panel(&self, draft: &GrowDraft, cx: &Context<Self>) -> AnyElement {
        let valid = self.grow_origin(cx) == Some(draft.origin);
        let ticket = draft.ticket.clone();
        let picked = draft.selected.clone();
        let selected_id = picked.as_ref().map(|p| p.id.clone());
        let confirm_ticket = ticket.clone();
        let cancel_ticket = ticket.clone();
        let profiles = self.profiles.grow_profiles(cx);
        div()
            .id("native-grow-profile-list")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .p_2()
            .child(div().text_sm().child("保留当前连接，为窗格 B 新建连接。"))
            .child(Input::new(self.profiles.grow_search()).small())
            .child(div().text_sm().child(if !valid {
                "原会话已变化，请取消后重新开始。".to_owned()
            } else {
                format!(
                    "B：{}",
                    picked
                        .as_ref()
                        .map_or("未选择", |p| p.profile.label.as_str())
                )
            }))
            .children(
                draft
                    .message
                    .iter()
                    .cloned()
                    .map(|text| div().text_sm().child(text)),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("native-grow-confirm")
                            .small()
                            .label("连接窗格 B")
                            .disabled(
                                !valid
                                    || picked
                                        .as_ref()
                                        .is_none_or(|row| row.profile.advanced_options().is_some()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(expected) = &picked {
                                    this.confirm_grow(&confirm_ticket, expected, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("native-grow-cancel")
                            .small()
                            .ghost()
                            .label("取消")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if this
                                    .grow
                                    .as_ref()
                                    .is_some_and(|d| Rc::ptr_eq(&d.ticket, &cancel_ticket))
                                {
                                    this.invalidate_owner_transition(window);
                                    this.grow = None;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(profiles.into_iter().enumerate().map(|(index, profile)| {
                let snapshot = profile.clone();
                let row_ticket = ticket.clone();
                let unsupported = profile.profile.advanced_options().is_some();
                div()
                    .child(
                        Button::new(("native-grow-profile", index))
                            .small()
                            .label(if unsupported {
                                format!(
                                    "{} · {}",
                                    profile.profile.label,
                                    tr(cx, M::AdvancedSshMultiPaneUnsupported)
                                )
                            } else {
                                profile.profile.label.clone()
                            })
                            .selected(selected_id.as_ref() == Some(&profile.id))
                            .disabled(!valid || unsupported)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_grow_profile(&row_ticket, &snapshot, cx);
                            })),
                    )
                    .child(div().text_xs().truncate().child(format!(
                        "{}@{}",
                        profile.profile.user, profile.profile.address
                    )))
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{EntityId, GrowDraft, Origin, Rc, TabId};

    #[test]
    fn draft_rejects_reopened_picker_reconnected_pane_and_other_tab() {
        let origin = Origin {
            tab: TabId(1),
            pane: EntityId::from(2_u64),
            generation: 3,
        };
        let ticket = Rc::new(());
        let draft = GrowDraft {
            origin,
            ticket: ticket.clone(),
            selected: None,
            message: None,
        };
        assert!(draft.is_current(&ticket, Some(origin)));
        assert!(!draft.is_current(&Rc::new(()), Some(origin)));
        assert!(!draft.is_current(&ticket, None));
        assert!(!draft.is_current(
            &ticket,
            Some(Origin {
                generation: 4,
                ..origin
            })
        ));
        assert!(!draft.is_current(
            &ticket,
            Some(Origin {
                tab: TabId(4),
                ..origin
            })
        ));
        assert!(!draft.is_current(
            &ticket,
            Some(Origin {
                pane: EntityId::from(4_u64),
                ..origin
            })
        ));
    }
}
