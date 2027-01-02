//! Native session organizer. All mutation callbacks carry exact stable
//! snapshots and a one-shot draft ticket; the store owns atomic persistence.
use super::*;

use gpui_kit::component::Selectable;
use session_core::profiles::{Group, GroupDeletePlan, GroupId, RECENT_LIMITS};
use std::collections::{BTreeMap, HashSet};
mod drag;
use drag::Target;

#[derive(Default)]
pub(super) struct OrganizerUi {
    draft: Option<OrganizerDraft>,
    collapsed: HashSet<GroupId>,
    active_drag: Option<Rc<()>>,
    drag_epoch: u64,
}

enum OrganizerDraft {
    Group {
        ticket: Rc<()>,
        expected: Option<Group>,
        parent: Option<Vec<Group>>,
        name: Entity<InputState>,
        color: Entity<InputState>,
    },
    Assign {
        ticket: Rc<()>,
        expected: SavedProfile,
        old: Option<GroupId>,
        parent: Option<Vec<Group>>,
    },
    Delete {
        ticket: Rc<()>,
        plan: GroupDeletePlan,
    },
}

impl OrganizerDraft {
    fn ticket(&self) -> &Rc<()> {
        match self {
            Self::Group { ticket, .. }
            | Self::Assign { ticket, .. }
            | Self::Delete { ticket, .. } => ticket,
        }
    }
}

impl OrganizerUi {
    pub(crate) fn invalidate_drag(&mut self) {
        self.active_drag = None;
        self.drag_epoch = self
            .drag_epoch
            .checked_add(1)
            .expect("organizer drag epoch exhausted");
    }

    pub(crate) fn invalidate_active_drag(&mut self) {
        if self.active_drag.is_some() {
            self.invalidate_drag();
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.draft.is_none()
    }
}

fn group_path_label(path: &[Group]) -> String {
    path.iter()
        .map(|group| group.name.as_str())
        .collect::<Vec<_>>()
        .join(" / ")
}

fn target_label(target: Option<&[Group]>, cx: &App) -> String {
    target
        .map(group_path_label)
        .unwrap_or_else(|| tr(cx, M::UngroupedRoot).into())
}

fn exact_group_path(store: &ProfileStore, path: &[Group]) -> bool {
    path.last().is_some_and(|leaf| {
        store
            .group_path(&leaf.id)
            .is_ok_and(|current| current == path)
    })
}

fn duplicate_label(name: &str, occupied: impl IntoIterator<Item = String>) -> String {
    let occupied: HashSet<_> = occupied.into_iter().map(|n| n.to_lowercase()).collect();
    let base = format!("{name} 副本");
    if !occupied.contains(&base.to_lowercase()) {
        return base;
    }
    for suffix in 2..=occupied.len().saturating_add(2) {
        let attempt = format!("{base} ({suffix})");
        if !occupied.contains(&attempt.to_lowercase()) {
            return attempt;
        }
    }
    unreachable!("there must be an unused numbered suffix")
}

fn group_color(value: &str) -> u32 {
    value
        .strip_prefix('#')
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .filter(|v| *v <= 0xffffff)
        .unwrap_or(0x4889dc)
}

fn organizer_id(prefix: &str, projection: &str, id: &str) -> SharedString {
    SharedString::from(format!("{prefix}:{projection}:{id}"))
}

impl Workspace {
    fn duplicate_profile(
        &mut self,
        expected: &SavedProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if store.get_by_id(&expected.id) != Some(expected)
            || store
                .verify_records(std::slice::from_ref(expected))
                .is_err()
        {
            self.profiles.message = Some(tr(cx, M::OriginalConnectionChanged).into());
            cx.notify();
            return;
        }
        let group = match store.organization(&expected.id).group {
            Some(id) => match store.group_path(&id) {
                Ok(path) => Some(path),
                Err(_) => return,
            },
            None => None,
        };
        let name = duplicate_label(
            &expected.profile.label,
            store
                .search_records("")
                .into_iter()
                .map(|r| r.profile.label.clone()),
        );
        self.edit_profile(Some(expected), window, cx);
        if let Some(form) = self
            .profiles
            .form
            .as_mut()
            .filter(|f| f.expected.as_ref() == Some(expected))
        {
            form.expected = None;
            form.duplicate = Some(expected.clone());
            form.group = group;
            form.fields[0].update(cx, |input, cx| input.set_value(name, window, cx));
            cx.notify();
        }
    }

    fn change_recent_limit(&mut self, old: usize, new: usize, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.profiles.selection_idle() || old == new {
            return;
        }
        self.profiles.organizer_ui.invalidate_drag();
        if let Some(store) = &mut self.profiles.store {
            self.profiles.message = Some(match store.set_recent_limit(old, new) {
                Ok(()) => tr(cx, M::RecentLimitSaved).into(),
                Err(err) => err.to_string(),
            });
            cx.notify();
        }
    }

    fn begin_group(
        &mut self,
        expected: Option<Group>,
        parent: Option<Vec<Group>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if parent.as_ref().is_some_and(|p| !exact_group_path(store, p))
            || expected
                .as_ref()
                .is_some_and(|old| !store.groups().contains(old))
        {
            self.profiles.message = Some(tr(cx, M::GroupChanged).into());
            cx.notify();
            return;
        }
        let name = expected.as_ref().map_or(String::new(), |g| g.name.clone());
        let color = expected
            .as_ref()
            .map_or("#4889dc".to_owned(), |g| g.color.clone());
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        self.profiles.organizer_ui.invalidate_drag();
        self.profiles.organizer_ui.draft = Some(OrganizerDraft::Group {
            ticket: Rc::new(()),
            expected,
            parent,
            name: cx.new(|cx| InputState::new(window, cx).default_value(name)),
            color: cx.new(|cx| InputState::new(window, cx).default_value(color)),
        });
        cx.notify();
    }

    fn begin_assign(&mut self, expected: SavedProfile, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if store.get_by_id(&expected.id) != Some(&expected) {
            self.profiles.message = Some(tr(cx, M::ConnectionChanged).into());
            cx.notify();
            return;
        }
        let old = store.organization(&expected.id).group;
        let parent = match old.as_ref().map(|id| store.group_path(id)).transpose() {
            Ok(value) => value,
            Err(error) => {
                self.profiles.message = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.profiles.pending_delete = None;
        self.profiles.message = None;
        self.profiles.organizer_ui.invalidate_drag();
        self.profiles.organizer_ui.draft = Some(OrganizerDraft::Assign {
            ticket: Rc::new(()),
            expected,
            old,
            parent,
        });
        cx.notify();
    }

    fn begin_group_delete(&mut self, expected: Group, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if !store.groups().contains(&expected) {
            return;
        }
        match store.group_delete_plan(&expected.id) {
            Ok(plan) => {
                self.profiles.pending_delete = None;
                self.profiles.message = None;
                self.profiles.organizer_ui.invalidate_drag();
                self.profiles.organizer_ui.draft = Some(OrganizerDraft::Delete {
                    ticket: Rc::new(()),
                    plan,
                });
            }
            Err(error) => self.profiles.message = Some(error.to_string()),
        }
        cx.notify();
    }

    fn organizer_parent(
        &mut self,
        ticket: &Rc<()>,
        target: Option<Vec<Group>>,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if target.as_ref().is_some_and(|p| !exact_group_path(store, p)) {
            return;
        }
        let Some(draft) = self
            .profiles
            .organizer_ui
            .draft
            .as_mut()
            .filter(|d| Rc::ptr_eq(d.ticket(), ticket))
        else {
            return;
        };
        match draft {
            OrganizerDraft::Group {
                expected, parent, ..
            } => {
                if expected.as_ref().is_some_and(|old| {
                    target
                        .as_ref()
                        .is_some_and(|path| path.iter().any(|g| g.id == old.id))
                }) {
                    return;
                }
                *parent = target;
            }
            OrganizerDraft::Assign { parent, .. } => *parent = target,
            OrganizerDraft::Delete { .. } => return,
        }
        cx.notify();
    }

    fn cancel_organizer(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if self.profiles_visible()
            && self
                .profiles
                .organizer_ui
                .draft
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(d.ticket(), ticket))
        {
            self.profiles.organizer_ui.draft = None;
            self.profiles.message = None;
            cx.notify();
        }
    }

    fn confirm_organizer(&mut self, ticket: &Rc<()>, cx: &mut Context<Self>) {
        if !self.profiles_visible() {
            return;
        }
        if self
            .profiles
            .organizer_ui
            .draft
            .as_ref()
            .is_none_or(|d| !Rc::ptr_eq(d.ticket(), ticket))
        {
            return;
        }
        let Some(store) = self.profiles.store.as_mut() else {
            return;
        };
        // Consume the one-shot confirmation before any persistent write.
        let draft = self
            .profiles
            .organizer_ui
            .draft
            .take()
            .expect("verified draft");
        let result = match &draft {
            OrganizerDraft::Group {
                expected,
                parent,
                name,
                color,
                ..
            } => store
                .save_group(
                    expected.as_ref(),
                    parent.as_deref(),
                    &name.read(cx).value(),
                    &color.read(cx).value(),
                )
                .map(|_| tr(cx, M::GroupSaved)),
            OrganizerDraft::Assign {
                expected,
                old,
                parent,
                ..
            } => store
                .assign_group(expected, old.as_ref(), parent.as_deref())
                .map(|_| tr(cx, M::GroupAssignmentUpdated)),
            OrganizerDraft::Delete { plan, .. } => {
                store.delete_group(plan).map(|_| tr(cx, M::GroupDeleted))
            }
        };
        self.profiles.message = Some(match result {
            Ok(message) => message.into(),
            Err(error) => {
                // Preserve editable values for validation corrections. A stale
                // destructive or assignment confirmation must be reopened.
                if matches!(draft, OrganizerDraft::Group { .. })
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    self.profiles.organizer_ui.draft = Some(draft);
                }
                error.to_string()
            }
        });
        cx.notify();
    }

    fn set_profile_favorite(&mut self, expected: &SavedProfile, old: bool, cx: &mut Context<Self>) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        self.profiles.organizer_ui.invalidate_drag();
        let Some(store) = self.profiles.store.as_mut() else {
            return;
        };
        self.profiles.message = Some(match store.set_favorite(expected, old, !old) {
            Ok(()) => {
                if old {
                    tr(cx, M::FavoriteRemoved).into()
                } else {
                    tr(cx, M::FavoriteAdded).into()
                }
            }
            Err(error) => error.to_string(),
        });
        self.profiles.pending_delete = None;
        cx.notify();
    }

    fn create_profile_in_group(
        &mut self,
        path: Vec<Group>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.profiles_visible() || !self.profiles.selection_idle() {
            return;
        }
        if !self
            .profiles
            .store
            .as_ref()
            .is_some_and(|store| exact_group_path(store, &path))
        {
            return;
        }
        self.edit_profile(None, window, cx);
        if let Some(form) = &mut self.profiles.form {
            form.group = Some(path);
            cx.notify();
        }
    }

    fn render_group_target_choices(
        &self,
        ticket: &Rc<()>,
        selected: Option<&[Group]>,
        exclude: Option<&GroupId>,
        cx: &Context<Self>,
    ) -> Div {
        let root_ticket = ticket.clone();
        let choices = self
            .profiles
            .store
            .as_ref()
            .map(|store| {
                store
                    .groups()
                    .iter()
                    .filter_map(|g| store.group_path(&g.id).ok())
                    .filter(|path| {
                        !exclude.is_some_and(|id| path.iter().any(|group| &group.id == id))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::Target),
                target_label(selected, cx)
            )))
            .child(
                div()
                    .id("organizer-parent-choices")
                    .max_h(px(180.))
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .child(
                        Button::new("organizer-parent-root")
                            .xsmall()
                            .ghost()
                            .selected(selected.is_none())
                            .label(tr(cx, M::UngroupedRoot))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.organizer_parent(&root_ticket, None, cx)
                            })),
                    )
                    .children(choices.into_iter().map(|path| {
                        let id = path.last().expect("nonempty path").id.as_str().to_owned();
                        let selected_now = selected == Some(path.as_slice());
                        let choice_ticket = ticket.clone();
                        div().child(
                            Button::new(organizer_id("organizer-parent", "choice", &id))
                                .xsmall()
                                .ghost()
                                .selected(selected_now)
                                .label(group_path_label(&path))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.organizer_parent(&choice_ticket, Some(path.clone()), cx)
                                })),
                        )
                    })),
            )
    }

    pub(super) fn render_organizer_draft(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let draft = self.profiles.organizer_ui.draft.as_ref()?;
        let confirm = draft.ticket().clone();
        let cancel = confirm.clone();
        let base = div().flex().flex_col().gap_2().p_1();
        let base = match draft {
            OrganizerDraft::Group {
                ticket,
                expected,
                parent,
                name,
                color,
            } => base
                .child(div().text_sm().child(if expected.is_some() {
                    tr(cx, M::EditGroup)
                } else {
                    tr(cx, M::NewGroup)
                }))
                .child(div().text_xs().child(tr(cx, M::Name)))
                .child(Input::new(name).small())
                .child(div().text_xs().child(tr(cx, M::GroupColor)))
                .child(Input::new(color).small())
                .child(self.render_group_target_choices(
                    ticket,
                    parent.as_deref(),
                    expected.as_ref().map(|g| &g.id),
                    cx,
                )),
            OrganizerDraft::Assign {
                ticket,
                expected,
                parent,
                ..
            } => base
                .child(div().text_sm().child(format!(
                    "{}: {}",
                    tr(cx, M::MoveConnection),
                    expected.profile.label
                )))
                .child(self.render_group_target_choices(ticket, parent.as_deref(), None, cx)),
            OrganizerDraft::Delete { plan, .. } => {
                let root = self
                    .profiles
                    .store
                    .as_ref()
                    .and_then(|store| store.group_path(&plan.root).ok())
                    .map(|p| group_path_label(&p))
                    .unwrap_or_else(|| tr(cx, M::ChangedGroup).into());
                base.child(
                    div()
                        .text_sm()
                        .child(format!("{}: {root}", tr(cx, M::DeleteGroup))),
                )
                .child(div().text_xs().child(connection_text(
                    cx,
                    ConnectionText::DeleteGroups {
                        groups: plan.groups.len(),
                        members: plan.members.len(),
                    },
                )))
                .child(
                    div()
                        .id("organizer-delete-members")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .children(plan.members.iter().map(|(profile, _)| {
                            div().text_xs().child(profile.profile.label.clone())
                        })),
                )
            }
        };
        Some(
            base.child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        Button::new("organizer-confirm")
                            .small()
                            .label(if matches!(draft, OrganizerDraft::Delete { .. }) {
                                tr(cx, M::ConfirmDeleteGroup)
                            } else {
                                tr(cx, M::Save)
                            })
                            .when(
                                matches!(draft, OrganizerDraft::Delete { .. }),
                                Button::danger,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_organizer(&confirm, cx)
                            })),
                    )
                    .child(
                        Button::new("organizer-cancel")
                            .small()
                            .ghost()
                            .label(tr(cx, M::Back))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel_organizer(&cancel, cx)
                            })),
                    ),
            )
            .into_any_element(),
        )
    }

    fn render_organized_profile(
        &self,
        projection: &str,
        profile: &SavedProfile,
        cx: &Context<Self>,
    ) -> Div {
        let selected = profile.clone();
        let edit = selected.clone();
        let ephemeral = selected.clone();
        let duplicate = selected.clone();
        let delete = selected.clone();
        #[cfg(target_os = "linux")]
        let x11 = selected.clone();
        let assign = selected.clone();
        let favorite = selected.clone();
        let org = self
            .profiles
            .store
            .as_ref()
            .map(|s| s.organization(&profile.id))
            .unwrap_or_default();
        let old = org.favorite;
        let id = profile.id.as_str();
        let pending = self.profiles.pending_delete.as_ref() == Some(profile);
        div()
            .flex()
            .flex_col()
            .p_1()
            .child(self.drag_label(projection, profile, cx))
            .child(div().text_xs().truncate().child(format!(
                "{}@{}{}",
                profile.profile.user,
                profile.profile.address,
                super::profile_route_suffix_localized(&profile.profile, cx)
            )))
            .when(profile.profile.auth == ProfileAuth::Password, |row| {
                row.child(div().text_xs().child(tr(cx, M::OneTimePassword)))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new(organizer_id("profile-open", projection, id))
                            .label(tr(cx, M::Connect))
                            .xsmall()
                            .disabled(!self.allows_open_connection())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_profile(&selected, window, cx)
                            })),
                    )
                    .children(self.can_review_ephemeral_proxy(profile).then(|| {
                        Button::new(organizer_id(
                            "profile-ephemeral-proxy-preview",
                            projection,
                            id,
                        ))
                        .label(tr(cx, M::EphemeralProxyPreview))
                        .xsmall()
                        .ghost()
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.begin_ephemeral_proxy_draft(&ephemeral, window, cx)
                            },
                        ))
                    }))
                    .children({
                        #[cfg(target_os = "linux")]
                        {
                            self.can_open_x11_setup(profile).then(|| {
                                Button::new(organizer_id("profile-x11", projection, id))
                                    .label("X11…")
                                    .xsmall()
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.open_x11_setup(&x11, w, cx)
                                    }))
                            })
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            None::<Button>
                        }
                    })
                    .child(
                        Button::new(organizer_id("profile-edit", projection, id))
                            .label(tr(cx, M::Edit))
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_profile(Some(&edit), window, cx)
                            })),
                    )
                    .child(
                        Button::new(organizer_id("profile-duplicate", projection, id))
                            .label(tr(cx, M::Duplicate))
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.duplicate_profile(&duplicate, window, cx)
                            })),
                    )
                    .child(
                        Button::new(organizer_id("profile-assign", projection, id))
                            .label(tr(cx, M::GroupPicker))
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.begin_assign(assign.clone(), cx)
                            })),
                    )
                    .child(
                        Button::new(organizer_id("profile-favorite", projection, id))
                            .label(if old {
                                tr(cx, M::Unfavorite)
                            } else {
                                tr(cx, M::Favorite)
                            })
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_profile_favorite(&favorite, old, cx)
                            })),
                    )
                    .child(
                        Button::new(organizer_id("profile-delete", projection, id))
                            .label(if pending {
                                tr(cx, M::ConfirmDelete)
                            } else {
                                tr(cx, M::Delete)
                            })
                            .xsmall()
                            .ghost()
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.delete_profile(&delete, cx)),
                            ),
                    ),
            )
    }

    fn render_group_node(
        &self,
        group: &Group,
        store: &ProfileStore,
        rows: &BTreeMap<Option<GroupId>, Vec<&SavedProfile>>,
        visible: Option<&HashSet<GroupId>>,
        depth: usize,
        cx: &Context<Self>,
    ) -> Div {
        let id = group.id.clone();
        let id_for_toggle = id.clone();
        let searching = visible.is_some();
        let expanded = searching || !self.profiles.organizer_ui.collapsed.contains(&id);
        let path = store.group_path(&id).expect("validated group path");
        let child_path = path.clone();
        let profile_path = path.clone();
        let edit_parent = path
            .get(..path.len() - 1)
            .filter(|p| !p.is_empty())
            .map(<[Group]>::to_vec);
        let edit = group.clone();
        let batch_group = group.clone();
        let delete = edit.clone();
        let scope = id.as_str().to_owned();
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pl(px((depth.min(8) * 5) as f32))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(organizer_id("group-expand", "tree", &scope))
                            .xsmall()
                            .ghost()
                            .label(if expanded { "▾" } else { "▸" })
                            .disabled(searching)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.profiles_visible()
                                    && this.profiles.selection_idle()
                                    && this.profiles.store.as_ref().is_some_and(|store| {
                                        store.groups().iter().any(|g| g.id == id_for_toggle)
                                    })
                                {
                                    this.profiles.organizer_ui.invalidate_drag();
                                    if !this.profiles.organizer_ui.collapsed.remove(&id_for_toggle)
                                    {
                                        this.profiles
                                            .organizer_ui
                                            .collapsed
                                            .insert(id_for_toggle.clone());
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .size(px(10.))
                            .rounded_sm()
                            .bg(rgb(group_color(&group.color))),
                    )
                    .child(
                        self.drop_header(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_sm()
                                .truncate()
                                .child(group.name.clone()),
                            Target::Group(path.clone()),
                            cx,
                        ),
                    ),
            )
            .when(expanded, |node| {
                node.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            Button::new(organizer_id("group-new-child", "tree", &scope))
                                .xsmall()
                                .ghost()
                                .label(tr(cx, M::NewSubgroup))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_group(None, Some(child_path.clone()), window, cx)
                                })),
                        )
                        .child(
                            Button::new(organizer_id("group-connect-all", "tree", &scope))
                                .xsmall()
                                .ghost()
                                .label(tr(cx, M::BatchConnect))
                                .disabled(!self.can_begin_group_connect())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_group_connect(&batch_group, window, cx)
                                })),
                        )
                        .child(
                            Button::new(organizer_id("group-new-profile", "tree", &scope))
                                .xsmall()
                                .ghost()
                                .label(tr(cx, M::NewConnection))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.create_profile_in_group(profile_path.clone(), window, cx)
                                })),
                        )
                        .child(
                            Button::new(organizer_id("group-edit", "tree", &scope))
                                .xsmall()
                                .ghost()
                                .label(tr(cx, M::EditGroup))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_group(
                                        Some(edit.clone()),
                                        edit_parent.clone(),
                                        window,
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(organizer_id("group-delete", "tree", &scope))
                                .xsmall()
                                .ghost()
                                .label(tr(cx, M::DeleteGroup))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.begin_group_delete(delete.clone(), cx)
                                })),
                        ),
                )
                .children(
                    rows.get(&Some(id.clone()))
                        .into_iter()
                        .flat_map(|items| items.iter())
                        .map(|profile| self.render_organized_profile(&scope, profile, cx)),
                )
                .children(
                    store
                        .groups()
                        .iter()
                        .filter(|child| {
                            child.parent.as_ref() == Some(&id)
                                && visible.is_none_or(|ids| ids.contains(&child.id))
                        })
                        .map(|child| {
                            self.render_group_node(child, store, rows, visible, depth + 1, cx)
                        }),
                )
            })
    }

    pub(super) fn render_organizer(
        &self,
        query: &str,
        rows: &[&SavedProfile],
        cx: &Context<Self>,
    ) -> Div {
        let Some(store) = self.profiles.store.as_ref() else {
            return div().text_sm().child(tr(cx, M::ProfileStoreUnreadable));
        };
        let searching = !query.trim().is_empty();
        let mut by_group: BTreeMap<Option<GroupId>, Vec<&SavedProfile>> = BTreeMap::new();
        let mut visible = HashSet::new();
        let row_ids: HashSet<_> = rows.iter().map(|row| &row.id).collect();
        for row in rows {
            by_group
                .entry(store.organization(&row.id).group)
                .or_default()
                .push(row);
        }
        for id in by_group.keys().flatten() {
            if let Ok(path) = store.group_path(id) {
                visible.extend(path.into_iter().map(|group| group.id));
            }
        }
        let recent_limit = store.recent_limit();
        let (favorites, recent) = store.projections();
        let favorites: Vec<_> = favorites
            .into_iter()
            .filter(|row| row_ids.contains(&row.id))
            .collect();
        let recent: Vec<_> = recent
            .into_iter()
            .filter(|row| row_ids.contains(&row.id))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .py_1()
            .child(
                Button::new("organizer-new-root-group")
                    .small()
                    .ghost()
                    .label(tr(cx, M::NewGroupPicker))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.begin_group(None, None, window, cx)),
                    ),
            )
            .child(div().text_sm().child(tr(cx, M::Favorite)))
            .when(favorites.is_empty(), |root| {
                root.child(div().text_xs().child(tr(cx, M::NoFavorites)))
            })
            .children(
                favorites
                    .into_iter()
                    .map(|profile| self.render_organized_profile("favorites", profile, cx)),
            )
            .child(div().text_sm().child(tr(cx, M::RecentConnections)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .items_center()
                    .child(div().text_xs().child(tr(cx, M::DisplayCount)))
                    .children(RECENT_LIMITS.into_iter().map(|value| {
                        Button::new(SharedString::from(format!(
                            "organizer-recent-limit-{value}"
                        )))
                        .xsmall()
                        .ghost()
                        .selected(value == recent_limit)
                        .label(value.to_string())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.change_recent_limit(recent_limit, value, cx)
                        }))
                    })),
            )
            .when(recent.is_empty(), |root| {
                root.child(div().text_xs().child(tr(cx, M::NoRecent)))
            })
            .children(
                recent
                    .into_iter()
                    .map(|profile| self.render_organized_profile("recent", profile, cx)),
            )
            .children(
                store
                    .groups()
                    .iter()
                    .filter(|group| {
                        group.parent.is_none() && (!searching || visible.contains(&group.id))
                    })
                    .map(|group| {
                        self.render_group_node(
                            group,
                            store,
                            &by_group,
                            searching.then_some(&visible),
                            0,
                            cx,
                        )
                    }),
            )
            .child(self.drop_header(
                div().p_1().text_sm().child(tr(cx, M::UngroupedDrop)),
                Target::Root,
                cx,
            ))
            .children(
                by_group
                    .get(&None)
                    .into_iter()
                    .flat_map(|items| items.iter())
                    .map(|profile| self.render_organized_profile("root", profile, cx)),
            )
            .when(rows.is_empty(), |root| {
                root.child(div().text_xs().child(if searching {
                    tr(cx, M::NoMatchingConnections)
                } else {
                    tr(cx, M::NoSavedYet)
                }))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{duplicate_label, group_color, organizer_id};
    #[test]
    fn duplicate_label_uses_case_insensitive_numbered_copy() {
        assert_eq!(
            duplicate_label("SSH", ["ssh 副本".into(), "SSH 副本 (2)".into()]),
            "SSH 副本 (3)"
        );
        assert_eq!(duplicate_label("雪", []), "雪 副本");
    }
    #[test]
    fn projection_namespaces_keep_same_profile_actions_distinct() {
        assert_ne!(
            organizer_id("profile-open", "root", "same-id"),
            organizer_id("profile-open", "favorites", "same-id")
        );
        assert_ne!(
            organizer_id("profile-open", "favorites", "same-id"),
            organizer_id("profile-open", "recent", "same-id")
        );
        assert_ne!(
            organizer_id("profile-open", "root", "same-id"),
            organizer_id("profile-delete", "root", "same-id")
        );
        assert_eq!(group_color("#123456"), 0x123456);
        assert_eq!(group_color("oops"), 0x4889dc);
    }
}
