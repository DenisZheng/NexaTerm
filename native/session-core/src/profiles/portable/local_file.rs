//! User-selected encrypted portable backup files. No default paths or
//! plaintext serialization to disk; do not read Vault or SSH identity files.
use super::encrypted::{MAX_BUNDLE_BYTES, SealedPortableMetadata, UntrustedPortableEnvelope};
use crate::{
    external_desktop::object_identity,
    selected_file::{self, SelectedFileError},
};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

const EXTENSIONS: &[&str] = &["nxpbackup"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackupFileError {
    InvalidPath,
    UnsafeFile,
    Unavailable,
    Changed,
    Limit,
    InvalidEnvelope,
    Occupied,
    /// Creation was dispatched; an encrypted partial or completed file may
    /// remain. Never automatically delete, overwrite or retry it.
    WriteUnknown,
}
fn selected_error(error: SelectedFileError) -> BackupFileError {
    match error {
        SelectedFileError::InvalidPath => BackupFileError::InvalidPath,
        SelectedFileError::UnsafeFile => BackupFileError::UnsafeFile,
        SelectedFileError::Unavailable => BackupFileError::Unavailable,
        SelectedFileError::FileChanged => BackupFileError::Changed,
        SelectedFileError::Limit => BackupFileError::Limit,
    }
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The exact bounded ciphertext snapshot selected by the user. Never reads
/// another path on unlock; not yet authenticated.
pub struct SelectedEncryptedFile {
    path: PathBuf,
    sha256: String,
    bytes: usize,
    envelope: UntrustedPortableEnvelope,
}
impl SelectedEncryptedFile {
    pub fn read(path: &Path) -> Result<Self, BackupFileError> {
        let wire = selected_file::read_regular(path, EXTENSIONS, MAX_BUNDLE_BYTES)
            .map_err(selected_error)?;
        let envelope = UntrustedPortableEnvelope::from_untrusted_bytes(&wire)
            .map_err(|_| BackupFileError::InvalidEnvelope)?;
        Ok(Self {
            path: path.to_owned(),
            sha256: digest(&wire),
            bytes: wire.len(),
            envelope,
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn into_envelope(self) -> UntrustedPortableEnvelope {
        self.envelope
    }
}

/// Read-only review of a new explicitly selected destination. Captures parent
/// directory identity; no output is created until `write_sealed`.
pub struct NewBackupDestination {
    path: PathBuf,
    parent_identity: (u64, u64),
    // Retain the original handle through approval and write to prevent
    // immediate inode reuse (and directory rename on Windows).
    _review_parent: selected_file::OpenedPath,
}
pub struct BackupFileReceipt {
    pub path: PathBuf,
    pub bytes: usize,
    pub sha256: String,
}
impl NewBackupDestination {
    pub fn review(path: &Path) -> Result<Self, BackupFileError> {
        Self::review_extension(path, EXTENSIONS)
    }
    pub(crate) fn review_extension(
        path: &Path,
        extensions: &[&str],
    ) -> Result<Self, BackupFileError> {
        selected_file::validate_path(path, extensions).map_err(selected_error)?;
        let parent =
            selected_file::open_path(path.parent().ok_or(BackupFileError::InvalidPath)?, true)
                .map_err(selected_error)?;
        let parent_identity =
            object_identity(&parent.file).map_err(|_| BackupFileError::Unavailable)?;
        ensure_missing(path, &parent.file)?;
        Ok(Self {
            path: path.to_owned(),
            parent_identity,
            _review_parent: parent,
        })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn write_sealed(
        self,
        sealed: SealedPortableMetadata,
    ) -> Result<BackupFileReceipt, BackupFileError> {
        self.write_bounded(sealed.as_bytes(), MAX_BUNDLE_BYTES)
    }
    pub(crate) fn write_bounded(
        self,
        bytes: &[u8],
        max: usize,
    ) -> Result<BackupFileReceipt, BackupFileError> {
        if bytes.is_empty() || bytes.len() > max {
            return Err(BackupFileError::Limit);
        }
        let parent_path = self.path.parent().ok_or(BackupFileError::InvalidPath)?;
        let parent = selected_file::open_path(parent_path, true).map_err(selected_error)?;
        if object_identity(&parent.file).map_err(|_| BackupFileError::Changed)?
            != self.parent_identity
        {
            return Err(BackupFileError::Changed);
        }
        // A competing creator is still refused atomically at open below.
        ensure_missing(&self.path, &parent.file)?;
        let mut file = create_new(&self.path, &parent.file)?;
        let result = (|| {
            let id = object_identity(&file).map_err(|_| BackupFileError::WriteUnknown)?;
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|_| BackupFileError::WriteUnknown)?;
            if file
                .metadata()
                .map_err(|_| BackupFileError::WriteUnknown)?
                .len()
                != bytes.len() as u64
            {
                return Err(BackupFileError::WriteUnknown);
            }
            Ok(id)
        })();
        drop(file);
        let id = result?;
        // Check the selected textual path still identifies our actual file
        // and original parent. On Unix a directory can have been renamed
        // after openat; do not claim destination success if its path changed.
        let current_parent = selected_file::open_path(parent_path, true)
            .map_err(|_| BackupFileError::WriteUnknown)?;
        let mut current_file = selected_file::open_path(&self.path, false)
            .map_err(|_| BackupFileError::WriteUnknown)?;
        if object_identity(&current_parent.file).map_err(|_| BackupFileError::WriteUnknown)?
            != self.parent_identity
            || object_identity(&current_file.file).map_err(|_| BackupFileError::WriteUnknown)? != id
        {
            return Err(BackupFileError::WriteUnknown);
        }
        let actual = selected_file::read_open_regular(&mut current_file.file, max)
            .map_err(|_| BackupFileError::WriteUnknown)?;
        let final_path = selected_file::open_path(&self.path, false)
            .map_err(|_| BackupFileError::WriteUnknown)?;
        if object_identity(&final_path.file).map_err(|_| BackupFileError::WriteUnknown)? != id {
            return Err(BackupFileError::WriteUnknown);
        }
        if actual.as_slice() != bytes {
            return Err(BackupFileError::WriteUnknown);
        }
        Ok(BackupFileReceipt {
            path: self.path,
            bytes: actual.len(),
            sha256: digest(&actual),
        })
    }
}
#[cfg(unix)]
fn ensure_missing(path: &Path, parent: &File) -> Result<(), BackupFileError> {
    use rustix::{
        fs::{AtFlags, statat},
        io::Errno,
    };
    match statat(
        parent,
        path.file_name().ok_or(BackupFileError::InvalidPath)?,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(_) => Err(BackupFileError::Occupied),
        Err(Errno::NOENT) => Ok(()),
        Err(_) => Err(BackupFileError::Unavailable),
    }
}
#[cfg(windows)]
fn ensure_missing(path: &Path, _parent: &File) -> Result<(), BackupFileError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Err(BackupFileError::Occupied),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(BackupFileError::Unavailable),
    }
}
#[cfg(unix)]
fn create_new(path: &Path, parent: &File) -> Result<File, BackupFileError> {
    use rustix::{
        fs::{Mode, OFlags, openat},
        io::Errno,
    };
    openat(
        parent,
        path.file_name().ok_or(BackupFileError::InvalidPath)?,
        OFlags::WRONLY
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map(File::from)
    .map_err(|e| {
        if e == Errno::EXIST {
            BackupFileError::Occupied
        } else {
            BackupFileError::WriteUnknown
        }
    })
}
#[cfg(windows)]
fn create_new(path: &Path, _parent: &File) -> Result<File, BackupFileError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    // All parent handles remain owned by caller without delete sharing.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                BackupFileError::Occupied
            } else {
                BackupFileError::WriteUnknown
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::portable::{
        PortableDocument,
        encrypted::{BackupPassword, BundleError},
    };
    use std::fs;
    const DTO: &[u8]=br#"{"format":"nexaterm-native-portable-metadata","version":1,"capture":"0123456789abcdef0123456789abcdef","source_revision":1,"rows":[{"row":1,"label":"PRIVATE-SYNTHETIC-MARKER","address":"fixture.example:22","user":"fixture","host_key":"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","auth":"prompt_password","route":"direct","group":null,"favorite":false,"remote_initial_dir":null}],"groups":[],"preferences":{"theme":null,"recent_limit":null}}"#;
    fn password() -> BackupPassword {
        BackupPassword::from_string("fixture backup passphrase".into()).unwrap()
    }
    fn sealed() -> SealedPortableMetadata {
        SealedPortableMetadata::seal(
            PortableDocument::parse_untrusted_metadata(DTO).unwrap(),
            password(),
        )
        .unwrap()
    }
    fn root(dir: &tempfile::TempDir) -> PathBuf {
        #[cfg(unix)]
        {
            dir.path().canonicalize().unwrap()
        }
        #[cfg(windows)]
        {
            dir.path().to_owned()
        }
    }
    #[test]
    fn selected_backup_roundtrip_and_first_creator_noclobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = root(&dir).join("selected.nxpbackup");
        let destination = NewBackupDestination::review(&path).unwrap();
        assert!(!path.exists());
        let other = NewBackupDestination::review(&path).unwrap();
        let receipt = destination.write_sealed(sealed()).unwrap();
        assert_eq!(receipt.path, path);
        let before = fs::read(&path).unwrap();
        assert_eq!(receipt.sha256, digest(&before));
        assert!(
            !before
                .windows(b"PRIVATE-SYNTHETIC-MARKER".len())
                .any(|b| b == b"PRIVATE-SYNTHETIC-MARKER")
        );
        assert!(matches!(
            other.write_sealed(sealed()),
            Err(BackupFileError::Occupied)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        let source = SelectedEncryptedFile::read(&path).unwrap();
        assert_eq!(source.bytes(), receipt.bytes);
        assert_eq!(source.sha256(), receipt.sha256);
        let doc = source.into_envelope().unlock(password()).unwrap();
        assert_eq!(doc.rows()[0].label, "PRIVATE-SYNTHETIC-MARKER");
        let source = SelectedEncryptedFile::read(&path).unwrap();
        assert_eq!(
            source
                .into_envelope()
                .unlock(BackupPassword::from_string("wrong fixture pass".into()).unwrap())
                .err(),
            Some(BundleError::AuthenticationFailed)
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    #[test]
    fn selected_backup_rejects_non_envelope_limits_extension_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = root(&dir);
        let invalid = root.join("invalid.nxpbackup");
        fs::write(&invalid, DTO).unwrap();
        assert!(matches!(
            SelectedEncryptedFile::read(&invalid),
            Err(BackupFileError::InvalidEnvelope)
        ));
        let large = root.join("large.nxpbackup");
        File::create(&large)
            .unwrap()
            .set_len(MAX_BUNDLE_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(
            SelectedEncryptedFile::read(&large),
            Err(BackupFileError::Limit)
        ));
        let directory = root.join("directory.nxpbackup");
        fs::create_dir(&directory).unwrap();
        assert!(matches!(
            SelectedEncryptedFile::read(&directory),
            Err(BackupFileError::UnsafeFile)
        ));
        assert!(matches!(
            NewBackupDestination::review(&directory),
            Err(BackupFileError::Occupied)
        ));
        assert!(matches!(
            NewBackupDestination::review(Path::new("relative.nxpbackup")),
            Err(BackupFileError::InvalidPath)
        ));
        assert!(matches!(
            NewBackupDestination::review(&root.join("wrong.txt")),
            Err(BackupFileError::InvalidPath)
        ));
        assert_eq!(fs::read(&invalid).unwrap(), DTO);
    }
    #[cfg(unix)]
    #[test]
    fn selected_backup_symlink_parent_leaf_and_parent_replacement_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = root(&dir);
        let parent = root.join("original");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("file.nxpbackup");
        let plan = NewBackupDestination::review(&path).unwrap();
        let moved = root.join("moved");
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir(&parent).unwrap();
        assert!(matches!(
            plan.write_sealed(sealed()),
            Err(BackupFileError::Changed)
        ));
        assert!(!path.exists() && !moved.join("file.nxpbackup").exists());
        let alias = root.join("alias");
        symlink(&moved, &alias).unwrap();
        assert!(matches!(
            NewBackupDestination::review(&alias.join("file.nxpbackup")),
            Err(BackupFileError::UnsafeFile)
        ));
        let leaf = root.join("leaf.nxpbackup");
        symlink(&path, &leaf).unwrap();
        assert!(matches!(
            NewBackupDestination::review(&leaf),
            Err(BackupFileError::Occupied)
        ));
        assert!(matches!(
            SelectedEncryptedFile::read(&leaf),
            Err(BackupFileError::UnsafeFile)
        ));
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn selected_backup_fifo_input_and_output_refused_without_blocking() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let dir = tempfile::tempdir().unwrap();
        let path = root(&dir).join("pipe.nxpbackup");
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        assert!(matches!(
            SelectedEncryptedFile::read(&path),
            Err(BackupFileError::UnsafeFile)
        ));
        assert!(matches!(
            NewBackupDestination::review(&path),
            Err(BackupFileError::Occupied)
        ));
    }
}
