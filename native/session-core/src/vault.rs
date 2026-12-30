//! Standalone native master-password vault. No SSH, profile, Tauri or OS-key integration.
use aes_gcm::{
    Aes256Gcm, Nonce, Tag,
    aead::{AeadInOut, KeyInit},
};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
};
use zeroize::Zeroizing;

const FILE: &str = "nexaterm-native-vault-v1.enc";
const LOCK: &str = "nexaterm-native-vault-v1.lock";
const MAGIC: &[u8; 8] = b"NXVAULT\0";
const VERSION: u32 = 1;
const MEMORY_KIB: u32 = 19 * 1024;
const ITERATIONS: u32 = 2;
const LANES: u32 = 1;
const HEADER: usize = 8 + 4 * 4 + 16 + 12;
const MAX_WIRE: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 128;
const MAX_SECRET: usize = 4096;
const MAX_MASTER: usize = 4096;
const MAX_LABEL: usize = 128;
static KDF_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultError {
    InvalidInput,
    Missing,
    Exists,
    Locked,
    Revoked,
    Stale,
    ProfileChanged,
    Busy,
    InvalidFile,
    UnsupportedVersion,
    AuthenticationFailed,
    Capacity,
    Crypto,
    Io,
}
impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Native vault: {self:?}")
    }
}
impl std::error::Error for VaultError {}
type Result<T> = std::result::Result<T, VaultError>;

pub struct MasterPassword(Zeroizing<Vec<u8>>);
impl MasterPassword {
    /// Consume the GUI's one owned UTF-8 buffer without cloning.
    pub fn from_string(value: String) -> Result<Self> {
        Self::new(Zeroizing::new(value.into_bytes()))
    }
    pub fn new(bytes: Zeroizing<Vec<u8>>) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_MASTER {
            return Err(VaultError::InvalidInput);
        }
        Ok(Self(bytes))
    }
}
pub struct SecretValue(Zeroizing<Vec<u8>>);
impl SecretValue {
    /// Consume the GUI's one owned UTF-8 buffer without cloning.
    pub fn from_string(value: String) -> Result<Self> {
        Self::new(Zeroizing::new(value.into_bytes()))
    }
    pub fn new(bytes: Zeroizing<Vec<u8>>) -> Result<Self> {
        if bytes.is_empty() || bytes.len() > MAX_SECRET {
            return Err(VaultError::InvalidInput);
        }
        Ok(Self(bytes))
    }
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum SecretKind {
    SshPassword = 1,
    KeyPassphrase = 2,
    ProxyUsername = 3,
    ProxyPassword = 4,
}
impl SecretKind {
    fn parse(byte: u8) -> Result<Self> {
        match byte {
            1 => Ok(Self::SshPassword),
            2 => Ok(Self::KeyPassphrase),
            3 => Ok(Self::ProxyUsername),
            4 => Ok(Self::ProxyPassword),
            _ => Err(VaultError::InvalidFile),
        }
    }
}
/// Stable random identity and revision, never a hash of a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    id: [u8; 16],
    revision: u64,
    kind: SecretKind,
}
impl SecretRef {
    pub fn kind(&self) -> SecretKind {
        self.kind
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn id_hex(&self) -> String {
        self.id.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
#[derive(Clone, PartialEq, Eq)]
pub struct SecretMetadata {
    pub reference: SecretRef,
    pub label: String,
}
struct Entry {
    metadata: SecretMetadata,
    value: SecretValue,
}
impl Entry {
    // Internal transactional copy only, all secret copies remain zeroizing.
    fn duplicate(&self) -> Self {
        Self {
            metadata: self.metadata.clone(),
            value: SecretValue(Zeroizing::new(self.value.0.to_vec())),
        }
    }
}
struct Unlocked {
    key: Zeroizing<[u8; 32]>,
    salt: [u8; 16],
    wire: Vec<u8>,
    entries: Vec<Entry>,
}
struct State {
    generation: u64,
    unlocked: Option<Unlocked>,
}

/// Single owner. Leases contain no key or plaintext and cannot keep the owner alive.
pub struct Vault {
    dir: PathBuf,
    state: Arc<Mutex<State>>,
}
pub struct VaultLease {
    dir: PathBuf,
    owner: Weak<Mutex<State>>,
    generation: u64,
}
impl Vault {
    /// The caller supplies an existing native data directory. The filename is fixed,
    /// never the Tauri vault. Neither open nor lock creates or rewrites the vault.
    pub fn at(dir: PathBuf) -> Result<Self> {
        check_dir(&dir)?;
        Ok(Self {
            dir,
            state: Arc::new(Mutex::new(State {
                generation: 0,
                unlocked: None,
            })),
        })
    }
    pub fn exists(&self) -> Result<bool> {
        Ok(read_wire(&self.dir)?.is_some())
    }
    pub fn create(&self, master: MasterPassword) -> Result<VaultLease> {
        let mut state = state_lock(&self.state)?;
        if state.unlocked.is_some() {
            return Err(VaultError::Busy);
        }
        let generation = next_generation(&state)?;
        let _guard = writer_lock(&self.dir)?;
        if read_wire(&self.dir)?.is_some() {
            return Err(VaultError::Exists);
        }
        let salt = random()?;
        let key = derive(&master, &salt)?;
        let wire = seal(&key, &salt, &[])?;
        persist(&self.dir, &wire, true)?;
        state.generation = generation;
        state.unlocked = Some(Unlocked {
            key,
            salt,
            wire,
            entries: Vec::new(),
        });
        Ok(self.lease(generation))
    }
    pub fn unlock(&self, master: MasterPassword) -> Result<VaultLease> {
        let mut state = state_lock(&self.state)?;
        if state.unlocked.is_some() {
            return Err(VaultError::Busy);
        }
        let generation = next_generation(&state)?;
        let _guard = writer_lock(&self.dir)?;
        let wire = read_wire(&self.dir)?.ok_or(VaultError::Missing)?;
        let salt = header(&wire)?;
        let key = derive(&master, &salt)?;
        let entries = unseal(&key, &wire)?;
        state.generation = generation;
        state.unlocked = Some(Unlocked {
            key,
            salt,
            wire,
            entries,
        });
        Ok(self.lease(generation))
    }
    fn lease(&self, generation: u64) -> VaultLease {
        VaultLease {
            dir: self.dir.clone(),
            owner: Arc::downgrade(&self.state),
            generation,
        }
    }
    pub fn lock(&self) -> Result<()> {
        let mut state = state_lock(&self.state)?;
        state.unlocked = None;
        // On overflow leave locked forever, never admit a reused generation.
        state.generation = next_generation(&state)?;
        Ok(())
    }
}
impl Drop for Vault {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.unlocked = None;
        }
    }
}
impl VaultLease {
    // Hold owner lock through disk CAS and secret access. Lock waits for any
    // admitted read; it cannot revoke copies that were already returned.
    fn with<T>(&self, f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        self.with_guard(|state, _guard| f(state))
    }
    fn with_guard<T>(&self, f: impl FnOnce(&mut State, VaultWriteGuard) -> Result<T>) -> Result<T> {
        let owner = self.owner.upgrade().ok_or(VaultError::Revoked)?;
        let mut state = state_lock(&owner)?;
        if state.generation != self.generation || state.unlocked.is_none() {
            return Err(VaultError::Revoked);
        }
        let _guard = writer_lock(&self.dir)?;
        let matches = match read_wire(&self.dir) {
            Ok(Some(bytes)) => bytes == state.unlocked.as_ref().unwrap().wire,
            Ok(None) => false,
            Err(error) => {
                state.unlocked = None;
                return Err(error);
            }
        };
        if !matches {
            state.unlocked = None;
            return Err(VaultError::Stale);
        }
        f(&mut state, _guard)
    }
    /// Worker-only retrieval; keep the cooperating writer CAS lock for the
    /// authentication attempt. The caller's short permit closure runs only
    /// after the bounded disk check, immediately before copying plaintext.
    pub(crate) fn read_for_auth<T>(
        &self,
        reference: SecretRef,
        admit: impl FnOnce(&SecretValue, VaultWriteGuard) -> Result<T>,
    ) -> Result<T> {
        if reference.kind != SecretKind::SshPassword {
            return Err(VaultError::InvalidInput);
        }
        self.with_guard(|state, guard| {
            let entry = state
                .unlocked
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .find(|entry| entry.metadata.reference == reference)
                .ok_or(VaultError::Stale)?;
            admit(&entry.value, guard)
        })
    }
    /// Exact metadata-only check for explicit binding. Never returns or
    /// copies the value. Keep cooperating writer guard through profile save.
    pub(crate) fn guard_metadata_for_binding(
        &self,
        expected: &SecretMetadata,
    ) -> Result<VaultWriteGuard> {
        if expected.reference.kind != SecretKind::SshPassword {
            return Err(VaultError::InvalidInput);
        }
        self.with_guard(|state, guard| {
            if state
                .unlocked
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .any(|entry| entry.metadata == *expected)
            {
                Ok(guard)
            } else {
                Err(VaultError::Stale)
            }
        })
    }
    pub fn list(&self) -> Result<Vec<SecretMetadata>> {
        self.with(|s| {
            Ok(s.unlocked
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .map(|e| e.metadata.clone())
                .collect())
        })
    }
    pub fn read(&self, reference: SecretRef) -> Result<SecretValue> {
        self.with(|s| {
            let e = s
                .unlocked
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .find(|e| e.metadata.reference == reference)
                .ok_or(VaultError::Stale)?;
            Ok(SecretValue(Zeroizing::new(e.value.0.to_vec())))
        })
    }
    pub fn insert(&self, kind: SecretKind, label: String, value: SecretValue) -> Result<SecretRef> {
        validate_label(&label)?;
        self.with(|s| {
            let u = s.unlocked.as_mut().unwrap();
            if u.entries.len() >= MAX_ENTRIES {
                return Err(VaultError::Capacity);
            }
            let id = random()?;
            if u.entries.iter().any(|e| e.metadata.reference.id == id) {
                return Err(VaultError::Crypto);
            }
            let reference = SecretRef {
                id,
                revision: 1,
                kind,
            };
            let mut entries: Vec<_> = u.entries.iter().map(Entry::duplicate).collect();
            entries.push(Entry {
                metadata: SecretMetadata { reference, label },
                value,
            });
            self.save(u, entries)?;
            Ok(reference)
        })
    }
    pub fn replace(
        &self,
        reference: SecretRef,
        label: String,
        value: SecretValue,
    ) -> Result<SecretRef> {
        validate_label(&label)?;
        self.with(|s| {
            let u = s.unlocked.as_mut().unwrap();
            let pos = u
                .entries
                .iter()
                .position(|e| e.metadata.reference == reference)
                .ok_or(VaultError::Stale)?;
            let reference = SecretRef {
                revision: reference
                    .revision
                    .checked_add(1)
                    .ok_or(VaultError::Capacity)?,
                ..reference
            };
            let mut entries: Vec<_> = u.entries.iter().map(Entry::duplicate).collect();
            entries[pos] = Entry {
                metadata: SecretMetadata { reference, label },
                value,
            };
            self.save(u, entries)?;
            Ok(reference)
        })
    }
    pub fn remove(&self, reference: SecretRef) -> Result<()> {
        self.with(|s| {
            let u = s.unlocked.as_mut().unwrap();
            let pos = u
                .entries
                .iter()
                .position(|e| e.metadata.reference == reference)
                .ok_or(VaultError::Stale)?;
            let mut entries: Vec<_> = u.entries.iter().map(Entry::duplicate).collect();
            entries.remove(pos);
            self.save(u, entries)
        })
    }
    fn save(&self, u: &mut Unlocked, entries: Vec<Entry>) -> Result<()> {
        let wire = seal(&u.key, &u.salt, &entries)?;
        persist(&self.dir, &wire, false)?;
        u.wire = wire;
        u.entries = entries;
        Ok(())
    }
    /// Verify the present password, replace key and salt atomically, revoke
    /// every old lease. A fresh lease must be obtained by unlocking again.
    pub fn rekey(&self, old: MasterPassword, new: MasterPassword) -> Result<()> {
        self.with(|s| {
            let generation = next_generation(s)?;
            let u = s.unlocked.as_ref().unwrap();
            let old_key = derive(&old, &u.salt)?;
            // Authenticate the exact current envelope; no secret key comparisons.
            drop(unseal(&old_key, &u.wire)?);
            let salt = random()?;
            let key = derive(&new, &salt)?;
            let wire = seal(&key, &salt, &u.entries)?;
            persist(&self.dir, &wire, false)?;
            s.unlocked = None;
            s.generation = generation;
            Ok(())
        })
    }
}
fn state_lock(s: &Mutex<State>) -> Result<MutexGuard<'_, State>> {
    s.lock().map_err(|_| VaultError::Locked)
}
fn next_generation(s: &State) -> Result<u64> {
    s.generation.checked_add(1).ok_or(VaultError::Capacity)
}
fn validate_label(label: &str) -> Result<()> {
    if label.is_empty() || label.len() > MAX_LABEL || label.chars().any(char::is_control) {
        return Err(VaultError::InvalidInput);
    }
    Ok(())
}
fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| VaultError::Crypto)?;
    Ok(bytes)
}
fn derive(master: &MasterPassword, salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>> {
    let _guard = KDF_LOCK.lock().map_err(|_| VaultError::Crypto)?;
    let params =
        Params::new(MEMORY_KIB, ITERATIONS, LANES, Some(32)).map_err(|_| VaultError::Crypto)?;
    let count = params.block_count();
    let mut memory = Zeroizing::new(Vec::<Block>::new());
    memory
        .try_reserve_exact(count)
        .map_err(|_| VaultError::Capacity)?;
    memory.resize(count, Block::new());
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(&master.0, salt, &mut *key, &mut memory[..])
        .map_err(|_| VaultError::Crypto)?;
    Ok(key)
}
fn header(wire: &[u8]) -> Result<[u8; 16]> {
    if wire.len() < HEADER + 16 || wire.len() > MAX_WIRE || &wire[..8] != MAGIC {
        return Err(VaultError::InvalidFile);
    }
    let field = |offset| u32::from_le_bytes(wire[offset..offset + 4].try_into().unwrap());
    if field(8) != VERSION {
        return Err(VaultError::UnsupportedVersion);
    }
    if (field(12), field(16), field(20)) != (MEMORY_KIB, ITERATIONS, LANES) {
        return Err(VaultError::InvalidFile);
    }
    Ok(wire[24..40].try_into().unwrap())
}
fn seal(key: &[u8; 32], salt: &[u8; 16], entries: &[Entry]) -> Result<Vec<u8>> {
    let nonce: [u8; 12] = random()?;
    let mut wire = Vec::with_capacity(HEADER);
    wire.extend_from_slice(MAGIC);
    for field in [VERSION, MEMORY_KIB, ITERATIONS, LANES] {
        wire.extend_from_slice(&field.to_le_bytes());
    }
    wire.extend_from_slice(salt);
    wire.extend_from_slice(&nonce);
    let mut plain = encode(entries)?;
    let cipher = Aes256Gcm::new(key.into());
    let tag = cipher
        .encrypt_inout_detached(&Nonce::from(nonce), &wire, (&mut plain[..]).into())
        .map_err(|_| VaultError::Crypto)?;
    wire.extend_from_slice(&plain);
    wire.extend_from_slice(&tag);
    Ok(wire)
}
fn unseal(key: &[u8; 32], wire: &[u8]) -> Result<Vec<Entry>> {
    header(wire)?;
    let end = wire.len() - 16;
    let mut plain = Zeroizing::new(wire[HEADER..end].to_vec());
    let nonce = Nonce::from(<[u8; 12]>::try_from(&wire[40..HEADER]).unwrap());
    let tag = Tag::from(<[u8; 16]>::try_from(&wire[end..]).unwrap());
    Aes256Gcm::new(key.into())
        .decrypt_inout_detached(&nonce, &wire[..HEADER], (&mut plain[..]).into(), &tag)
        .map_err(|_| VaultError::AuthenticationFailed)?;
    decode(&plain)
}
// Fixed, bounded binary plaintext avoids serde allocating unzeroized copies of secrets.
fn encode(entries: &[Entry]) -> Result<Zeroizing<Vec<u8>>> {
    if entries.len() > MAX_ENTRIES {
        return Err(VaultError::Capacity);
    }
    let len = 2 + entries
        .iter()
        .map(|e| 16 + 8 + 1 + 2 + 2 + e.metadata.label.len() + e.value.0.len())
        .sum::<usize>();
    if len + HEADER + 16 > MAX_WIRE {
        return Err(VaultError::Capacity);
    }
    let mut out = Zeroizing::new(Vec::with_capacity(len)); // never reallocates plaintext
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for e in entries {
        let r = e.metadata.reference;
        out.extend_from_slice(&r.id);
        out.extend_from_slice(&r.revision.to_le_bytes());
        out.push(r.kind as u8);
        out.extend_from_slice(&(e.metadata.label.len() as u16).to_le_bytes());
        out.extend_from_slice(&(e.value.0.len() as u16).to_le_bytes());
        out.extend_from_slice(e.metadata.label.as_bytes());
        out.extend_from_slice(&e.value.0);
    }
    Ok(out)
}
fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n).ok_or(VaultError::InvalidFile)?;
    *input = tail;
    Ok(head)
}
fn decode(mut input: &[u8]) -> Result<Vec<Entry>> {
    let count = u16::from_le_bytes(take(&mut input, 2)?.try_into().unwrap()) as usize;
    if count > MAX_ENTRIES {
        return Err(VaultError::InvalidFile);
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(count);
    for _ in 0..count {
        let id = take(&mut input, 16)?.try_into().unwrap();
        let revision = u64::from_le_bytes(take(&mut input, 8)?.try_into().unwrap());
        let kind = SecretKind::parse(take(&mut input, 1)?[0])?;
        let label_len = u16::from_le_bytes(take(&mut input, 2)?.try_into().unwrap()) as usize;
        let value_len = u16::from_le_bytes(take(&mut input, 2)?.try_into().unwrap()) as usize;
        if revision == 0
            || label_len == 0
            || label_len > MAX_LABEL
            || value_len == 0
            || value_len > MAX_SECRET
            || entries.iter().any(|e| e.metadata.reference.id == id)
        {
            return Err(VaultError::InvalidFile);
        }
        let label = std::str::from_utf8(take(&mut input, label_len)?)
            .map_err(|_| VaultError::InvalidFile)?
            .to_owned();
        validate_label(&label).map_err(|_| VaultError::InvalidFile)?;
        let value = SecretValue(Zeroizing::new(take(&mut input, value_len)?.to_vec()));
        entries.push(Entry {
            metadata: SecretMetadata {
                reference: SecretRef { id, revision, kind },
                label,
            },
            value,
        });
    }
    if !input.is_empty() {
        return Err(VaultError::InvalidFile);
    }
    Ok(entries)
}

fn io_error(e: io::Error) -> VaultError {
    match e.kind() {
        io::ErrorKind::NotFound => VaultError::Missing,
        io::ErrorKind::AlreadyExists => VaultError::Exists,
        io::ErrorKind::WouldBlock => VaultError::Busy,
        _ => VaultError::Io,
    }
}
fn check_dir(dir: &Path) -> Result<()> {
    if !dir.is_absolute() {
        return Err(VaultError::InvalidInput);
    }
    crate::profiles::ordinary_path(dir, true).map_err(|_| VaultError::InvalidFile)?;
    let meta = dir.symlink_metadata().map_err(io_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o022 != 0 {
            return Err(VaultError::InvalidFile);
        }
    }
    if !meta.is_dir() {
        return Err(VaultError::InvalidFile);
    }
    Ok(())
}
fn check_regular(meta: &fs::Metadata) -> Result<()> {
    if !meta.is_file() {
        return Err(VaultError::InvalidFile);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
            return Err(VaultError::InvalidFile);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(VaultError::InvalidFile);
        }
    }
    Ok(())
}
fn open_regular(path: &Path, lock: bool) -> Result<File> {
    // Precheck for special files, then no-follow/nonblocking open and handle validation.
    match path.symlink_metadata() {
        Ok(meta) => check_regular(&meta)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound && lock => (),
        Err(e) => return Err(io_error(e)),
    }
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        let mut flags = OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        flags |= if lock {
            OFlags::RDWR | OFlags::CREATE
        } else {
            OFlags::RDONLY
        };
        File::from(open(path, flags, Mode::RUSR | Mode::WUSR).map_err(|e| io_error(e.into()))?)
    };
    #[cfg(windows)]
    let file = {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
            GetFileType,
        };
        let file = fs::OpenOptions::new()
            .read(true)
            .write(lock)
            .create(lock)
            .share_mode(if lock {
                FILE_SHARE_READ | FILE_SHARE_WRITE
            } else {
                FILE_SHARE_READ
            })
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map_err(io_error)?;
        // SAFETY: File owns the live handle for the call.
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
            return Err(VaultError::InvalidFile);
        }
        file
    };
    check_regular(&file.metadata().map_err(io_error)?)?;
    Ok(file)
}
pub(crate) struct VaultWriteGuard(File);
impl Drop for VaultWriteGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
fn writer_lock(dir: &Path) -> Result<VaultWriteGuard> {
    check_dir(dir)?;
    let lock = open_regular(&dir.join(LOCK), true)?;
    lock.try_lock().map_err(|_| VaultError::Busy)?;
    Ok(VaultWriteGuard(lock))
}
fn read_wire(dir: &Path) -> Result<Option<Vec<u8>>> {
    check_dir(dir)?;
    let file = match open_regular(&dir.join(FILE), false) {
        Ok(file) => file,
        Err(VaultError::Missing) => return Ok(None),
        Err(e) => return Err(e),
    };
    if file.metadata().map_err(io_error)?.len() > MAX_WIRE as u64 {
        return Err(VaultError::InvalidFile);
    }
    let mut bytes = Vec::new();
    file.take(MAX_WIRE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > MAX_WIRE {
        return Err(VaultError::InvalidFile);
    }
    Ok(Some(bytes))
}
fn persist(dir: &Path, wire: &[u8], first: bool) -> Result<()> {
    check_dir(dir)?;
    let dest = dir.join(FILE);
    // Caller holds writer_lock and compared the whole authenticated ciphertext.
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(io_error)?;
    temp.write_all(wire).map_err(io_error)?;
    temp.as_file().sync_all().map_err(io_error)?;
    #[cfg(test)]
    if FAIL_BEFORE_PERSIST.with(|flag| flag.replace(false)) {
        return Err(VaultError::Io);
    }
    if first {
        temp.persist_noclobber(dest)
            .map_err(|e| io_error(e.error))?;
    } else {
        temp.persist(dest).map_err(|e| io_error(e.error))?;
    }
    // Rename is the commit point. Best-effort directory sync: never report
    // rollback after a successful replacement merely because dir sync failed.
    #[cfg(unix)]
    {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn master(s: &str) -> MasterPassword {
        MasterPassword::new(Zeroizing::new(s.as_bytes().to_vec())).unwrap()
    }
    fn value(s: &str) -> SecretValue {
        SecretValue::new(Zeroizing::new(s.as_bytes().to_vec())).unwrap()
    }
    fn fixture() -> (tempfile::TempDir, Vault) {
        let dir = tempfile::tempdir().unwrap();
        // tempfile directory mode varies by platform and umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let v = Vault::at(dir.path().to_owned()).unwrap();
        (dir, v)
    }
    #[test]
    fn roundtrip_lock_reopen_reference_revision_and_no_plaintext() {
        let (dir, v) = fixture();
        assert!(!v.exists().unwrap());
        let old = v.create(master("master marker 17")).unwrap();
        let a = old
            .insert(
                SecretKind::SshPassword,
                "metadata marker".into(),
                value("secret marker 17"),
            )
            .unwrap();
        assert_eq!(old.read(a).unwrap().expose(), b"secret marker 17");
        let wire = fs::read(dir.path().join(FILE)).unwrap();
        for marker in [
            b"master marker 17".as_slice(),
            b"metadata marker",
            b"secret marker 17",
        ] {
            assert!(!wire.windows(marker.len()).any(|x| x == marker));
        }
        let b = old
            .replace(a, "new label".into(), value("rotated"))
            .unwrap();
        assert!(matches!(old.read(a), Err(VaultError::Stale)));
        assert_eq!(b.kind, SecretKind::SshPassword);
        assert_eq!(a.id, b.id);
        assert_eq!(b.revision, a.revision + 1);
        v.lock().unwrap();
        assert!(matches!(old.read(b), Err(VaultError::Revoked)));
        assert!(matches!(
            v.unlock(master("incorrect")),
            Err(VaultError::AuthenticationFailed)
        ));
        let lease = v.unlock(master("master marker 17")).unwrap();
        assert!(matches!(old.read(b), Err(VaultError::Revoked)));
        assert_eq!(lease.read(b).unwrap().expose(), b"rotated");
        assert_eq!(lease.list().unwrap().len(), 1);
        lease.remove(b).unwrap();
        assert!(matches!(lease.read(b), Err(VaultError::Stale)));
        let c = lease
            .insert(SecretKind::SshPassword, "new label".into(), value("fresh"))
            .unwrap();
        assert_ne!(c.id, b.id);
        drop(v);
        assert!(matches!(lease.read(c), Err(VaultError::Revoked)));
    }
    #[test]
    fn stale_writer_and_reader_never_overwrite_or_read_old_copy() {
        let (dir, a) = fixture();
        let x = a.create(master("master")).unwrap();
        let reference = x
            .insert(SecretKind::KeyPassphrase, "key".into(), value("old"))
            .unwrap();
        let b = Vault::at(dir.path().to_owned()).unwrap();
        let y = b.unlock(master("master")).unwrap();
        let reference2 = x.replace(reference, "key".into(), value("new")).unwrap();
        let before = fs::read(dir.path().join(FILE)).unwrap();
        assert!(matches!(
            y.insert(SecretKind::SshPassword, "other".into(), value("stale")),
            Err(VaultError::Stale)
        ));
        assert!(matches!(y.read(reference), Err(VaultError::Revoked)));
        assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
        assert_eq!(x.read(reference2).unwrap().expose(), b"new");
        assert!(matches!(
            b.create(master("overwrite")),
            Err(VaultError::Exists)
        ));
    }
    #[test]
    fn rekey_wrong_master_or_persist_error_preserve_file_then_success_revokes() {
        let (dir, v) = fixture();
        let lease = v.create(master("old")).unwrap();
        let r = lease
            .insert(SecretKind::ProxyPassword, "proxy".into(), value("pw"))
            .unwrap();
        let path = dir.path().join(FILE);
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            lease.rekey(master("wrong"), master("new")),
            Err(VaultError::AuthenticationFailed)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        FAIL_BEFORE_PERSIST.with(|flag| flag.set(true));
        assert!(matches!(
            lease.rekey(master("old"), master("new")),
            Err(VaultError::Io)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(lease.read(r).unwrap().expose(), b"pw");
        lease.rekey(master("old"), master("new")).unwrap();
        assert!(matches!(lease.read(r), Err(VaultError::Revoked)));
        assert_ne!(fs::read(&path).unwrap(), before);
        assert!(matches!(
            v.unlock(master("old")),
            Err(VaultError::AuthenticationFailed)
        ));
        let reopened = v.unlock(master("new")).unwrap();
        assert_eq!(reopened.read(r).unwrap().expose(), b"pw");
    }
    #[test]
    fn invalid_version_params_tamper_size_never_repair_or_replace() {
        let (dir, v) = fixture();
        let _ = v.create(master("master")).unwrap();
        v.lock().unwrap();
        let path = dir.path().join(FILE);
        let good = fs::read(&path).unwrap();
        for (index, byte, expected) in [
            (8, 2, VaultError::UnsupportedVersion),
            (12, 0xff, VaultError::InvalidFile),
            (16, 0xff, VaultError::InvalidFile),
            (20, 0xff, VaultError::InvalidFile),
            (40, good[40] ^ 1, VaultError::AuthenticationFailed),
            (
                good.len() - 1,
                good[good.len() - 1] ^ 1,
                VaultError::AuthenticationFailed,
            ),
        ] {
            let mut bad = good.clone();
            bad[index] = byte;
            fs::write(&path, &bad).unwrap();
            assert!(matches!(v.unlock(master("master")), Err(e) if e == expected));
            assert_eq!(fs::read(&path).unwrap(), bad);
            assert!(matches!(
                v.create(master("overwrite")),
                Err(VaultError::Exists)
            ));
        }
        let huge = vec![0; MAX_WIRE + 1];
        fs::write(&path, &huge).unwrap();
        assert!(matches!(
            v.unlock(master("master")),
            Err(VaultError::InvalidFile)
        ));
        assert_eq!(fs::read(&path).unwrap(), huge);
    }
    #[test]
    fn lock_contention_and_first_persist_never_clobber() {
        let (dir, v) = fixture();
        let guard = writer_lock(dir.path()).unwrap();
        assert!(matches!(v.create(master("master")), Err(VaultError::Busy)));
        drop(guard);
        let lease = v.create(master("master")).unwrap();
        let before = fs::read(dir.path().join(FILE)).unwrap();
        assert!(matches!(
            persist(dir.path(), b"other", true),
            Err(VaultError::Exists)
        ));
        assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), before);
        assert!(lease.list().unwrap().is_empty());
    }
    #[cfg(unix)]
    #[test]
    fn fifo_symlink_and_hardlink_are_refused_without_following() {
        use std::os::unix::fs::symlink;
        let (dir, v) = fixture();
        let path = dir.path().join(FILE);
        let other = dir.path().join("unrelated");
        fs::write(&other, b"unchanged").unwrap();
        symlink(&other, &path).unwrap();
        assert!(matches!(
            v.unlock(master("master")),
            Err(VaultError::InvalidFile)
        ));
        fs::remove_file(&path).unwrap();
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{CWD, FileType, Mode, mknodat};
            mknodat(CWD, &path, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
            assert!(matches!(
                v.unlock(master("master")),
                Err(VaultError::InvalidFile)
            ));
            fs::remove_file(&path).unwrap();
        }
        fs::hard_link(&other, &path).unwrap();
        assert!(matches!(
            v.unlock(master("master")),
            Err(VaultError::InvalidFile)
        ));
        assert_eq!(fs::read(other).unwrap(), b"unchanged");
        assert!(fs::symlink_metadata(path).unwrap().is_file());
    }
    #[test]
    fn concurrent_owners_admit_at_most_one_writer_from_same_revision() {
        use std::sync::Barrier;
        let (dir, a) = fixture();
        let ar = a.create(master("master")).unwrap();
        let b = Vault::at(dir.path().to_owned()).unwrap();
        let br = b.unlock(master("master")).unwrap();
        let barrier = Barrier::new(2);
        let (ra, rb) = std::thread::scope(|scope| {
            let x = scope.spawn(|| {
                barrier.wait();
                ar.insert(SecretKind::SshPassword, "writer a".into(), value("a"))
            });
            let y = scope.spawn(|| {
                barrier.wait();
                br.insert(SecretKind::SshPassword, "writer b".into(), value("b"))
            });
            (x.join().unwrap(), y.join().unwrap())
        });
        assert_ne!(ra.is_ok(), rb.is_ok());
        let (winner, loser, loser_result) = if ra.is_ok() {
            (&ar, &br, rb)
        } else {
            (&br, &ar, ra)
        };
        assert!(matches!(
            loser_result,
            Err(VaultError::Busy | VaultError::Stale)
        ));
        assert!(matches!(
            loser.list(),
            Err(VaultError::Stale | VaultError::Revoked)
        ));
        assert_eq!(winner.list().unwrap().len(), 1);
        let bytes = fs::read(dir.path().join(FILE)).unwrap();
        assert!(matches!(
            loser.insert(SecretKind::SshPassword, "late".into(), value("late")),
            Err(VaultError::Revoked)
        ));
        assert_eq!(fs::read(dir.path().join(FILE)).unwrap(), bytes);
    }
    #[test]
    fn admission_bounds_and_invalid_secret_kind_or_revision() {
        assert!(matches!(
            MasterPassword::new(Zeroizing::new(vec![0; MAX_MASTER + 1])),
            Err(VaultError::InvalidInput)
        ));
        assert!(matches!(
            SecretValue::new(Zeroizing::new(vec![0; MAX_SECRET + 1])),
            Err(VaultError::InvalidInput)
        ));
        assert_eq!(validate_label("bad\n"), Err(VaultError::InvalidInput));
        let entry = Entry {
            metadata: SecretMetadata {
                reference: SecretRef {
                    id: [1; 16],
                    revision: 1,
                    kind: SecretKind::SshPassword,
                },
                label: "label".into(),
            },
            value: value("secret"),
        };
        let mut plain = encode(&[entry]).unwrap();
        plain[2 + 16 + 8] = 255;
        assert!(matches!(decode(&plain), Err(VaultError::InvalidFile)));
        plain[2 + 16 + 8] = 1;
        plain[2 + 16] = 0;
        assert!(matches!(decode(&plain), Err(VaultError::InvalidFile)));
    }
    #[test]
    fn malformed_inner_document_rejected() {
        assert!(matches!(decode(&[1, 0]), Err(VaultError::InvalidFile)));
        assert!(matches!(decode(&[0, 0, 1]), Err(VaultError::InvalidFile)));
        assert!(matches!(decode(&[255, 255]), Err(VaultError::InvalidFile)));
    }
}
#[cfg(test)]
thread_local! {
    static FAIL_BEFORE_PERSIST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
