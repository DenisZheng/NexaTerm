use super::{
    Catalog, DiskDocument, Group, GroupId, ProfileId, ProfileStore, SavedProfile, ordinary_path,
    read_profiles,
};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind},
};
pub const MAX_BATCH_NEW: usize = 20;
pub const MAX_BATCH_ACTIVE: usize = 4;
#[derive(Clone, Eq, PartialEq)]
pub struct GroupConnectPlan {
    pub root: GroupId,
    pub include_descendants: bool,
    pub ancestors: Vec<Group>,
    pub groups: Vec<Group>,
    pub members: Vec<(SavedProfile, GroupId)>,
}
fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "分组或连接已变化，请重新审核。")
}
fn collect(doc: &Catalog, root: &GroupId, descendants: bool) -> io::Result<GroupConnectPlan> {
    let ancestors = doc.organizer.group_path(root)?;
    let subtree = doc.organizer.delete_plan(root, &doc.profiles)?;
    let mut groups = subtree.groups;
    if !descendants {
        groups.retain(|g| &g.id == root);
    }
    // group DFS order: Organizer delete_plan order may be ID order; explicitly sort siblings.
    let mut ordered = Vec::new();
    fn visit(id: &GroupId, all: &[Group], out: &mut Vec<Group>) {
        if let Some(g) = all.iter().find(|g| &g.id == id) {
            out.push(g.clone());
            let mut children: Vec<_> = all
                .iter()
                .filter(|g| g.parent.as_ref() == Some(id))
                .collect();
            children.sort_by(|a, b| a.order.cmp(&b.order).then(a.id.cmp(&b.id)));
            for g in children {
                visit(&g.id, all, out);
            }
        }
    }
    visit(root, &groups, &mut ordered);
    let mut members = Vec::new();
    for g in &ordered {
        members.extend(
            subtree
                .members
                .iter()
                .filter(|(_, id)| id == &g.id)
                .cloned(),
        );
    }
    Ok(GroupConnectPlan {
        root: root.clone(),
        include_descendants: descendants,
        ancestors,
        groups: ordered,
        members,
    })
}
impl ProfileStore {
    pub fn group_connect_plan(
        &self,
        root: &GroupId,
        descendants: bool,
    ) -> io::Result<GroupConnectPlan> {
        collect(&self.doc, root, descendants)
    }
    pub fn verify_group_connect_plan(&self, expected: &GroupConnectPlan) -> io::Result<()> {
        ordinary_path(self.path.parent().expect("absolute path"), true)?;
        ordinary_path(&self.path, false)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if collect(&self.doc, &expected.root, expected.include_descendants)? == *expected
            && collect(&current, &expected.root, expected.include_descendants)? == *expected
        {
            Ok(())
        } else {
            Err(stale())
        }
    }
}
impl GroupConnectPlan {
    pub fn selected(
        &self,
        ids: &[ProfileId],
        open: &BTreeSet<ProfileId>,
    ) -> io::Result<Vec<SavedProfile>> {
        let selected: BTreeSet<_> = ids.iter().cloned().collect();
        if selected.len() != ids.len()
            || ids.is_empty()
            || ids.len() > MAX_BATCH_NEW
            || selected.iter().any(|id| open.contains(id))
        {
            return Err(stale());
        }
        let rows: Vec<_> = self
            .members
            .iter()
            .filter(|(r, _)| selected.contains(&r.id))
            .map(|(r, _)| r.clone())
            .collect();
        if rows.len() != selected.len() {
            return Err(stale());
        }
        // Reject entire selection before any launch if malformed target.
        for row in &rows {
            row.profile.require_no_jump()?;
            row.profile.target().map_err(|_| stale())?;
        }
        Ok(rows)
    }
}
