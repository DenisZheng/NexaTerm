//! Immutable admission binding for a download destination. Parent identity is
//! deliberately independent of mtime/size: related queued downloads may create
//! other children. The retained read-only handle prevents ordinary inode reuse
//! while a target is queued. A lease revalidates the actual named parent before
//! the first SFTP channel and before staging/publication/cleanup.
use super::{
    Reply,
    local_tree_manifest::{DirectoryId, validate_absolute_path},
};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) const PARENT_CHANGED: &str = "本地目标父目录已变化或无法核对，请重新选择；不会改投。";
const PARENT_INVALID: &str = "请选择可核对的普通本地父目录。";

#[derive(Clone, Debug)]
pub struct LocalDestinationParent(Arc<ParentBinding>);

#[derive(Debug)]
struct ParentBinding {
    selected: PathBuf,
    canonical: PathBuf,
    identity: DirectoryId,
    admitted: File,
}

#[derive(Clone, Debug)]
pub struct LocalDestinationStamp {
    parent: LocalDestinationParent,
    path: PathBuf,
}

pub(super) struct DestinationLease {
    stamp: LocalDestinationStamp,
    pub(super) parent: File,
}

impl LocalDestinationParent {
    /// Blocking and read-only. One shared binding is captured for all mixed
    /// batch targets; no target name is created or inspected at admission.
    pub fn capture(parent: &Path) -> Reply<Self> {
        validate_absolute_path(parent)?;
        let selected: PathBuf = parent.components().collect();
        let admitted = open_parent(&selected, true).map_err(|_| PARENT_INVALID)?;
        let identity = DirectoryId::read(&admitted).map_err(|_| PARENT_INVALID)?;
        let canonical = selected.canonicalize().map_err(|_| PARENT_INVALID)?;
        validate_absolute_path(&canonical)?;
        let named = open_parent(&canonical, true).map_err(|_| PARENT_INVALID)?;
        identity.verify(&named).map_err(|_| PARENT_INVALID)?;
        let binding = Self(Arc::new(ParentBinding {
            selected,
            canonical,
            identity,
            admitted,
        }));
        binding.verify()?;
        Ok(binding)
    }

    pub fn path(&self) -> &Path {
        &self.0.selected
    }

    pub fn target(&self, path: &Path) -> Reply<LocalDestinationStamp> {
        validate_absolute_path(path)?;
        let path: PathBuf = path.components().collect();
        if path.file_name().is_none() || path.parent() != Some(self.path()) {
            return Err("下载目标不属于本次选择的本地父目录。".into());
        }
        Ok(LocalDestinationStamp {
            parent: self.clone(),
            path,
        })
    }

    fn changed(&self) -> String {
        format!("{PARENT_CHANGED} 原父目录：{:?}", self.path())
    }

    fn verify(&self) -> Reply<()> {
        let original = &self.0;
        original
            .identity
            .verify(&original.admitted)
            .map_err(|_| self.changed())?;
        // Reject a changed alias as well as same-spelling parent replacement.
        if original
            .selected
            .canonicalize()
            .map_err(|_| self.changed())?
            != original.canonical
        {
            return Err(self.changed());
        }
        let selected = open_parent(&original.selected, true).map_err(|_| self.changed())?;
        original
            .identity
            .verify(&selected)
            .map_err(|_| self.changed())?;
        let canonical = open_parent(&original.canonical, true).map_err(|_| self.changed())?;
        original
            .identity
            .verify(&canonical)
            .map_err(|_| self.changed())
    }
}

impl LocalDestinationStamp {
    /// Blocking: call in a background executor before admitting a GUI row.
    pub fn capture(path: &Path) -> Reply<Self> {
        validate_absolute_path(path)?;
        let path: PathBuf = path.components().collect();
        let parent = path.parent().ok_or(PARENT_INVALID)?;
        LocalDestinationParent::capture(parent)?.target(&path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read-only revalidation of the captured original parent at confirmation.
    /// The worker still acquires and revalidates its active lease before INIT.
    pub fn verify_parent_identity(&self) -> Reply<()> {
        self.parent.verify()
    }

    pub(super) fn open(&self) -> Reply<DestinationLease> {
        let binding = &self.parent.0;
        self.parent.verify()?;
        // On Windows deny FILE_SHARE_DELETE during active work, not during
        // queue admission. Unix mutation uses the held directory fd.
        let parent = open_parent(&binding.canonical, false).map_err(|_| self.parent.changed())?;
        binding
            .identity
            .verify(&parent)
            .map_err(|_| self.parent.changed())?;
        let lease = DestinationLease {
            stamp: self.clone(),
            parent,
        };
        lease.verify()?;
        Ok(lease)
    }
}

impl DestinationLease {
    pub(super) fn verify(&self) -> Reply<()> {
        self.stamp
            .parent
            .0
            .identity
            .verify(&self.parent)
            .map_err(|_| self.stamp.parent.changed())?;
        self.stamp.parent.verify()
    }

    pub(super) fn canonical_parent(&self) -> &Path {
        &self.stamp.parent.0.canonical
    }

    pub(super) fn leaf(&self) -> &std::ffi::OsStr {
        self.stamp.path.file_name().expect("validated target leaf")
    }

    #[cfg(any(windows, test))]
    pub(super) fn target(&self) -> PathBuf {
        self.canonical_parent().join(self.leaf())
    }
}

#[cfg(unix)]
fn open_parent(path: &Path, _allow_delete: bool) -> Reply<File> {
    super::local_tree_manifest::open_root(path).map_err(|_| PARENT_INVALID.into())
}

#[cfg(windows)]
pub(super) fn open_parent(path: &Path, allow_delete: bool) -> Reply<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    };
    let mut share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    if allow_delete {
        share |= FILE_SHARE_DELETE;
    }
    let file = std::fs::OpenOptions::new()
        // These handles identify/traverse the parent; contents are read or
        // created by separate verified child operations. The WDK rename
        // contract recommends this minimal access so its internal relative
        // target open does not conflict with the parent handle.
        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| PARENT_INVALID)?;
    DirectoryId::read(&file).map_err(|_| PARENT_INVALID)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn same_named_parent_replaced_while_waiting_is_refused_for_every_shared_target() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("selected");
        fs::create_dir(&parent).unwrap();
        let bound = LocalDestinationParent::capture(&parent).unwrap();
        let a = bound.target(&parent.join("a")).unwrap();
        let b = bound.target(&parent.join("b")).unwrap();
        fs::rename(&parent, temp.path().join("old")).unwrap();
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("marker"), b"external").unwrap();
        assert!(a.open().is_err());
        assert!(b.open().is_err());
        assert_eq!(fs::read(parent.join("marker")).unwrap(), b"external");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
    }

    #[test]
    fn ordinary_sibling_creation_preserves_the_shared_parent_and_leaf_binding() {
        let temp = tempfile::tempdir().unwrap();
        let parent = LocalDestinationParent::capture(temp.path()).unwrap();
        let a = parent.target(&temp.path().join("a")).unwrap();
        let b = parent.target(&temp.path().join("b")).unwrap();
        let lease = a.open().unwrap();
        fs::write(lease.target(), b"own sibling").unwrap();
        assert!(lease.verify().is_ok());
        assert!(b.open().is_ok());
        assert!(parent.target(&temp.path().join("other/x")).is_err());
        assert!(parent.target(&temp.path().join("../x")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn selected_parent_symlink_or_changed_ancestor_alias_is_refused() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let one = temp.path().join("one");
        let two = temp.path().join("two");
        fs::create_dir_all(one.join("parent")).unwrap();
        fs::create_dir_all(two.join("parent")).unwrap();
        let alias = temp.path().join("alias");
        symlink(&one, &alias).unwrap();
        assert!(LocalDestinationParent::capture(&alias).is_err());
        let stamp = LocalDestinationStamp::capture(&alias.join("parent/result")).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&two, &alias).unwrap();
        assert!(stamp.open().is_err());
        assert!(!two.join("parent/result").exists());
    }
}
