//! Explicit saved-profile X11 route. The catalog snapshot is captured before
//! local metadata inspection; final worker admission consumes it under CAS.
use super::*;
use crate::x11::{LinuxReview, LocalDisplay};

fn eligible(row: &SavedProfile) -> io::Result<Target> {
    let profile = &row.profile;
    if profile.auth != ProfileAuth::PrivateKey
        || profile.proxy.is_some()
        || profile.jump_profile_id.is_some()
        || profile.vault_password_ref.is_some()
    {
        return Err(invalid(
            "X11 仅支持已保存的直连 SSH 无口令私钥；不自动回退。",
        ));
    }
    profile.target()
}

struct Binding {
    path: PathBuf,
    catalog: Catalog,
    row: SavedProfile,
}

/// Before selecting local authority, freeze the exact saved catalog and row.
pub struct X11ProfileReview {
    binding: Binding,
    target: Target,
}

/// Display-only metadata from approved local descriptors; never cookie bytes.
#[derive(Clone)]
pub struct X11LocalMetadata {
    pub display: LocalDisplay,
    pub authority: PathBuf,
    pub hostname: Vec<u8>,
    pub socket: PathBuf,
    pub socket_uid: u32,
}

/// Inert metadata review, only explicit confirmation may consume it.
pub struct X11MetadataReview {
    binding: Binding,
    local: LinuxReview,
    metadata: X11LocalMetadata,
}

/// Move-only ready attempt, held inert until the real pane viewport is
/// explicitly confirmed and the saved profile is rechecked under writer lock.
pub struct SavedX11Attempt {
    binding: Binding,
    attempt: crate::ReviewedX11Attempt,
    metadata: X11LocalMetadata,
}

impl X11ProfileReview {
    pub fn inspect(
        self,
        display: LocalDisplay,
        authority: PathBuf,
    ) -> Result<X11MetadataReview, crate::x11::LinuxReviewError> {
        let local = LinuxReview::inspect(self.target, display, authority)?;
        let metadata = X11LocalMetadata {
            display: local.display(),
            authority: local.authority_path().to_owned(),
            hostname: local.local_hostname().to_vec(),
            socket: local.socket_path().to_owned(),
            socket_uid: local.socket_uid(),
        };
        Ok(X11MetadataReview {
            binding: self.binding,
            local,
            metadata,
        })
    }
}
impl X11MetadataReview {
    pub fn profile(&self) -> &SavedProfile {
        &self.binding.row
    }
    pub fn metadata(&self) -> &X11LocalMetadata {
        &self.metadata
    }
    /// Current UI scope authorizes only unencrypted key setup. No secret or
    /// raw target argument may substitute anything from the original review.
    pub fn confirm(self) -> Result<SavedX11Attempt, crate::x11::LinuxReviewError> {
        let attempt = self.local.confirm(crate::AttemptInputs::new())?;
        Ok(SavedX11Attempt {
            binding: self.binding,
            attempt,
            metadata: self.metadata,
        })
    }
}
impl SavedX11Attempt {
    pub fn profile(&self) -> &SavedProfile {
        &self.binding.row
    }
    pub fn metadata(&self) -> &X11LocalMetadata {
        &self.metadata
    }
}

impl ProfileStore {
    /// No profile write/migration, key read, cookie read, or network.
    /// V6 includes its catalog revision; V5 has full-snapshot equality only.
    pub fn review_x11_profile(&self, expected: &SavedProfile) -> io::Result<X11ProfileReview> {
        let _lock = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if !self.persisted || catalog != self.doc {
            return Err(stale());
        }
        verify_exact_profile(&catalog, expected)?;
        let target = eligible(expected)?;
        Ok(X11ProfileReview {
            binding: Binding {
                path: self.path.clone(),
                catalog,
                row: expected.clone(),
            },
            target,
        })
    }

    fn with_verified_x11_binding<T>(
        &self,
        binding: Binding,
        admit: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        if self.path != binding.path {
            return Err(stale());
        }
        let _lock = writer_lock(&self.path)?;
        let DiskDocument::Current(catalog) = read_profiles(&self.path)? else {
            return Err(stale());
        };
        if catalog != binding.catalog {
            return Err(stale());
        }
        verify_exact_profile(&catalog, &binding.row)?;
        eligible(&binding.row)?;
        admit()
    }
    pub(crate) fn start_saved_x11(
        &self,
        prepared: SavedX11Attempt,
        viewport: crate::Viewport,
    ) -> io::Result<crate::Connection> {
        self.with_verified_x11_binding(prepared.binding, || {
            crate::Connection::start_reviewed_x11(prepared.attempt, viewport)
        })
    }
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "X11 保存配置已变化，请重新选择和核对。",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(label: &str) -> Profile {
        Profile {
            label: label.into(),
            address: "fixture.invalid:22".into(),
            user: "fixture".into(),
            auth: ProfileAuth::PrivateKey,
            identity: Some(std::env::temp_dir().join("missing-fixture-key")),
            host_key: Fingerprint::Sha256([7; 32]).to_string(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            advanced: None,
            initial_dir: None,
        }
    }
    #[test]
    fn x11_profile_exact_catalog_cas_and_no_credential_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        store.insert(profile("fixture")).unwrap();
        let saved = store.get_record("fixture").unwrap().clone();
        let ticket = store.review_x11_profile(&saved).unwrap();
        assert_eq!(
            store
                .with_verified_x11_binding(ticket.binding, || Ok(7))
                .unwrap(),
            7
        );
        let ticket = store.review_x11_profile(&saved).unwrap();
        store.insert(profile("other")).unwrap();
        assert!(
            store
                .with_verified_x11_binding(ticket.binding, || -> io::Result<()> {
                    panic!("stale catalog admitted")
                })
                .is_err()
        );
        store.enable_vault_bindings().unwrap();
        let ticket = store.review_x11_profile(&saved).unwrap();
        store.set_favorite(&saved, false, true).unwrap();
        let changed = store.get_record("fixture").unwrap().clone();
        store.set_favorite(&changed, true, false).unwrap();
        assert!(
            store
                .with_verified_x11_binding(ticket.binding, || -> io::Result<()> {
                    panic!("ABA admitted")
                })
                .is_err()
        );
        let ticket = store.review_x11_profile(&saved).unwrap();
        let foreign = ProfileStore::at(tmp.path().join("other.json")).unwrap();
        assert!(
            foreign
                .with_verified_x11_binding(ticket.binding, || -> io::Result<()> {
                    panic!("wrong catalog admitted")
                })
                .is_err()
        );
    }
    #[test]
    fn x11_profile_rejects_password_and_proxy_without_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        let mut p = profile("password");
        p.identity = None;
        p.auth = ProfileAuth::Password;
        store.insert(p).unwrap();
        let saved = store.get_record("password").unwrap();
        assert!(store.review_x11_profile(saved).is_err());
        let mut p = profile("proxy");
        p.proxy = Some(Box::new(crate::proxy::ProxyRoute {
            kind: crate::proxy::ProxyKind::Socks5,
            address: "127.0.0.1:1080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
        }));
        // Route fixture construction is independently validated by ProfileStore.
        store.insert(p).unwrap();
        let saved = store.get_record("proxy").unwrap();
        assert!(store.review_x11_profile(saved).is_err());
    }
}
