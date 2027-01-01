//! Metadata-only organizer UI on the same ProtocolStore/CAS receipt lane.
//! No cross-store group references, drag re-routing, or runtime starts.
use super::*;
use session_core::profiles::protocol_templates::ProtocolGroupDeletePlan;

#[derive(Clone, Eq, PartialEq)]
struct GroupRaw {
    name: String,
    color: String,
    parent: Option<Vec<Group>>,
}
pub(super) struct GroupForm {
    ticket: Rc<()>,
    expected: Option<Group>,
    name: Entity<InputState>,
    color: Entity<InputState>,
    parent: Option<Vec<Group>>,
    review: Option<(Rc<()>, GroupRaw)>,
    _subscriptions: Vec<Subscription>,
}
impl GroupForm {
    fn raw(&self, cx: &App) -> GroupRaw {
        GroupRaw {
            name: self.name.read(cx).value().to_string(),
            color: self.color.read(cx).value().to_string(),
            parent: self.parent.clone(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.name.read(cx).is_composing() || self.color.read(cx).is_composing()
    }
}
pub(super) struct Assign {
    ticket: Rc<()>,
    revision: Rc<()>,
    row: ProtocolTemplate,
    old: Option<GroupId>,
    parent: Option<Vec<Group>>,
}
pub(super) enum GroupDraft {
    Form(Box<GroupForm>),
    Assign(Box<Assign>),
    Delete(Rc<()>, ProtocolGroupDeletePlan),
}
impl GroupDraft {
    fn ticket(&self) -> &Rc<()> {
        match self {
            Self::Form(f) => &f.ticket,
            Self::Assign(a) => &a.ticket,
            Self::Delete(ticket, _) => ticket,
        }
    }
    pub(super) fn composing(&self, cx: &App) -> bool {
        matches!(self,Self::Form(f) if f.composing(cx))
    }
    pub(super) fn invalidate_review(&mut self) -> bool {
        match self {
            Self::Form(f) => f.review.take().is_some(),
            _ => false,
        }
    }
}
pub(super) enum GroupMutation {
    Save {
        expected: Option<Group>,
        parent: Option<Vec<Group>>,
        name: String,
        color: String,
    },
    Assign(ProtocolTemplate, Option<GroupId>, Option<Vec<Group>>),
    Delete(ProtocolGroupDeletePlan),
    Favorite(ProtocolTemplate, bool, bool),
}
impl GroupMutation {
    pub(super) fn apply(self, store: &mut ProtocolStore) -> std::io::Result<()> {
        match self {
            Self::Save {
                expected,
                parent,
                name,
                color,
            } => store
                .save_group(expected.as_ref(), parent.as_deref(), &name, &color)
                .map(|_| ()),
            Self::Assign(row, old, parent) => {
                store.assign_group(&row, old.as_ref(), parent.as_deref())
            }
            Self::Delete(plan) => store.delete_group(&plan),
            Self::Favorite(row, old, new) => store.set_favorite(&row, old, new),
        }
    }
}
fn path_label(path: Option<&[Group]>, locale: Locale) -> String {
    path.map_or_else(
        || M::ProtocolGroupRoot.text(locale).into(),
        |path| {
            path.iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        },
    )
}
fn group_delete_review(root: &str, groups: usize, members: usize, locale: Locale) -> String {
    match locale {
        Locale::English => format!(
            "Delete group {root}: {groups} groups (including subgroups); {members} templates move to Ungrouped. No templates or existing connections are deleted."
        ),
        Locale::SimplifiedChinese => format!(
            "删除分组 {root}：{groups} 个分组（含子组）；{members} 个模板移至未分组，不删除模板或已有连接。"
        ),
    }
}
fn exact_path(store: &ProtocolStore, path: Option<&[Group]>) -> bool {
    path.is_none_or(|path| {
        path.last()
            .is_some_and(|g| store.group_path(&g.id).is_ok_and(|actual| actual == path))
    })
}
fn valid_group_raw(raw: &GroupRaw) -> bool {
    !raw.name.is_empty()
        && raw.name.trim() == raw.name
        && raw.name.len() <= 128
        && !raw.name.chars().any(char::is_control)
        && raw
            .color
            .strip_prefix('#')
            .is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}
fn exact_click(
    expected: &Rc<()>,
    actual: &Rc<()>,
    shown: &str,
    current: &str,
    composing: bool,
) -> bool {
    Rc::ptr_eq(expected, actual) && shown == current && !composing
}
fn row_id(projection: &str, row: &ProtocolTemplate, action: &str) -> SharedString {
    format!("protocol-{projection}-{}-{action}", row.id()).into()
}
impl Workspace {
    pub(super) fn idle_catalog(
        &self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        query: &str,
        w: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.catalog_live(panel, catalog, w, cx)
            && self.protocol_catalog.as_ref().is_some_and(|p| {
                p.catalog.as_ref().is_some_and(|c| {
                    c.editor.is_none()
                        && c.group_draft.is_none()
                        && c.store.is_some()
                        && exact_click(
                            catalog,
                            &c.token,
                            query,
                            &p.query.read(cx).value(),
                            p.query.read(cx).is_composing(),
                        )
                })
            })
    }
    fn group_draft_matches(&self, ticket: &Rc<()>) -> bool {
        self.protocol_catalog
            .as_ref()
            .and_then(|p| p.catalog.as_ref())
            .and_then(|c| c.group_draft.as_ref())
            .is_some_and(|d| Rc::ptr_eq(d.ticket(), ticket))
    }
    fn open_group_form(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        query: &str,
        proposal: (Option<Group>, Option<Vec<Group>>),
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (expected, parent) = proposal;
        if !self.idle_catalog(panel, catalog, query, w, cx) {
            return;
        }
        let Some(store) = self
            .protocol_catalog
            .as_ref()
            .and_then(|p| p.catalog.as_ref())
            .and_then(|c| c.store.as_ref())
        else {
            return;
        };
        if !exact_path(store, parent.as_deref())
            || expected
                .as_ref()
                .is_some_and(|g| !store.groups().contains(g))
        {
            return;
        }
        let name = expected.as_ref().map_or(String::new(), |g| g.name.clone());
        let color = expected
            .as_ref()
            .map_or("#4889dc".to_owned(), |g| g.color.clone());
        let name = cx.new(|cx| InputState::new(w, cx).default_value(name));
        let color = cx.new(|cx| InputState::new(w, cx).default_value(color));
        let ticket = Rc::new(());
        let mut subscriptions = Vec::new();
        for field in [&name, &color] {
            let id = ticket.clone();
            subscriptions.push(cx.subscribe(field, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change)
                    && this.group_draft_matches(&id)
                    && let Some(d) = this
                        .protocol_catalog
                        .as_mut()
                        .and_then(|p| p.catalog.as_mut())
                        .and_then(|c| c.group_draft.as_mut())
                    && d.invalidate_review()
                {
                    cx.notify();
                }
            }));
        }
        self.protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap()
            .group_draft = Some(GroupDraft::Form(Box::new(GroupForm {
            ticket,
            expected,
            name,
            color,
            parent,
            review: None,
            _subscriptions: subscriptions,
        })));
        cx.notify();
    }
    fn open_group_assign(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        query: &str,
        row: &ProtocolTemplate,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.idle_catalog(panel, catalog, query, w, cx) {
            return;
        }
        let c = self
            .protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap();
        let Some(store) = &c.store else {
            return;
        };
        let Ok(org) = store.organization(row) else {
            return;
        };
        let parent = match org
            .group
            .as_ref()
            .map(|id| store.group_path(id))
            .transpose()
        {
            Ok(path) => path,
            Err(_) => return,
        };
        c.group_draft = Some(GroupDraft::Assign(Box::new(Assign {
            ticket: Rc::new(()),
            revision: Rc::new(()),
            row: row.clone(),
            old: org.group,
            parent,
        })));
        cx.notify();
    }
    fn open_group_delete(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        query: &str,
        group: &Group,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.idle_catalog(panel, catalog, query, w, cx) {
            return;
        }
        let c = self
            .protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap();
        let Some(store) = &c.store else {
            return;
        };
        if !store.groups().contains(group) {
            return;
        }
        let Ok(plan) = store.group_delete_plan(&group.id) else {
            return;
        };
        c.group_draft = Some(GroupDraft::Delete(Rc::new(()), plan));
        cx.notify();
    }
    fn choose_group_parent(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        ticket: &Rc<()>,
        path: Option<Vec<Group>>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.catalog_live(panel, catalog, w, cx) || !self.group_draft_matches(ticket) {
            return;
        }
        let c = self
            .protocol_catalog
            .as_mut()
            .unwrap()
            .catalog
            .as_mut()
            .unwrap();
        if c.store
            .as_ref()
            .is_none_or(|s| !exact_path(s, path.as_deref()))
        {
            return;
        }
        match c.group_draft.as_mut() {
            Some(GroupDraft::Form(f)) if f.review.is_none() && !f.composing(cx) => {
                if f.expected.as_ref().is_some_and(|old| {
                    path.as_ref()
                        .is_some_and(|p| p.iter().any(|g| g.id == old.id))
                }) {
                    return;
                }
                f.parent = path;
            }
            Some(GroupDraft::Assign(a)) => {
                a.parent = path;
                a.revision = Rc::new(());
            }
            _ => return,
        }
        cx.notify();
    }
    fn parent_choices(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        store: &ProtocolStore,
        ticket: &Rc<()>,
        target: (Option<&[Group]>, Option<&Group>),
        cx: &Context<Self>,
    ) -> Div {
        let (current, exclude) = target;
        let mut choices = div().flex().flex_col().gap_1();
        let paths = std::iter::once(None).chain(
            store
                .groups()
                .iter()
                .filter_map(|g| store.group_path(&g.id).ok().map(Some)),
        );
        for (i, path) in paths.enumerate() {
            if exclude.is_some_and(|old| {
                path.as_ref()
                    .is_some_and(|p| p.iter().any(|g| g.id == old.id))
            }) {
                continue;
            }
            let (panel, catalog, ticket) = (p.ticket.clone(), c.token.clone(), ticket.clone());
            choices = choices.child(
                Button::new(("protocol-parent", i))
                    .small()
                    .label(path_label(path.as_deref(), active(cx).effective))
                    .selected(current == path.as_deref())
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.choose_group_parent(&panel, &catalog, &ticket, path.clone(), w, cx)
                    })),
            );
        }
        choices
    }

    pub(super) fn render_group_draft(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        store: &ProtocolStore,
        draft: &GroupDraft,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (panel, catalog, ticket) = (p.ticket.clone(), c.token.clone(), draft.ticket().clone());
        let (cancel_panel, cancel_catalog, cancel_ticket) =
            (panel.clone(), catalog.clone(), ticket.clone());
        let mut body = div().flex().flex_col().gap_1().child(
            Button::new("protocol-group-cancel")
                .small()
                .label(tr(cx, M::ProtocolGroupCancel))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.catalog_live(&cancel_panel, &cancel_catalog, w, cx)
                        && this.group_draft_matches(&cancel_ticket)
                        && let Some(c) = this
                            .protocol_catalog
                            .as_mut()
                            .and_then(|p| p.catalog.as_mut())
                    {
                        c.group_draft = None;
                        cx.notify();
                    }
                })),
        );
        match draft {
            GroupDraft::Form(f) => {
                body = body.child(if f.expected.is_some() {
                    tr(cx, M::ProtocolGroupEditMove)
                } else {
                    tr(cx, M::ProtocolGroupNew)
                });
                if let Some((review, raw)) = &f.review {
                    let (review, raw) = (review.clone(), raw.clone());
                    body = body
                        .child(format!(
                            "{}: {} · {}: {} · {}: {}",
                            tr(cx, M::ProtocolGroupName),
                            raw.name,
                            tr(cx, M::ProtocolGroupColor),
                            raw.color,
                            tr(cx, M::ProtocolGroupParent),
                            path_label(raw.parent.as_deref(), active(cx).effective)
                        ))
                        .child(
                            Button::new("protocol-group-save-confirm")
                                .small()
                                .primary()
                                .label(tr(cx, M::ProtocolGroupSave))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if !this.catalog_live(&panel, &catalog, w, cx)
                                        || !this.group_draft_matches(&ticket)
                                    {
                                        return;
                                    }
                                    let Some(GroupDraft::Form(f)) = this
                                        .protocol_catalog
                                        .as_ref()
                                        .and_then(|p| p.catalog.as_ref())
                                        .and_then(|c| c.group_draft.as_ref())
                                    else {
                                        return;
                                    };
                                    if f.composing(cx)
                                        || f.raw(cx) != raw
                                        || f.review.as_ref().is_none_or(|(id, current)| {
                                            !Rc::ptr_eq(id, &review) || current != &raw
                                        })
                                    {
                                        return;
                                    }
                                    let mutation = GroupMutation::Save {
                                        expected: f.expected.clone(),
                                        parent: raw.parent.clone(),
                                        name: raw.name.clone(),
                                        color: raw.color.clone(),
                                    };
                                    this.start_commit(
                                        &panel,
                                        &catalog,
                                        Mutation::Group(mutation),
                                        w,
                                        cx,
                                    );
                                })),
                        );
                } else {
                    body = body
                        .child(tr(cx, M::ProtocolGroupName))
                        .child(Input::new(&f.name))
                        .child(tr(cx, M::ProtocolGroupColor))
                        .child(Input::new(&f.color))
                        .child(format!(
                            "{}: {}",
                            tr(cx, M::ProtocolGroupParent),
                            path_label(f.parent.as_deref(), active(cx).effective)
                        ))
                        .child(self.parent_choices(
                            p,
                            c,
                            store,
                            &f.ticket,
                            (f.parent.as_deref(), f.expected.as_ref()),
                            cx,
                        ))
                        .child(
                            Button::new("protocol-group-review")
                                .small()
                                .label(tr(cx, M::ProtocolGroupReview))
                                .disabled(f.composing(cx) || !valid_group_raw(&f.raw(cx)))
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    if this.catalog_live(&panel, &catalog, w, cx)
                                        && this.group_draft_matches(&ticket)
                                        && let Some(GroupDraft::Form(f)) = this
                                            .protocol_catalog
                                            .as_mut()
                                            .and_then(|p| p.catalog.as_mut())
                                            .and_then(|c| c.group_draft.as_mut())
                                        && f.review.is_none()
                                        && !f.composing(cx)
                                    {
                                        let raw = f.raw(cx);
                                        if valid_group_raw(&raw) {
                                            f.review = Some((Rc::new(()), raw));
                                            cx.notify();
                                        }
                                    }
                                })),
                        );
                }
            }
            GroupDraft::Assign(a) => {
                let (revision, parent, row, old) = (
                    a.revision.clone(),
                    a.parent.clone(),
                    a.row.clone(),
                    a.old.clone(),
                );
                body=body.child(format!("{}: {}",tr(cx, M::ProtocolGroupMovingTemplate),a.row.label())).child(format!("{}: {}",tr(cx, M::ProtocolGroupTarget),path_label(parent.as_deref(), active(cx).effective)))
                    .child(self.parent_choices(p,c,store,&a.ticket,(a.parent.as_deref(),None),cx))
                    .child(Button::new("protocol-group-assign-confirm").small().primary().label(tr(cx, M::ProtocolGroupMoveConfirm)).on_click(cx.listener(move|this,_,w,cx|{
                        if !this.catalog_live(&panel,&catalog,w,cx)||!this.group_draft_matches(&ticket){return;}
                        if matches!(this.protocol_catalog.as_ref().and_then(|p|p.catalog.as_ref()).and_then(|c|c.group_draft.as_ref()),Some(GroupDraft::Assign(a))if Rc::ptr_eq(&a.revision,&revision)&&a.row==row&&a.old==old&&a.parent==parent){
                            this.start_commit(&panel,&catalog,Mutation::Group(GroupMutation::Assign(row.clone(),old.clone(),parent.clone())),w,cx);
                        }
                    })));
            }
            GroupDraft::Delete(_, plan) => {
                let plan = plan.clone();
                let root = plan
                    .groups
                    .iter()
                    .find(|g| g.id == plan.root)
                    .map_or("?", |g| g.name.as_str());
                body=body.child(group_delete_review(root, plan.groups.len(), plan.members.len(), active(cx).effective))
                    .children(plan.members.iter().map(|(row,_)| div().text_xs().child(row.label().to_owned())))
                    .child(Button::new("protocol-group-delete-confirm").small().label(tr(cx, M::ProtocolGroupDeleteConfirm)).on_click(cx.listener(move|this,_,w,cx|{
                        if this.catalog_live(&panel,&catalog,w,cx)&&this.group_draft_matches(&ticket)
                            &&matches!(this.protocol_catalog.as_ref().and_then(|p|p.catalog.as_ref()).and_then(|c|c.group_draft.as_ref()),Some(GroupDraft::Delete(_,current))if current==&plan){
                            this.start_commit(&panel,&catalog,Mutation::Group(GroupMutation::Delete(plan.clone())),w,cx);
                        }
                    })));
            }
        }
        body.into_any_element()
    }

    fn render_protocol_row(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        store: &ProtocolStore,
        row: &ProtocolTemplate,
        projection: &str,
        cx: &Context<Self>,
    ) -> Div {
        let Ok(org) = store.organization(row) else {
            return div().child(tr(cx, M::ProtocolRowChanged));
        };
        let parent = org.group.as_ref().and_then(|id| store.group_path(id).ok());
        let query = p.query.read(cx).value().to_string();
        let mut item = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(row_raw(row).map_or_else(
                || {
                    if let Ok(ProtocolDraft::StrictVnc(draft)) = row.preview() {
                        format!(
                            "{} · {} · {} · {}: {} · {}: {} · {}",
                            tr(cx, protocol_kind_message(row.kind())),
                            row.label(),
                            draft.endpoint(),
                            tr(cx, M::ProtocolSummarySan),
                            draft.san(),
                            tr(cx, M::ProtocolSummaryCa),
                            draft.ca_sha256(),
                            tr(
                                cx,
                                if draft.access() == StrictVncAccess::ViewOnly {
                                    M::NativeDesktopViewOnly
                                } else {
                                    M::ProtocolOptionInteractive
                                }
                            )
                        )
                    } else {
                        row.label().to_owned()
                    }
                },
                |r| summary(row.kind(), &r, active(cx).effective),
            ))
            .child(div().text_xs().child(format!(
                "{}: {}",
                tr(cx, M::ProtocolGroupLabel),
                path_label(parent.as_deref(), active(cx).effective)
            )));
        for duplicate in [false, true].into_iter().filter(|_| {
            (row.kind() != ProtocolKind::StrictRdp
                || (rdp_authoring_supported() && store.strict_rdp_v4()))
                && (row.kind() != ProtocolKind::StrictVnc || cfg!(feature = "native-vnc-preview"))
        }) {
            let (panel, catalog, row, query, parent) = (
                p.ticket.clone(),
                c.token.clone(),
                row.clone(),
                query.clone(),
                parent.clone(),
            );
            item = item.child(
                Button::new(row_id(
                    projection,
                    &row,
                    if duplicate { "duplicate" } else { "edit" },
                ))
                .small()
                .label(tr(
                    cx,
                    if duplicate {
                        M::ProtocolDuplicate
                    } else {
                        M::ProtocolEdit
                    },
                ))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.idle_catalog(&panel, &catalog, &query, w, cx) {
                        this.open_form(
                            &panel,
                            &catalog,
                            row.kind(),
                            if duplicate {
                                Mode::Duplicate(row.clone(), parent.clone())
                            } else {
                                Mode::Edit(row.clone())
                            },
                            w,
                            cx,
                        );
                    }
                })),
            );
        }
        let (panel, catalog, row_copy, query_copy) = (
            p.ticket.clone(),
            c.token.clone(),
            row.clone(),
            query.clone(),
        );
        item = item.child(
            Button::new(row_id(projection, row, "assign"))
                .small()
                .label(tr(cx, M::ProtocolMoveGroup))
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.open_group_assign(&panel, &catalog, &query_copy, &row_copy, w, cx)
                })),
        );
        let (panel, catalog, row_copy, query_copy) = (
            p.ticket.clone(),
            c.token.clone(),
            row.clone(),
            query.clone(),
        );
        let old = org.favorite;
        item = item.child(
            Button::new(row_id(projection, row, "favorite"))
                .small()
                .label(tr(
                    cx,
                    if old {
                        M::ProtocolRemoveFavorite
                    } else {
                        M::ProtocolAddFavorite
                    },
                ))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.idle_catalog(&panel, &catalog, &query_copy, w, cx) {
                        this.start_commit(
                            &panel,
                            &catalog,
                            Mutation::Group(GroupMutation::Favorite(row_copy.clone(), old, !old)),
                            w,
                            cx,
                        );
                    }
                })),
        );
        let (panel, catalog, row_copy) = (p.ticket.clone(), c.token.clone(), row.clone());
        item.child(
            Button::new(row_id(projection, row, "delete"))
                .small()
                .label(tr(cx, M::ProtocolDeleteTemplate))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if this.idle_catalog(&panel, &catalog, &query, w, cx)
                        && let Some(c) = this
                            .protocol_catalog
                            .as_mut()
                            .and_then(|p| p.catalog.as_mut())
                        && c.store
                            .as_ref()
                            .is_some_and(|s| s.templates().contains(&row_copy))
                    {
                        c.editor = Some(Editor::Delete(Rc::new(()), row_copy.clone()));
                        cx.notify();
                    }
                })),
        )
    }

    fn render_protocol_group_node(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        store: &ProtocolStore,
        group: &Group,
        cx: &Context<Self>,
    ) -> Div {
        let Ok(path) = store.group_path(&group.id) else {
            return div().child(tr(cx, M::ProtocolGroupInvalid));
        };
        let query = p.query.read(cx).value().to_string();
        let collapsed = c.collapsed.contains(&group.id);
        let (panel, catalog, id, query_copy) = (
            p.ticket.clone(),
            c.token.clone(),
            group.id.clone(),
            query.clone(),
        );
        let mut node = div().flex().flex_col().gap_1().pl_2().child(
            Button::new(SharedString::from(format!(
                "protocol-group-toggle-{}",
                group.id.as_str()
            )))
            .small()
            .label(format!(
                "{} {}",
                if collapsed { "▸" } else { "▾" },
                group.name
            ))
            .on_click(cx.listener(move |this, _, w, cx| {
                if this.idle_catalog(&panel, &catalog, &query_copy, w, cx)
                    && let Some(c) = this
                        .protocol_catalog
                        .as_mut()
                        .and_then(|p| p.catalog.as_mut())
                {
                    if !c.collapsed.remove(&id) {
                        c.collapsed.insert(id.clone());
                    }
                    c.token = Rc::new(());
                    cx.notify();
                }
            })),
        );
        let (panel, catalog, query_copy, parent) = (
            p.ticket.clone(),
            c.token.clone(),
            query.clone(),
            path.clone(),
        );
        node = node.child(
            Button::new(SharedString::from(format!(
                "protocol-group-child-{}",
                group.id.as_str()
            )))
            .small()
            .label(tr(cx, M::ProtocolGroupNewChild))
            .on_click(cx.listener(move |this, _, w, cx| {
                this.open_group_form(
                    &panel,
                    &catalog,
                    &query_copy,
                    (None, Some(parent.clone())),
                    w,
                    cx,
                )
            })),
        );
        let (panel, catalog, query_copy, old) = (
            p.ticket.clone(),
            c.token.clone(),
            query.clone(),
            group.clone(),
        );
        let parent = if path.len() > 1 {
            Some(path[..path.len() - 1].to_vec())
        } else {
            None
        };
        node = node.child(
            Button::new(SharedString::from(format!(
                "protocol-group-edit-{}",
                group.id.as_str()
            )))
            .small()
            .label(tr(cx, M::ProtocolGroupEditMove))
            .on_click(cx.listener(move |this, _, w, cx| {
                this.open_group_form(
                    &panel,
                    &catalog,
                    &query_copy,
                    (Some(old.clone()), parent.clone()),
                    w,
                    cx,
                )
            })),
        );
        let (panel, catalog, old) = (p.ticket.clone(), c.token.clone(), group.clone());
        node = node.child(
            Button::new(SharedString::from(format!(
                "protocol-group-delete-{}",
                group.id.as_str()
            )))
            .small()
            .label(tr(cx, M::ProtocolGroupDelete))
            .on_click(cx.listener(move |this, _, w, cx| {
                this.open_group_delete(&panel, &catalog, &query, &old, w, cx)
            })),
        );
        if !collapsed {
            for row in store.templates().iter().filter(|row| {
                store
                    .organization(row)
                    .is_ok_and(|org| org.group.as_ref() == Some(&group.id))
            }) {
                node = node.child(self.render_protocol_row(p, c, store, row, "group", cx));
            }
            for child in store
                .groups()
                .iter()
                .filter(|g| g.parent.as_ref() == Some(&group.id))
            {
                node = node.child(self.render_protocol_group_node(p, c, store, child, cx));
            }
        }
        node
    }
    pub(super) fn render_organized_catalog(
        &self,
        p: &ProtocolCatalogPanel,
        c: &Catalog,
        store: &ProtocolStore,
        cx: &Context<Self>,
    ) -> Div {
        let query = p.query.read(cx).value().to_string();
        if p.query.read(cx).is_composing() {
            return div().child(tr(cx, M::ProtocolSearchComposing));
        }
        if !query.trim().is_empty() {
            let rows = store.connection_search(&query);
            let mut result = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(tr(cx, M::ProtocolSearchResults));
            if rows.is_empty() {
                result = result.child(tr(cx, M::ProtocolSearchEmpty));
            }
            return result.children(
                rows.iter()
                    .map(|r| self.render_protocol_row(p, c, store, &r.template, "search", cx)),
            );
        }
        let (panel, catalog) = (p.ticket.clone(), c.token.clone());
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                Button::new("protocol-group-create")
                    .small()
                    .label(tr(cx, M::ProtocolGroupNewRoot))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_group_form(&panel, &catalog, &query, (None, None), w, cx)
                    })),
            )
            .child(tr(cx, M::ProtocolFavorites));
        let (favorites, recent) = store.projections();
        if favorites.is_empty() {
            body = body.child(div().text_xs().child(tr(cx, M::ProtocolFavoritesEmpty)));
        }
        body = body.children(
            favorites
                .into_iter()
                .map(|row| self.render_protocol_row(p, c, store, row, "favorite", cx)),
        );
        if !recent.is_empty() {
            // Display only actual recorded metadata. This UI does not write a
            // recent event; runtime usage receipts are a separate stage.
            body = body.child(tr(cx, M::ProtocolRecentUse)).children(
                recent
                    .into_iter()
                    .map(|row| self.render_protocol_row(p, c, store, row, "recent", cx)),
            );
        }
        for group in store.groups().iter().filter(|g| g.parent.is_none()) {
            body = body.child(self.render_protocol_group_node(p, c, store, group, cx));
        }
        body = body.child(tr(cx, M::ProtocolUngrouped)).children(
            store
                .templates()
                .iter()
                .filter(|row| store.organization(row).is_ok_and(|org| org.group.is_none()))
                .map(|row| self.render_protocol_row(p, c, store, row, "root", cx)),
        );
        if store.templates().is_empty() {
            body = body.child(tr(cx, M::ProtocolCatalogEmpty));
        }
        body
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn bilingual_group_delete_review_preserves_counts_and_templates() {
        for (locale, keep) in [
            (
                Locale::English,
                "No templates or existing connections are deleted",
            ),
            (Locale::SimplifiedChinese, "不删除模板或已有连接"),
        ] {
            let shown = group_delete_review("fixture 雪", 13, 27, locale);
            assert!(shown.contains("fixture 雪") && shown.contains("13") && shown.contains("27"));
            assert!(shown.contains(keep));
        }
        assert_eq!(path_label(None, Locale::English), "Ungrouped (root)");
        assert_eq!(
            path_label(None, Locale::SimplifiedChinese),
            "未分组（根目录）"
        );
    }
    #[::core::prelude::v1::test]
    fn query_epoch_blocks_aba_composition_and_stale_rows() {
        let a = Rc::new(());
        let b = Rc::new(());
        assert!(exact_click(&a, &a, "web", "web", false));
        assert!(!exact_click(&a, &b, "web", "web", false));
        assert!(!exact_click(&a, &a, "web", "other", false));
        assert!(!exact_click(&a, &a, "web", "web", true));
    }
    #[::core::prelude::v1::test]
    fn group_ui_mutations_detach_templates_and_keep_favorite() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        GroupMutation::Save {
            expected: None,
            parent: None,
            name: "Fixture".into(),
            color: "#123456".into(),
        }
        .apply(&mut s)
        .unwrap();
        let group = s.groups()[0].id.clone();
        let path = s.group_path(&group).unwrap();
        let config =
            Config::new("example.invalid", 23, EnterMode::CrLf, BackspaceMode::Del).unwrap();
        let row = s
            .create(ProtocolInput::telnet("Fixture", &config).unwrap())
            .unwrap();
        GroupMutation::Assign(row.clone(), None, Some(path.clone()))
            .apply(&mut s)
            .unwrap();
        GroupMutation::Favorite(row.clone(), false, true)
            .apply(&mut s)
            .unwrap();
        Mutation::Duplicate(
            row.clone(),
            Some(path),
            row.duplicate_input("Fixture copy").unwrap(),
        )
        .apply(&mut s)
        .unwrap();
        let plan = s.group_delete_plan(&group).unwrap();
        GroupMutation::Delete(plan).apply(&mut s).unwrap();
        assert_eq!(s.templates().len(), 2);
        assert!(s.organization(&row).unwrap().favorite);
        assert!(s.organization(&row).unwrap().group.is_none());
        assert_eq!(s.projections().0.len(), 1);
        assert!(s.projections().1.is_empty());
    }
}
