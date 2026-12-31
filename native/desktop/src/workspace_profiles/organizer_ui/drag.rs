use super::*;
use crate::workspace::OrganizerDragContext;
use gpui_kit::component::ActiveTheme;
use std::cell::RefCell;
#[derive(Clone, Eq, PartialEq)]
enum Projection {
    Favorite,
    Recent,
    Root,
    Group(GroupId),
}
fn projected(store: &ProfileStore, row: &SavedProfile, p: &Projection) -> bool {
    let org = store.organization(&row.id);
    match p {
        Projection::Favorite => org.favorite,
        Projection::Recent => store.projections().1.iter().any(|r| r.id == row.id),
        Projection::Root => org.group.is_none(),
        Projection::Group(id) => org.group.as_ref() == Some(id),
    }
}
fn projection_of(store: &ProfileStore, key: &str) -> Option<Projection> {
    match key {
        "favorites" => Some(Projection::Favorite),
        "recent" => Some(Projection::Recent),
        "root" => Some(Projection::Root),
        _ => store
            .groups()
            .iter()
            .find(|g| g.id.as_str() == key)
            .map(|g| Projection::Group(g.id.clone())),
    }
}
#[derive(Clone)]
struct Source {
    row: SavedProfile,
    old: Option<GroupId>,
    old_path: Option<Vec<Group>>,
    projection: Projection,
}
impl Source {
    fn capture(store: &ProfileStore, row: &SavedProfile, projection: Projection) -> Option<Self> {
        if store.get_by_id(&row.id) != Some(row) || !projected(store, row, &projection) {
            return None;
        }
        let old = store.organization(&row.id).group;
        let old_path = match &old {
            Some(id) => Some(store.group_path(id).ok()?),
            None => None,
        };
        Some(Self {
            row: row.clone(),
            old,
            old_path,
            projection,
        })
    }
    fn still_valid(&self, store: &ProfileStore) -> bool {
        store.get_by_id(&self.row.id) == Some(&self.row)
            && store.organization(&self.row.id).group == self.old
            && projected(store, &self.row, &self.projection)
            && self
                .old_path
                .as_deref()
                .is_none_or(|path| exact_group_path(store, path))
    }
}
#[derive(Clone)]
struct Lease {
    ticket: Rc<()>,
    context: OrganizerDragContext,
    epoch: u64,
    groups: Vec<Group>,
}
#[derive(Clone)]
struct ProfileDrag {
    workspace: EntityId,
    source: Source,
    render_epoch: u64,
    lease: Rc<RefCell<Option<Lease>>>,
}
#[derive(Clone)]
struct ProfileDragPreview {
    label: SharedString,
}
impl Render for ProfileDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_sm()
            .child(self.label.clone())
            .text_sm()
    }
}
#[derive(Clone)]
pub(super) enum Target {
    Root,
    Group(Vec<Group>),
}
impl Target {
    fn path(&self) -> Option<&[Group]> {
        match self {
            Self::Root => None,
            Self::Group(path) => Some(path),
        }
    }
    fn valid(&self, store: &ProfileStore) -> bool {
        self.path().is_none_or(|path| exact_group_path(store, path))
    }
    fn id(&self) -> Option<&GroupId> {
        self.path().and_then(|p| p.last()).map(|g| &g.id)
    }
}
impl Workspace {
    fn arm_profile_drag(
        &mut self,
        drag: &ProfileDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        *drag.lease.borrow_mut() = None;
        let Some(context) = self.organizer_drag_context(window, cx) else {
            return;
        };
        if drag.workspace != cx.entity_id()
            || drag.render_epoch != self.profiles.organizer_ui.drag_epoch
        {
            return;
        }
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        if !drag.source.still_valid(store)
            || store
                .verify_records(std::slice::from_ref(&drag.source.row))
                .is_err()
        {
            return;
        }
        if !store
            .search_records(&self.profiles.search.read(cx).value())
            .iter()
            .any(|r| r.id == drag.source.row.id)
        {
            return;
        }
        let groups = store.groups().to_vec();
        self.profiles.organizer_ui.invalidate_drag();
        let ticket = Rc::new(());
        self.profiles.organizer_ui.active_drag = Some(ticket.clone());
        *drag.lease.borrow_mut() = Some(Lease {
            ticket,
            context,
            epoch: self.profiles.organizer_ui.drag_epoch,
            groups,
        });
        cx.notify();
    }
    fn drop_profile_drag(
        &mut self,
        drag: &ProfileDrag,
        target: &Target,
        target_epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Different workspace cannot consume originating lease.
        if drag.workspace != cx.entity_id()
            || drag
                .lease
                .borrow()
                .as_ref()
                .is_none_or(|l| l.context.window_id() != window.window_handle().window_id())
        {
            return;
        }
        let Some(lease) = drag.lease.borrow_mut().take() else {
            return;
        };
        let matches = self
            .profiles
            .organizer_ui
            .active_drag
            .as_ref()
            .is_some_and(|t| Rc::ptr_eq(t, &lease.ticket));
        if !matches {
            return;
        }
        self.profiles.organizer_ui.active_drag = None; // consume before any persistent write
        let valid = lease.epoch == target_epoch
            && lease.epoch == self.profiles.organizer_ui.drag_epoch
            && self.organizer_drag_context(window, cx) == Some(lease.context);
        if !valid {
            self.profiles.message = Some(tr(cx, M::DragUiChanged).into());
            cx.notify();
            return;
        }
        let Some(store) = self.profiles.store.as_mut() else {
            return;
        };
        if !drag.source.still_valid(store)
            || store.groups() != lease.groups.as_slice()
            || !target.valid(store)
        {
            self.profiles.message = Some(tr(cx, M::DragSourceChanged).into());
            cx.notify();
            return;
        }
        if drag.source.old.as_ref() == target.id() {
            self.profiles.message = Some(tr(cx, M::DragGroupUnchanged).into());
            cx.notify();
            return;
        }
        let result = store.assign_group(&drag.source.row, drag.source.old.as_ref(), target.path());
        self.profiles.pending_delete = None;
        self.profiles.message = Some(match result {
            Ok(()) => tr(cx, M::DragGroupUpdated).into(),
            Err(e) => e.to_string(),
        });
        cx.notify();
    }
    pub(super) fn drag_label(
        &self,
        projection: &str,
        row: &SavedProfile,
        cx: &Context<Self>,
    ) -> AnyElement {
        let label = div()
            .id(organizer_id("profile-drag", projection, row.id.as_str()))
            .text_sm()
            .truncate()
            .child(row.profile.label.clone());
        let Some(store) = self.profiles.store.as_ref() else {
            return label.into_any_element();
        };
        let Some(p) = projection_of(store, projection) else {
            return label.into_any_element();
        };
        let Some(source) = Source::capture(store, row, p) else {
            return label.into_any_element();
        };
        let drag = ProfileDrag {
            workspace: cx.entity_id(),
            source,
            render_epoch: self.profiles.organizer_ui.drag_epoch,
            lease: Rc::new(RefCell::new(None)),
        };
        let weak = cx.weak_entity();
        label
            .cursor_move()
            .on_drag(drag, move |value, _, window, cx| {
                let _ = weak.update(cx, |this, cx| this.arm_profile_drag(value, window, cx));
                cx.new(|_| ProfileDragPreview {
                    label: value.source.row.profile.label.clone().into(),
                })
            })
            .into_any_element()
    }
    pub(super) fn drop_header(
        &self,
        header: Div,
        target: Target,
        cx: &Context<Self>,
    ) -> AnyElement {
        let epoch = self.profiles.organizer_ui.drag_epoch;
        let style_target = target.clone();
        let workspace = cx.entity_id();
        let weak = cx.weak_entity();
        let id = organizer_id(
            "profile-drop",
            "tree",
            target.id().map_or("root", GroupId::as_str),
        );
        header
            .id(id)
            .drag_over::<ProfileDrag>(move |style, drag, _, cx| {
                let lease = drag.lease.borrow();
                let valid = drag.workspace == workspace
                    && lease.as_ref().is_some_and(|l| l.epoch == epoch)
                    && drag.source.old.as_ref() != style_target.id()
                    && weak.upgrade().is_some_and(|entity| {
                        let w = entity.read(cx);
                        w.profiles
                            .organizer_ui
                            .active_drag
                            .as_ref()
                            .zip(lease.as_ref())
                            .is_some_and(|(a, l)| Rc::ptr_eq(a, &l.ticket))
                            && w.profiles.store.as_ref().is_some_and(|s| {
                                drag.source.still_valid(s) && style_target.valid(s)
                            })
                    });
                if valid {
                    style.bg(cx.theme().accent)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(move |this, drag: &ProfileDrag, window, cx| {
                cx.stop_propagation();
                this.drop_profile_drag(drag, &target, epoch, window, cx);
            }))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Projection, Source, Target};
    use session_core::{
        Fingerprint,
        profiles::{Profile, ProfileAuth, ProfileStore},
    };
    #[test]
    fn projection_and_exact_membership_guard_never_retargets() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(dir.path().join("profiles.json")).unwrap();
        let group = store.save_group(None, None, "group", "#123456").unwrap();
        let path = store.group_path(&group).unwrap();
        let id = store
            .insert_in_group(
                Profile {
                    label: "fixture".into(),
                    address: "fixture.invalid:22".into(),
                    user: "tester".into(),
                    auth: ProfileAuth::Password,
                    identity: None,
                    host_key: Fingerprint::Sha256([1; 32]).to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: None,
                    initial_dir: None,
                },
                Some(&path),
            )
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        assert!(Source::capture(&store, &row, Projection::Root).is_none());
        assert!(Source::capture(&store, &row, Projection::Favorite).is_none());
        store.set_favorite(&row, false, true).unwrap();
        store.mark_connected(&row).unwrap();
        let favorite = Source::capture(&store, &row, Projection::Favorite).unwrap();
        let recent = Source::capture(&store, &row, Projection::Recent).unwrap();
        let grouped = Source::capture(&store, &row, Projection::Group(group.clone())).unwrap();
        assert!(
            favorite.still_valid(&store)
                && recent.still_valid(&store)
                && grouped.still_valid(&store)
        );
        let target = Target::Group(path.clone());
        assert!(target.valid(&store));
        assert_eq!(target.id(), Some(&group));
        store.assign_group(&row, Some(&group), None).unwrap();
        assert!(
            !favorite.still_valid(&store)
                && !recent.still_valid(&store)
                && !grouped.still_valid(&store)
        );
        assert!(store.organization(&id).favorite && store.organization(&id).recent.is_some());
        assert!(Source::capture(&store, &row, Projection::Root).is_some());
        let old = path.last().unwrap();
        store
            .save_group(Some(old), None, "renamed", "#123456")
            .unwrap();
        assert!(!target.valid(&store));
    }
}
