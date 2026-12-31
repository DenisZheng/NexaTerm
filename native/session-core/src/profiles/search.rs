use super::{
    Catalog, DiskDocument, Group, ProfileStore, SavedProfile, ordinary_path, read_profiles,
};
use std::io::{self, Error, ErrorKind};
const LIMIT: usize = 50;

/// Do not use a likely secret-bearing URI or userinfo string as a catalog query.
/// This conservatively refuses encoded SSH URI userinfo as well.
pub fn query_contains_password(query: &str) -> bool {
    let trimmed = query.trim();
    let uri = trimmed
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("ssh://"));
    let value = if uri { &trimmed[6..] } else { trimmed };
    (uri && value.contains('%'))
        || value
            .split_once('@')
            .is_some_and(|(before, _)| before.contains(':'))
}

#[derive(Clone, Eq, PartialEq)]
pub struct SearchEntry {
    pub saved: SavedProfile,
    pub path: Vec<Group>,
    pub favorite: bool,
    pub recent: Option<u64>,
    pub score: u64,
}
impl SearchEntry {
    pub fn group_label(&self) -> String {
        if self.path.is_empty() {
            "未分组".into()
        } else {
            self.path
                .iter()
                .map(|g| g.name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }
    pub fn same_source(&self, other: &Self) -> bool {
        self.saved == other.saved && self.path == other.path
    }
}
fn exact_path(doc: &Catalog, row: &SavedProfile) -> io::Result<Vec<Group>> {
    match doc.organizer.organization(&row.id).group {
        Some(g) => doc.organizer.group_path(&g),
        None => Ok(vec![]),
    }
}
fn lookup(doc: &Catalog, expected: &SearchEntry) -> bool {
    doc.profiles
        .iter()
        .find(|r| r.id == expected.saved.id)
        .is_some_and(|r| {
            r == &expected.saved && exact_path(doc, r).ok().as_ref() == Some(&expected.path)
        })
}
impl ProfileStore {
    pub fn verify_search_entry(&self, expected: &SearchEntry) -> io::Result<()> {
        ordinary_path(self.path.parent().expect("absolute path"), true)?;
        ordinary_path(&self.path, false)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if lookup(&self.doc, expected) && lookup(&current, expected) {
            Ok(())
        } else {
            Err(stale())
        }
    }
    pub fn connection_search(&self, query: &str) -> Vec<SearchEntry> {
        if query.len() > 1024
            || query.chars().any(char::is_control)
            || query_contains_password(query)
        {
            return vec![];
        }
        let lower = query.to_lowercase();
        let terms: Vec<_> = lower.split_whitespace().collect();
        let mut out = Vec::new();
        let paths: std::collections::BTreeMap<_, _> = self
            .doc
            .organizer
            .groups()
            .iter()
            .filter_map(|group| {
                self.doc
                    .organizer
                    .group_path(&group.id)
                    .ok()
                    .map(|path| (group.id.clone(), path))
            })
            .collect();
        for saved in &self.doc.profiles {
            let p = &saved.profile;
            let org = self.doc.organizer.organization(&saved.id);
            let path = match org.group.as_ref() {
                Some(id) => match paths.get(id) {
                    Some(path) => path.clone(),
                    None => continue,
                },
                None => Vec::new(),
            };
            let mut e = SearchEntry {
                saved: saved.clone(),
                path,
                favorite: org.favorite,
                recent: org.recent,
                score: if org.favorite { 6 } else { 0 },
            };
            let name = p.label.to_lowercase();
            let user = p.user.to_lowercase();
            let addr = p.address.to_lowercase();
            let host = addr.rsplit_once(':').map_or(addr.as_str(), |(h, _)| h);
            let full = format!("{user}@{addr}");
            let group = e.group_label().to_lowercase();
            let mut ok = true;
            for t in &terms {
                let points = if name.starts_with(t) {
                    120
                } else if name.contains(t) {
                    90
                } else if host.contains(t) {
                    70
                } else if full.contains(t) {
                    65
                } else if user.contains(t) {
                    50
                } else if group.contains(t) {
                    45
                } else if "ssh".contains(t) {
                    1
                } else {
                    ok = false;
                    break;
                };
                e.score += points;
            }
            if ok {
                out.push(e);
            }
        }
        out.sort_by(|a, b| {
            (if terms.is_empty() {
                std::cmp::Ordering::Equal
            } else {
                b.score.cmp(&a.score)
            })
            .then(b.recent.cmp(&a.recent))
            .then(a.saved.profile.label.cmp(&b.saved.profile.label))
            .then(a.saved.id.cmp(&b.saved.id))
        });
        out.truncate(LIMIT);
        out
    }
}
fn stale() -> Error {
    Error::new(ErrorKind::WouldBlock, "连接或分组已变化，请重新选择。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Fingerprint,
        profiles::{Profile, ProfileAuth},
    };
    fn profile(label: &str, address: &str, user: &str) -> Profile {
        Profile {
            label: label.into(),
            address: address.into(),
            user: user.into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: Fingerprint::Sha256([2; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }

    #[test]
    fn ranked_search_and_exact_group_path_use_current_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let group = store
            .save_group(None, None, "production", "#123456")
            .unwrap();
        let group_path = store.group_path(&group).unwrap();
        let a = store
            .insert_in_group(
                profile("web main", "host.invalid:22", "admin"),
                Some(&group_path),
            )
            .unwrap();
        let b = store
            .insert_in_group(
                profile("backend web", "host.invalid:22", "admin"),
                Some(&group_path),
            )
            .unwrap();
        let c = store
            .insert_with_id(profile("outside", "host.invalid:22", "admin"))
            .unwrap();
        store
            .set_favorite(&store.get_by_id(&b).unwrap().clone(), false, true)
            .unwrap();
        store
            .mark_connected(&store.get_by_id(&c).unwrap().clone())
            .unwrap();
        let rows = store.connection_search("web production admin");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].saved.id, a);
        assert_eq!(rows[1].saved.id, b);
        assert_eq!(rows[1].group_label(), "production");
        assert_eq!(store.connection_search("")[0].saved.id, c);
        assert!(store.connection_search("production no-match").is_empty());
        let expected = rows[0].clone();
        store.verify_search_entry(&expected).unwrap();
        store.mark_connected(&expected.saved).unwrap();
        store.verify_search_entry(&expected).unwrap();
        let mut outside = ProfileStore::at(path).unwrap();
        outside
            .assign_group(&expected.saved, Some(&group), None)
            .unwrap();
        assert!(store.verify_search_entry(&expected).is_err());
    }

    #[test]
    fn search_caps_results_and_never_matches_password_shaped_query() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        for i in 0..52 {
            store
                .insert(profile(
                    &format!("match {i}"),
                    "fixture.invalid:22",
                    "tester",
                ))
                .unwrap();
        }
        store
            .insert(profile(
                "synthetic:secret@fixture",
                "fixture.invalid:22",
                "tester",
            ))
            .unwrap();
        assert_eq!(store.connection_search("match").len(), 50);
        for q in [
            "synthetic:secret@fixture",
            "ssh://ops:fake@host",
            "ssh://ops%3afake@host",
        ] {
            assert!(query_contains_password(q));
            assert!(store.connection_search(q).is_empty());
        }
        assert!(!query_contains_password("ssh://ops@[2001:db8::1]:2222"));
        assert!(!query_contains_password("host:22"));
        assert!(store.connection_search(&"x".repeat(1025)).is_empty());
    }
}
