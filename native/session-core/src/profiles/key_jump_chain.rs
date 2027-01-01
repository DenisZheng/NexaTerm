//! Inert review of an explicitly selected key-only route, root first and
//! target last. This does not persist graph edges or authorize any connection.
use super::{
    Catalog, DiskDocument, ProfileId, ProfileStore, SavedProfile, VAULT_ID_VERSION, invalid,
    read_profiles, valid_address, verify_exact_profile, writer_lock,
};
use crate::Fingerprint;
use std::{
    collections::HashSet,
    io::{self, Error, ErrorKind},
    net::{Ipv4Addr, Ipv6Addr},
    path::PathBuf,
};

const MAX_NODES: usize = 3; // two intermediates + target

/// Move-only exact review. No mutable rows, credential material, serializer,
/// or conversion to a runtime Target. All nodes use configured SHA256 pins
/// and independent private-key path metadata only; no key file is read.
pub struct ReviewedExplicitKeyJumpChain {
    path: PathBuf,
    catalog: Catalog,
    nodes: Vec<SavedProfile>,
}

impl ReviewedExplicitKeyJumpChain {
    pub fn ordered_nodes(&self) -> &[SavedProfile] {
        &self.nodes
    }
}

/// Point-in-time approval scoped to the writer guard. Intentionally private,
/// move-only, non-serializable, and incapable of constructing a runtime Target.
#[allow(dead_code)] // Future owner admission will consume these frozen fields.
struct ApprovedExplicitKeyJumpChain {
    catalog_id: String,
    revision: u64,
    path: PathBuf,
    nodes: Vec<PinnedNode>,
}

#[allow(dead_code)] // No transport or public accessors in this slice.
struct PinnedNode {
    id: ProfileId,
    address: String,
    user: String,
    pin: Fingerprint,
    identity: PathBuf,
}

/// Pure bookkeeping for a later authenticated parent owner, not an SSH
/// owner. A successful open is recorded exactly once, root first. Rejected
/// handles are returned to their caller for separate cleanup. A caller
/// handling cancellation/error consumes the stack and drains every admitted
/// parent in reverse order, including after an earlier cleanup error.
/// Dropping this model alone does not promise a protocol disconnect.
#[allow(dead_code)] // Not wired to SessionOwner until a transport review.
struct ParentStack<T> {
    max: usize,
    parents: Vec<T>,
}

#[allow(dead_code)]
impl<T> ParentStack<T> {
    fn from_route(route: &ApprovedExplicitKeyJumpChain) -> Self {
        Self {
            max: route.nodes.len() - 1,
            parents: Vec::with_capacity(route.nodes.len() - 1),
        }
    }

    fn record(&mut self, ordinal: usize, owner: T) -> Result<(), T> {
        if ordinal != self.parents.len() || self.parents.len() >= self.max {
            return Err(owner);
        }
        self.parents.push(owner);
        Ok(())
    }

    fn cleanup_reverse<E>(mut self, mut close: impl FnMut(T) -> Result<(), E>) -> Vec<E> {
        let mut errors = Vec::new();
        while let Some(owner) = self.parents.pop() {
            if let Err(err) = close(owner) {
                errors.push(err);
            }
        }
        errors
    }
}

/// Canonicalize configured endpoints without DNS/network activity. This only
/// detects lexical and numeric aliases (case, trailing DNS dot, numeric port,
/// IPv6 spelling, IPv4-mapped IPv6); it cannot prove DNS/host equivalence.
fn endpoint_key(address: &str) -> io::Result<(String, u16)> {
    if !valid_address(address) {
        return Err(invalid("无效的 SSH 节点地址。"));
    }
    let (host, port) = address
        .rsplit_once(':')
        .ok_or_else(|| invalid("无效的 SSH 节点地址。"))?;
    let host = if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let ip = ip
            .parse::<Ipv6Addr>()
            .map_err(|_| invalid("无效的 IPv6 地址。"))?;
        if let Some(v4) = ip.to_ipv4_mapped() {
            v4.to_string()
        } else {
            ip.to_string()
        }
    } else if let Ok(ip) = host.parse::<Ipv4Addr>() {
        ip.to_string()
    } else {
        host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
    };
    let port = port
        .parse::<u16>()
        .map_err(|_| invalid("无效的 SSH 端口。"))?;
    Ok((host, port))
}

fn validate_nodes(catalog: &Catalog, nodes: &[SavedProfile]) -> io::Result<()> {
    if !(2..=MAX_NODES).contains(&nodes.len()) {
        return Err(invalid("请选择一至两个跳板和一个目标。"));
    }
    let mut ids = HashSet::<&ProfileId>::new();
    let mut addresses = HashSet::new();
    for node in nodes {
        verify_exact_profile(catalog, node)?;
        let p = &node.profile;
        p.validate()?;
        if !p.auth.is_private_key()
            || p.proxy.is_some()
            || p.jump_profile_id.is_some()
            || p.vault_password_ref.is_some()
            || p.advanced.is_some()
            || !ids.insert(&node.id)
            || !addresses.insert(endpoint_key(&p.address)?)
        {
            return Err(invalid(
                "仅支持不同的独立保存私钥节点，不支持重复地址、代理、已存跳板、凭据库或高级设置组合。",
            ));
        }
    }
    Ok(())
}

fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "连接库已变化，请重新核对整个跳板顺序。",
    )
}

impl ProfileStore {
    /// A separate explicit route review; existing pair review and persisted
    /// schemas remain unchanged. Require already-persisted V6 revision so
    /// cooperating writes, including edit/revert ABA, invalidate the draft.
    /// Older catalogs are never upgraded by this read-only action.
    pub fn review_explicit_key_jump_chain(
        &self,
        expected: &[SavedProfile],
    ) -> io::Result<ReviewedExplicitKeyJumpChain> {
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if !self.persisted
            || current != self.doc
            || current.version != VAULT_ID_VERSION
            || current
                .catalog_revision
                .is_none_or(|revision| revision == 0)
        {
            return Err(stale());
        }
        validate_nodes(&current, expected)?;
        Ok(ReviewedExplicitKeyJumpChain {
            path: self.path.clone(),
            catalog: current,
            nodes: expected.to_vec(),
        })
    }

    /// Consume this inert ticket for a *point-in-time* catalog CAS check.
    /// Nothing is persisted or launched. A future worker admission API must
    /// perform its own equivalent CAS while holding the writer guard; this
    /// check is deliberately not a reusable connection authorization.
    pub fn confirm_explicit_key_jump_chain(
        &self,
        review: ReviewedExplicitKeyJumpChain,
    ) -> io::Result<()> {
        self.with_current_explicit_key_jump_chain(review, |_| ())
    }

    /// The private callback sees only the projected pinned metadata and is
    /// invoked under the same writer guard as the exact catalog comparison.
    /// Its result is unit: no reusable approval can leave this boundary.
    /// A later worker must provide an independent, visible owner review
    /// before credentials, key reads, or transport work are introduced.
    fn with_current_explicit_key_jump_chain(
        &self,
        review: ReviewedExplicitKeyJumpChain,
        consume: impl FnOnce(&ApprovedExplicitKeyJumpChain),
    ) -> io::Result<()> {
        if self.path != review.path {
            return Err(stale());
        }
        let _guard = writer_lock(&self.path)?;
        let DiskDocument::Current(current) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if !self.persisted
            || current.version != VAULT_ID_VERSION
            || current != review.catalog
            || current != self.doc
        {
            return Err(stale());
        }
        let revision = current
            .catalog_revision
            .filter(|v| *v != 0)
            .ok_or_else(stale)?;
        validate_nodes(&current, &review.nodes)?;
        let nodes = review
            .nodes
            .into_iter()
            .map(|node| {
                let p = node.profile;
                let pin = p.checked_pin()?;
                Ok(PinnedNode {
                    id: node.id,
                    address: p.address,
                    user: p.user,
                    pin,
                    identity: p.identity.ok_or_else(|| invalid("缺少私钥路径。"))?,
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        consume(&ApprovedExplicitKeyJumpChain {
            catalog_id: current.catalog_id,
            revision,
            path: review.path,
            nodes,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{Profile, ProfileAuth};
    use std::fs;

    fn key(label: &str, address: &str) -> Profile {
        Profile {
            label: label.into(),
            address: address.into(),
            user: "fixture".into(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(std::env::temp_dir().join("synthetic-never-read")),
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }

    #[test]
    fn explicit_chain_exact_order_revision_and_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let mut rows = Vec::new();
        for (label, address) in [
            ("root", "127.0.0.1:2211"),
            ("middle", "[::1]:2212"),
            ("target", "example.test:2213"),
            ("extra", "127.0.0.1:2214"),
        ] {
            let id = store.insert_with_id(key(label, address)).unwrap();
            rows.push(store.get_by_id(&id).unwrap().clone());
        }
        let before = fs::read(&path).unwrap();
        assert!(store.review_explicit_key_jump_chain(&rows[..3]).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let upgrade = store.review_portable_upgrade().unwrap();
        store.enable_reviewed_portable_metadata(upgrade).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.review_explicit_key_jump_chain(&rows[..1]).is_err());
        assert!(store.review_explicit_key_jump_chain(&rows).is_err());
        assert!(
            store
                .review_explicit_key_jump_chain(&[rows[0].clone(), rows[0].clone()])
                .is_err()
        );
        let pair = store.review_explicit_key_jump_chain(&rows[..2]).unwrap();
        assert!(pair.ordered_nodes() == &rows[..2]);
        store.confirm_explicit_key_jump_chain(pair).unwrap();
        let review = store.review_explicit_key_jump_chain(&rows[..3]).unwrap();
        assert!(review.ordered_nodes() == &rows[..3]);
        store.confirm_explicit_key_jump_chain(review).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);

        // Any cooperating edit and revert invalidates the whole-route ticket.
        let review = store.review_explicit_key_jump_chain(&rows[..3]).unwrap();
        let mut changed = rows[3].profile.clone();
        changed.label = "renamed".into();
        store.save(&rows[3], changed).unwrap();
        let edited = store.get_by_id(&rows[3].id).unwrap().clone();
        store.save(&edited, rows[3].profile.clone()).unwrap();
        assert!(store.confirm_explicit_key_jump_chain(review).is_err());
        let review = store.review_explicit_key_jump_chain(&rows[..3]).unwrap();
        let other = ProfileStore::at(temp.path().join("other.json")).unwrap();
        assert!(other.confirm_explicit_key_jump_chain(review).is_err());
    }

    #[test]
    fn private_route_consumes_exact_pins_and_cleans_partial_parents() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let mut rows = Vec::new();
        for (i, address) in ["root.test:22", "middle.test:23", "target.test:24"]
            .into_iter()
            .enumerate()
        {
            let mut p = key(&format!("node{i}"), address);
            p.host_key = Fingerprint::Sha256([u8::try_from(i).unwrap(); 32]).to_string();
            let id = store.insert_with_id(p).unwrap();
            rows.push(store.get_by_id(&id).unwrap().clone());
        }
        let upgrade = store.review_portable_upgrade().unwrap();
        store.enable_reviewed_portable_metadata(upgrade).unwrap();
        let before = fs::read(&path).unwrap();
        let review = store.review_explicit_key_jump_chain(&rows).unwrap();
        store
            .with_current_explicit_key_jump_chain(review, |approved| {
                assert_eq!(approved.path, path);
                assert_eq!(approved.catalog_id, store.doc.catalog_id);
                assert_eq!(Some(approved.revision), store.doc.catalog_revision);
                for (frozen, saved) in approved.nodes.iter().zip(&rows) {
                    assert_eq!(frozen.id, saved.id);
                    assert_eq!(frozen.address, saved.profile.address);
                    assert_eq!(frozen.user, saved.profile.user);
                    assert_eq!(frozen.pin, saved.profile.checked_pin().unwrap());
                    assert_eq!(Some(&frozen.identity), saved.profile.identity.as_ref());
                }
                let mut parents = ParentStack::from_route(approved);
                assert_eq!(parents.record(1, 9), Err(9)); // no skipped root
                assert_eq!(parents.record(0, 0), Ok(()));
                assert_eq!(parents.record(0, 9), Err(9)); // no duplicate
                let mut closed = Vec::new();
                assert!(
                    parents
                        .cleanup_reverse(|owner| {
                            closed.push(owner);
                            Ok::<_, ()>(())
                        })
                        .is_empty()
                );
                assert_eq!(closed, [0]); // cancel after only the root opened

                let mut parents = ParentStack::from_route(approved);
                assert_eq!(parents.record(0, 0), Ok(()));
                assert_eq!(parents.record(1, 1), Ok(()));
                assert_eq!(parents.record(2, 9), Err(9)); // final is never a parent
                closed.clear();
                assert_eq!(
                    parents.cleanup_reverse(|owner| {
                        closed.push(owner);
                        Err(owner)
                    }),
                    [1, 0]
                );
                assert_eq!(closed, [1, 0]); // one failure cannot skip ancestors
            })
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);

        let review = store.review_explicit_key_jump_chain(&rows[..2]).unwrap();
        store
            .with_current_explicit_key_jump_chain(review, |approved| {
                let mut parents = ParentStack::from_route(approved);
                assert_eq!(parents.record(0, 0), Ok(()));
                assert_eq!(parents.record(1, 1), Err(1));
                assert!(parents.cleanup_reverse(|_| Ok::<_, ()>(())).is_empty());
                let empty = ParentStack::<u8>::from_route(approved);
                assert!(
                    empty
                        .cleanup_reverse(|_| -> Result<(), ()> {
                            panic!("cancel before root must not close anything")
                        })
                        .is_empty()
                );
            })
            .unwrap();

        let review = store.review_explicit_key_jump_chain(&rows).unwrap();
        let mut changed = rows[1].profile.clone();
        changed.user = "changed".into();
        store.save(&rows[1], changed).unwrap();
        let edited = store.get_by_id(&rows[1].id).unwrap().clone();
        store.save(&edited, rows[1].profile.clone()).unwrap();
        assert!(
            store
                .with_current_explicit_key_jump_chain(review, |_| {
                    panic!("stale ABA route must not reach the consumer")
                })
                .is_err()
        );
    }

    #[test]
    fn explicit_chain_rejects_endpoint_alias_and_existing_route() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(temp.path().join("profiles.json")).unwrap();
        let mut rows = Vec::new();
        for (label, address) in [
            ("root", "EXAMPLE.test.:0022"),
            ("alias", "example.test:22"),
            ("v4", "127.0.0.1:2212"),
            ("mapped", "[::ffff:7f00:1]:2212"),
            ("target", "[::1]:2213"),
        ] {
            let id = store.insert_with_id(key(label, address)).unwrap();
            rows.push(store.get_by_id(&id).unwrap().clone());
        }
        let upgrade = store.review_portable_upgrade().unwrap();
        store.enable_reviewed_portable_metadata(upgrade).unwrap();
        assert!(store.review_explicit_key_jump_chain(&rows[..2]).is_err());
        assert!(store.review_explicit_key_jump_chain(&rows[2..4]).is_err());
        let mut routed = rows[4].profile.clone();
        routed.jump_profile_id = Some(Box::new(rows[0].id.clone()));
        store.save(&rows[4], routed).unwrap();
        let routed = store.get_by_id(&rows[4].id).unwrap().clone();
        assert!(
            store
                .review_explicit_key_jump_chain(&[rows[0].clone(), routed.clone()])
                .is_err()
        );
        assert!(store.review_saved_key_jump(&routed).is_ok());

        let mut password = key("password", "localhost:2214");
        password.auth = ProfileAuth::Password;
        password.identity = None;
        let id = store.insert_with_id(password).unwrap();
        let password = store.get_by_id(&id).unwrap().clone();
        assert!(
            store
                .review_explicit_key_jump_chain(&[rows[0].clone(), password])
                .is_err()
        );

        let mut proxy = key("proxy", "localhost:2215");
        proxy.proxy = Some(Box::new(crate::proxy::ProxyRoute {
            kind: crate::proxy::ProxyKind::Socks5,
            address: "127.0.0.1:1080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
        }));
        let id = store.insert_with_id(proxy).unwrap();
        let proxy = store.get_by_id(&id).unwrap().clone();
        assert!(
            store
                .review_explicit_key_jump_chain(&[proxy, rows[2].clone()])
                .is_err()
        );
        let mut unsaved = rows[2].clone();
        unsaved.profile.label = "unsaved".into();
        assert!(
            store
                .review_explicit_key_jump_chain(&[rows[0].clone(), unsaved])
                .is_err()
        );
    }
}
