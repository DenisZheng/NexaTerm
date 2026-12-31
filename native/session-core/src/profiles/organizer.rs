use super::{ProfileId, SavedProfile, invalid, lower_hex};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Error, ErrorKind},
};

const MAX_GROUPS: usize = 1024;
const MAX_GROUP_DEPTH: usize = 32;
const MAX_GROUP_NAME_BYTES: usize = 128;
pub const RECENT_LIMIT: usize = 5;
pub const RECENT_LIMITS: [usize; 6] = [5, 10, 15, 20, 30, 50];

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GroupId(String);

impl GroupId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub id: GroupId,
    pub name: String,
    pub parent: Option<GroupId>,
    pub order: u64,
    pub color: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Organization {
    pub group: Option<GroupId>,
    pub favorite: bool,
    // Catalog-local monotonic successful-session order. Avoid wall-clock
    // rollback/repeated timestamps breaking recent sorting. UI does not
    // display date in initial slice.
    pub recent: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrganizationRow {
    id: ProfileId,
    value: Organization,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Organizer {
    next_group: u64,
    next_recent: u64,
    recent_limit: usize,
    groups: Vec<Group>,
    metadata: Vec<OrganizationRow>,
}

fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "分组或连接已变化，请重新选择。")
}
fn invalid_doc() -> Error {
    Error::new(ErrorKind::InvalidData, "原生分组配置无效，请检查配置文件。")
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_GROUP_NAME_BYTES
        && name.trim() == name
        && !name.chars().any(char::is_control)
        && !name.contains([
            '\u{202A}', '\u{202B}', '\u{202D}', '\u{202E}', '\u{202C}', '\u{2066}', '\u{2067}',
            '\u{2068}', '\u{2069}',
        ])
}
fn valid_color(color: &str) -> bool {
    color.strip_prefix('#').is_some_and(|hex| lower_hex(hex, 6))
}

impl Organizer {
    pub(super) fn empty() -> Self {
        Self {
            next_group: 1,
            next_recent: 1,
            recent_limit: RECENT_LIMIT,
            groups: Vec::new(),
            metadata: Vec::new(),
        }
    }

    pub(super) fn validate(
        &mut self,
        namespace: &str,
        profiles: &[SavedProfile],
    ) -> io::Result<()> {
        let ids = profiles.iter().map(|p| &p.id).collect();
        self.validate_ids(namespace, ids)
    }

    // Metadata-only validation shared by independent catalog namespaces.
    // Callers supply their exact local IDs; never construct SSH targets.
    pub(super) fn validate_ids(
        &mut self,
        namespace: &str,
        ids: BTreeSet<&ProfileId>,
    ) -> io::Result<()> {
        if self.groups.len() > MAX_GROUPS
            || self.next_group == 0
            || self.next_recent == 0
            || !RECENT_LIMITS.contains(&self.recent_limit)
        {
            return Err(invalid_doc());
        }
        let mut by_id = BTreeMap::new();
        let mut seqs = BTreeSet::new();
        let mut sibling_names = BTreeSet::new();
        for g in &self.groups {
            // Group IDs have their own domain and remain strict even with
            // restored older next_group counters.
            let mut pieces = g.id.0.split('-');
            let (ns, tag, seq, nonce, extra) = (
                pieces.next(),
                pieces.next(),
                pieces.next(),
                pieces.next(),
                pieces.next(),
            );
            let valid_id = ns == Some(namespace)
                && tag == Some("g")
                && extra.is_none()
                && seq.is_some_and(|s| {
                    lower_hex(s, 16)
                        && u64::from_str_radix(s, 16).is_ok_and(|n| n > 0 && n < self.next_group)
                })
                && nonce.is_some_and(|s| lower_hex(s, 32));
            if !valid_id
                || !seqs.insert(seq.unwrap())
                || !valid_name(&g.name)
                || !valid_color(&g.color)
                || by_id.insert(&g.id, g).is_some()
                || !sibling_names.insert((g.parent.as_ref(), g.name.as_str()))
            {
                return Err(invalid_doc());
            }
        }
        for g in &self.groups {
            // Reuse Tauri validate_tree ancestor walk plus depth cap.
            let mut seen = BTreeSet::from([&g.id]);
            let mut parent = g.parent.as_ref();
            while let Some(id) = parent {
                if !seen.insert(id) || seen.len() > MAX_GROUP_DEPTH {
                    return Err(invalid_doc());
                }
                parent = by_id.get(id).ok_or_else(invalid_doc)?.parent.as_ref();
            }
        }
        let mut assigned = BTreeSet::new();
        let mut recent = BTreeSet::new();
        for row in &self.metadata {
            if !ids.contains(&row.id)
                || !assigned.insert(&row.id)
                || row.value == Organization::default()
                || row
                    .value
                    .group
                    .as_ref()
                    .is_some_and(|g| !by_id.contains_key(g))
            {
                return Err(invalid_doc());
            }
            if let Some(seq) = row.value.recent
                && (seq == 0 || seq >= self.next_recent || !recent.insert(seq))
            {
                return Err(invalid_doc());
            }
        }
        // Canonical order for full-catalog CAS; sibling order ties broken by ID.
        self.groups
            .sort_by(|a, b| (&a.parent, a.order, &a.id).cmp(&(&b.parent, b.order, &b.id)));
        self.metadata.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(())
    }

    pub(super) fn group(&self, id: &GroupId) -> Option<&Group> {
        self.groups.iter().find(|g| &g.id == id)
    }

    pub(super) fn groups(&self) -> &[Group] {
        &self.groups
    }

    // Root-to-leaf path snapshot for chooser labels and target validation.
    pub(super) fn group_path(&self, id: &GroupId) -> io::Result<Vec<Group>> {
        let mut path = Vec::new();
        let mut next = Some(id);
        let mut seen = BTreeSet::new();
        while let Some(id) = next {
            if !seen.insert(id) || path.len() == MAX_GROUP_DEPTH {
                return Err(invalid_doc());
            }
            let group = self.group(id).ok_or_else(stale)?;
            next = group.parent.as_ref();
            path.push(group.clone());
        }
        path.reverse();
        Ok(path)
    }

    fn exact_target(&self, expected_path: Option<&[Group]>) -> io::Result<Option<GroupId>> {
        match expected_path {
            None => Ok(None),
            Some(path) => {
                let leaf = path.last().ok_or_else(stale)?;
                if self.group_path(&leaf.id)?.as_slice() != path {
                    return Err(stale());
                }
                Ok(Some(leaf.id.clone()))
            }
        }
    }

    fn next_order(&self, parent: Option<&GroupId>) -> io::Result<u64> {
        self.groups
            .iter()
            .filter(|g| g.parent.as_ref() == parent)
            .map(|g| g.order)
            .max()
            .map_or(Ok(0), |n| {
                n.checked_add(1)
                    .ok_or_else(|| invalid("分组顺序超出范围。"))
            })
    }

    pub(super) fn save_group(
        &mut self,
        namespace: &str,
        expected: Option<&Group>,
        target_parent_path: Option<&[Group]>,
        name: &str,
        color: &str,
    ) -> io::Result<GroupId> {
        let parent = self.exact_target(target_parent_path)?;
        let name = name.trim();
        let color = color.to_ascii_lowercase();
        if !valid_name(name) || !valid_color(&color) {
            return Err(invalid("请输入有效的分组名称与颜色。"));
        }
        if self.groups.iter().any(|g| {
            g.parent == parent && g.name == name && expected.is_none_or(|old| old.id != g.id)
        }) {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                "目标文件夹已有同名分组。",
            ));
        }
        let (id, order) = if let Some(old) = expected {
            if self.group(&old.id) != Some(old) {
                return Err(stale());
            }
            // Early UX cycle check; full validate still runs before commit.
            if target_parent_path.is_some_and(|path| path.iter().any(|p| p.id == old.id)) {
                return Err(invalid("不能移动到自己或自己的子组。"));
            }
            let order = if old.parent == parent {
                old.order
            } else {
                self.next_order(parent.as_ref())?
            };
            (old.id.clone(), order)
        } else {
            if self.groups.len() >= MAX_GROUPS {
                return Err(invalid("分组数量已达上限。"));
            }
            let order = self.next_order(parent.as_ref())?;
            let seq = self.next_group;
            self.next_group = seq
                .checked_add(1)
                .ok_or_else(|| invalid("分组 ID 已耗尽。"))?;
            (
                GroupId(format!(
                    "{namespace}-g-{seq:016x}-{:032x}",
                    rand::random::<u128>()
                )),
                order,
            )
        };
        self.groups.retain(|g| g.id != id);
        self.groups.push(Group {
            id: id.clone(),
            parent,
            name: name.into(),
            order,
            color,
        });
        Ok(id)
    }

    fn organization_ref(&self, id: &ProfileId) -> Option<&Organization> {
        self.metadata
            .binary_search_by(|row| row.id.cmp(id))
            .ok()
            .map(|index| &self.metadata[index].value)
    }

    pub(super) fn organization(&self, id: &ProfileId) -> Organization {
        self.organization_ref(id).cloned().unwrap_or_default()
    }

    fn set_metadata(&mut self, id: &ProfileId, value: Organization) {
        match self.metadata.binary_search_by(|row| row.id.cmp(id)) {
            Ok(index) if value == Organization::default() => {
                self.metadata.remove(index);
            }
            Ok(index) => self.metadata[index].value = value,
            Err(_) if value == Organization::default() => {}
            Err(index) => self.metadata.insert(
                index,
                OrganizationRow {
                    id: id.clone(),
                    value,
                },
            ),
        }
    }

    // Caller verifies exact SavedProfile still exists in same cloned catalog.
    pub(super) fn assign_group(
        &mut self,
        id: &ProfileId,
        expected_previous: Option<&GroupId>,
        target_path: Option<&[Group]>,
    ) -> io::Result<()> {
        let mut metadata = self.organization(id);
        if metadata.group.as_ref() != expected_previous {
            return Err(stale());
        }
        metadata.group = self.exact_target(target_path)?;
        self.set_metadata(id, metadata);
        Ok(())
    }

    pub(super) fn set_favorite(&mut self, id: &ProfileId, old: bool, new: bool) -> io::Result<()> {
        let mut metadata = self.organization(id);
        if metadata.favorite != old {
            return Err(stale());
        }
        metadata.favorite = new;
        self.set_metadata(id, metadata);
        Ok(())
    }

    pub(super) fn recent_limit(&self) -> usize {
        self.recent_limit
    }

    pub(super) fn set_recent_limit(&mut self, expected: usize, value: usize) -> io::Result<()> {
        if self.recent_limit != expected {
            return Err(stale());
        }
        if !RECENT_LIMITS.contains(&value) {
            return Err(invalid("最近连接显示数量无效。"));
        }
        self.recent_limit = value;
        Ok(())
    }

    pub(super) fn mark_connected(&mut self, id: &ProfileId) -> io::Result<()> {
        let seq = self.next_recent;
        self.next_recent = seq
            .checked_add(1)
            .ok_or_else(|| invalid("最近连接顺序已耗尽。"))?;
        let mut metadata = self.organization(id);
        metadata.recent = Some(seq);
        self.set_metadata(id, metadata);
        Ok(())
    }

    pub(super) fn remove_profile(&mut self, id: &ProfileId) {
        self.metadata.retain(|row| &row.id != id);
    }

    pub(super) fn subtree_ids(&self, root: &GroupId) -> io::Result<BTreeSet<GroupId>> {
        if self.group(root).is_none() {
            return Err(stale());
        }
        let mut found = BTreeSet::from([root.clone()]);
        let mut pending = vec![root.clone()];
        while let Some(parent) = pending.pop() {
            for g in self
                .groups
                .iter()
                .filter(|g| g.parent.as_ref() == Some(&parent))
            {
                if found.insert(g.id.clone()) {
                    pending.push(g.id.clone());
                }
            }
        }
        Ok(found)
    }

    pub(super) fn delete_plan(
        &self,
        root: &GroupId,
        profiles: &[SavedProfile],
    ) -> io::Result<GroupDeletePlan> {
        let ids = self.subtree_ids(root)?;
        let mut groups: Vec<_> = self
            .groups
            .iter()
            .filter(|g| ids.contains(&g.id))
            .cloned()
            .collect();
        groups.sort_by(|a, b| a.id.cmp(&b.id));
        let mut members = Vec::new();
        for profile in profiles {
            if let Some(group) = self.organization(&profile.id).group
                && ids.contains(&group)
            {
                members.push((profile.clone(), group));
            }
        }
        members.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        Ok(GroupDeletePlan {
            root: root.clone(),
            groups,
            members,
        })
    }

    pub(super) fn delete_group(
        &mut self,
        plan: &GroupDeletePlan,
        profiles: &[SavedProfile],
    ) -> io::Result<()> {
        if self.delete_plan(&plan.root, profiles)? != *plan {
            return Err(stale());
        }
        self.detach_subtree(&plan.root)
    }

    // Caller has already verified the exact typed subtree/membership plan.
    // Detach all metadata assigned to the subtree; other fields stay intact.
    pub(super) fn detach_subtree(&mut self, root: &GroupId) -> io::Result<()> {
        let ids = self.subtree_ids(root)?;
        self.groups.retain(|g| !ids.contains(&g.id));
        let assigned: Vec<_> = self
            .metadata
            .iter()
            .filter(|row| row.value.group.as_ref().is_some_and(|g| ids.contains(g)))
            .map(|row| row.id.clone())
            .collect();
        for id in assigned {
            let mut metadata = self.organization(&id);
            metadata.group = None;
            self.set_metadata(&id, metadata);
        }
        // No profile removal; favorite and recent remain unchanged.
        Ok(())
    }

    pub(super) fn projections<'a>(
        &self,
        profiles: &'a [SavedProfile],
    ) -> (Vec<&'a SavedProfile>, Vec<&'a SavedProfile>) {
        let mut sorted: Vec<_> = profiles.iter().collect();
        sorted.sort_by(|a, b| {
            self.organization_ref(&b.id)
                .and_then(|row| row.recent)
                .cmp(&self.organization_ref(&a.id).and_then(|row| row.recent))
                .then_with(|| a.profile.label.cmp(&b.profile.label))
                .then_with(|| a.id.cmp(&b.id))
        });
        let favorites: Vec<_> = sorted
            .iter()
            .copied()
            .filter(|p| self.organization_ref(&p.id).is_some_and(|row| row.favorite))
            .collect();
        let recent: Vec<_> = sorted
            .into_iter()
            .filter(|p| {
                self.organization_ref(&p.id)
                    .and_then(|row| row.recent)
                    .is_some()
            })
            .take(self.recent_limit)
            .collect();
        (favorites, recent)
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct GroupDeletePlan {
    pub root: GroupId,
    pub groups: Vec<Group>,
    pub members: Vec<(SavedProfile, GroupId)>,
}
