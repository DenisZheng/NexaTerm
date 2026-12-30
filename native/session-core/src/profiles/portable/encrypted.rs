//! Native-only encrypted portable metadata. This module does not read any
//! file, Vault, credentials or key material, make a network request or import
//! a profile. Authentication precedes parsing; import remains separately reviewed.
use super::{MAX_BYTES, PortableDocument};
use aes_gcm::{
    Aes256Gcm, Nonce, Tag,
    aead::{AeadInOut, KeyInit},
};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use rand::{TryRng, rngs::SysRng};
use std::{fmt, sync::Mutex};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"NXPMETA\0";
const VERSION: u32 = 1;
const MEMORY_KIB: u32 = 19 * 1024;
const ITERATIONS: u32 = 2;
const LANES: u32 = 1;
// A public, fixed Argon2 context (not a secret pepper). This is a different key
// domain from the native Vault even if password and salt happen to coincide.
const DOMAIN: &[u8] = b"NexaTerm portable metadata encryption v1";
const HEADER: usize = 8 + 5 * 4 + 16 + 12;
const TAG: usize = 16;
pub const MAX_BUNDLE_BYTES: usize = MAX_BYTES;
const MAX_PLAINTEXT: usize = MAX_BUNDLE_BYTES - HEADER - TAG;
const MAX_PASSWORD: usize = 4096;
static KDF_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BundleError {
    InvalidPassword,
    InvalidBundle,
    UnsupportedVersion,
    Limit,
    AuthenticationFailed,
    InvalidMetadata,
    Crypto,
}
impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Native portable bundle: {self:?}")
    }
}
impl std::error::Error for BundleError {}
type Result<T> = std::result::Result<T, BundleError>;

/// A separate one-operation user-provided backup password. No Clone/Debug,
/// public plaintext getter, Vault fallback, or persistent storage.
pub struct BackupPassword(Zeroizing<Vec<u8>>);
impl BackupPassword {
    pub fn from_string(value: String) -> Result<Self> {
        Self::new(Zeroizing::new(value.into_bytes()))
    }
    pub fn new(value: Zeroizing<Vec<u8>>) -> Result<Self> {
        if value.is_empty() || value.len() > MAX_PASSWORD {
            return Err(BundleError::InvalidPassword);
        }
        Ok(Self(value))
    }
}

/// Ciphertext freshly sealed from the validated portable DTO by this module.
/// A structural read from arbitrary bytes cannot construct this type; this
/// keeps future publication APIs separate from downloaded/untrusted envelopes.
pub struct SealedPortableMetadata(Vec<u8>);
impl SealedPortableMetadata {
    pub fn seal(document: PortableDocument, password: BackupPassword) -> Result<Self> {
        let mut plaintext = document
            .encode_bounded(MAX_PLAINTEXT)
            .map_err(|e| match e {
                super::PortableError::Limit => BundleError::Limit,
                _ => BundleError::InvalidMetadata,
            })?
            .0;
        let salt = random::<16>()?;
        let nonce = random::<12>()?;
        let header = make_header(plaintext.len(), salt, nonce)?;
        let key = derive(password, &salt)?;
        let cipher = Aes256Gcm::new((&*key).into());
        let tag = cipher
            .encrypt_inout_detached(
                &Nonce::from(nonce),
                &header,
                plaintext.as_mut_slice().into(),
            )
            .map_err(|_| BundleError::Crypto)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(HEADER + plaintext.len() + TAG)
            .map_err(|_| BundleError::Limit)?;
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&plaintext);
        bytes.extend_from_slice(&tag);
        Ok(Self(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn unlock(self, password: BackupPassword) -> Result<PortableDocument> {
        unlock(&self.0, password)
    }
}
/// External bytes with a structurally valid header only. Authentication is
/// required before parsing the DTO; never pass this type as a freshly sealed
/// publication payload or automatically apply its contents.
pub struct UntrustedPortableEnvelope(Vec<u8>);
impl UntrustedPortableEnvelope {
    pub fn from_untrusted_bytes(bytes: &[u8]) -> Result<Self> {
        inspect(bytes)?;
        let mut wire = Vec::new();
        wire.try_reserve_exact(bytes.len())
            .map_err(|_| BundleError::Limit)?;
        wire.extend_from_slice(bytes);
        Ok(Self(wire))
    }
    /// A successful result is the ordinary validated portable DTO. Explicit
    /// review, pin/auth decisions, exact catalog CAS are still required.
    pub fn unlock(self, password: BackupPassword) -> Result<PortableDocument> {
        unlock(&self.0, password)
    }
}
fn unlock(wire: &[u8], password: BackupPassword) -> Result<PortableDocument> {
    let (salt, nonce) = inspect(wire)?;
    let end = wire.len() - TAG;
    let mut plaintext = Zeroizing::new(Vec::new());
    plaintext
        .try_reserve_exact(end - HEADER)
        .map_err(|_| BundleError::Limit)?;
    plaintext.extend_from_slice(&wire[HEADER..end]);
    let key = derive(password, &salt)?;
    let tag = Tag::from(<[u8; TAG]>::try_from(&wire[end..]).unwrap());
    Aes256Gcm::new((&*key).into())
        .decrypt_inout_detached(
            &Nonce::from(nonce),
            &wire[..HEADER],
            plaintext.as_mut_slice().into(),
            &tag,
        )
        .map_err(|_| BundleError::AuthenticationFailed)?;
    PortableDocument::parse_untrusted_metadata(&plaintext).map_err(|_| BundleError::InvalidMetadata)
}
fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| BundleError::Crypto)?;
    Ok(bytes)
}
fn derive(password: BackupPassword, salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>> {
    // Fixed per-bundle resource use, serialized so parallel calls cannot
    // multiply this module's KDF memory. No input-controlled parameters.
    let _guard = KDF_LOCK.lock().map_err(|_| BundleError::Crypto)?;
    let params =
        Params::new(MEMORY_KIB, ITERATIONS, LANES, Some(32)).map_err(|_| BundleError::Crypto)?;
    let count = params.block_count();
    let mut memory = Zeroizing::new(Vec::<Block>::new());
    memory
        .try_reserve_exact(count)
        .map_err(|_| BundleError::Limit)?;
    memory.resize(count, Block::new());
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new_with_secret(DOMAIN, Algorithm::Argon2id, Version::V0x13, params)
        .map_err(|_| BundleError::Crypto)?
        .hash_password_into_with_memory(&password.0, salt, &mut *key, &mut memory[..])
        .map_err(|_| BundleError::Crypto)?;
    Ok(key)
}
fn make_header(len: usize, salt: [u8; 16], nonce: [u8; 12]) -> Result<[u8; HEADER]> {
    if len == 0 || len > MAX_PLAINTEXT {
        return Err(BundleError::Limit);
    }
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(MAGIC);
    for (part, field) in header[8..28]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([VERSION, MEMORY_KIB, ITERATIONS, LANES, len as u32])
    {
        part.copy_from_slice(&field.to_le_bytes());
    }
    header[28..44].copy_from_slice(&salt);
    header[44..56].copy_from_slice(&nonce);
    Ok(header)
}
fn inspect(bytes: &[u8]) -> Result<([u8; 16], [u8; 12])> {
    if bytes.len() > MAX_BUNDLE_BYTES {
        return Err(BundleError::Limit);
    }
    if bytes.len() <= HEADER + TAG || &bytes[..8] != MAGIC {
        return Err(BundleError::InvalidBundle);
    }
    let field = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    if field(8) != VERSION {
        return Err(BundleError::UnsupportedVersion);
    }
    if (field(12), field(16), field(20)) != (MEMORY_KIB, ITERATIONS, LANES) {
        return Err(BundleError::InvalidBundle);
    }
    let len = field(24) as usize;
    if len == 0 || len > MAX_PLAINTEXT || len != bytes.len() - HEADER - TAG {
        return Err(BundleError::InvalidBundle);
    }
    Ok((
        bytes[28..44].try_into().unwrap(),
        bytes[44..HEADER].try_into().unwrap(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::portable::AuthHint;

    const PASSWORD: &str = "synthetic portable backup passphrase 123!";
    const FIXTURE: &[u8] = br##"{"format":"nexaterm-native-portable-metadata","version":1,"capture":"0123456789abcdef0123456789abcdef","source_revision":2,"rows":[{"row":1,"label":"SYNTHETIC-METADATA-MARKER","address":"private-test.example:22","user":"test-account","host_key":"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","auth":"prompt_password","route":"direct","group":1,"favorite":true,"remote_initial_dir":"/synthetic/remote"}],"groups":[{"group":1,"parent":null,"name":"synthetic-group","color":"#123456"}],"preferences":{"theme":null,"recent_limit":null}}"##;
    fn password() -> BackupPassword {
        BackupPassword::from_string(PASSWORD.to_owned()).unwrap()
    }
    fn fixture() -> PortableDocument {
        PortableDocument::parse_untrusted_metadata(FIXTURE).unwrap()
    }
    fn seal() -> SealedPortableMetadata {
        SealedPortableMetadata::seal(fixture(), password()).unwrap()
    }
    fn open(bytes: &[u8], pass: BackupPassword) -> Result<PortableDocument> {
        UntrustedPortableEnvelope::from_untrusted_bytes(bytes)?.unlock(pass)
    }
    fn err<T>(result: Result<T>, error: BundleError) {
        assert_eq!(result.err(), Some(error));
    }

    #[test]
    fn portable_bundle_roundtrip_hides_metadata_and_returns_review_only() {
        let encrypted = seal();
        let bytes = encrypted.as_bytes();
        assert_eq!(&bytes[..8], MAGIC);
        assert!(bytes.len() <= MAX_BUNDLE_BYTES);
        for marker in [
            &b"SYNTHETIC-METADATA-MARKER"[..],
            b"private-test.example",
            b"test-account",
            b"synthetic-group",
            b"/synthetic/remote",
            b"prompt_password",
            PASSWORD.as_bytes(),
        ] {
            assert!(!bytes.windows(marker.len()).any(|w| w == marker));
        }
        let opened = open(bytes, password()).unwrap();
        let expected = fixture();
        assert!(opened.rows() == expected.rows());
        assert!(opened.groups() == expected.groups());
        assert_eq!(opened.source_revision(), 2);
        assert_eq!(opened.rows()[0].auth, AuthHint::PromptPassword);
        assert_eq!(opened.capture(), expected.capture());
    }

    #[test]
    fn portable_bundle_password_and_authenticated_tampering() {
        let encrypted = seal();
        let bytes = encrypted.as_bytes();
        err(
            open(
                bytes,
                BackupPassword::from_string("incorrect synthetic password".into()).unwrap(),
            ),
            BundleError::AuthenticationFailed,
        );
        // Salt and nonce are exact header AAD/key inputs; body/tag tampering
        // with valid structural header must fail authentication.
        for idx in [28, 44, HEADER, bytes.len() - 1] {
            let mut changed = bytes.to_vec();
            changed[idx] ^= 1;
            assert!(inspect(&changed).is_ok());
            err(
                open(&changed, password()),
                BundleError::AuthenticationFailed,
            );
        }
    }

    #[test]
    fn portable_bundle_length_and_body_are_jointly_authenticated() {
        let encrypted = seal();
        let bytes = encrypted.as_bytes();
        let len = bytes.len() - HEADER - TAG;
        let mut changed = bytes.to_vec();
        changed[24..28].copy_from_slice(&((len - 1) as u32).to_le_bytes());
        changed.remove(HEADER);
        assert!(inspect(&changed).is_ok());
        err(
            open(&changed, password()),
            BundleError::AuthenticationFailed,
        );
    }

    #[test]
    fn portable_bundle_domain_separation_matches_no_vault_key() {
        // Same password, same salt and identical Argon2 params as native vault,
        // but the fixed public domain input yields an independent key.
        let salt = [42; 16];
        let portable = derive(password(), &salt).unwrap();
        let params = Params::new(MEMORY_KIB, ITERATIONS, LANES, Some(32)).unwrap();
        let mut memory = Zeroizing::new(vec![Block::new(); params.block_count()]);
        let mut vault_domain_key = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into_with_memory(
                &password().0,
                &salt,
                &mut *vault_domain_key,
                &mut memory[..],
            )
            .unwrap();
        assert!(*portable != *vault_domain_key);
    }

    #[test]
    fn portable_bundle_structural_rejection_before_expensive_kdf() {
        // Synthetic structurally valid (not authenticated) wire. No KDF
        // necessary for any of these checks.
        let header = make_header(3, [0; 16], [0; 12]).unwrap();
        let mut wire = header.to_vec();
        wire.extend_from_slice(&[0; 3 + TAG]);
        assert!(UntrustedPortableEnvelope::from_untrusted_bytes(&wire).is_ok());
        for bad in 0..=HEADER {
            err(
                UntrustedPortableEnvelope::from_untrusted_bytes(&wire[..bad]),
                BundleError::InvalidBundle,
            );
        }
        let mut version = wire.clone();
        version[8..12].copy_from_slice(&2u32.to_le_bytes());
        err(
            UntrustedPortableEnvelope::from_untrusted_bytes(&version),
            BundleError::UnsupportedVersion,
        );
        for off in [12, 16, 20, 24] {
            let mut changed = wire.clone();
            changed[off..off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            err(
                UntrustedPortableEnvelope::from_untrusted_bytes(&changed),
                BundleError::InvalidBundle,
            );
        }
        let mut invalid = wire.clone();
        invalid[0] ^= 1;
        err(
            UntrustedPortableEnvelope::from_untrusted_bytes(&invalid),
            BundleError::InvalidBundle,
        );
        let mut extra = wire.clone();
        extra.push(0);
        err(
            UntrustedPortableEnvelope::from_untrusted_bytes(&extra),
            BundleError::InvalidBundle,
        );
        err(
            UntrustedPortableEnvelope::from_untrusted_bytes(&wire[..wire.len() - 1]),
            BundleError::InvalidBundle,
        );
        err(
            UntrustedPortableEnvelope::from_untrusted_bytes(&vec![0; MAX_BUNDLE_BYTES + 1]),
            BundleError::Limit,
        );
        err(
            make_header(MAX_PLAINTEXT + 1, [0; 16], [0; 12]),
            BundleError::Limit,
        );
        err(
            BackupPassword::new(Zeroizing::new(vec![])),
            BundleError::InvalidPassword,
        );
        err(
            BackupPassword::new(Zeroizing::new(vec![0; MAX_PASSWORD + 1])),
            BundleError::InvalidPassword,
        );
        let mut max_wire = vec![0; MAX_BUNDLE_BYTES];
        max_wire[..HEADER].copy_from_slice(&make_header(MAX_PLAINTEXT, [0; 16], [0; 12]).unwrap());
        assert!(inspect(&max_wire).is_ok());
        drop(max_wire);
        assert_eq!(MAX_PLAINTEXT + HEADER + TAG, MAX_BUNDLE_BYTES);
        assert_eq!(
            Params::new(MEMORY_KIB, ITERATIONS, LANES, Some(32))
                .unwrap()
                .block_count()
                * 1024,
            19 * 1024 * 1024
        );
    }

    #[test]
    fn portable_bundle_random_salt_nonce_each_operation() {
        let a = seal();
        let b = seal();
        assert_ne!(&a.as_bytes()[28..44], &b.as_bytes()[28..44]);
        assert_ne!(&a.as_bytes()[44..56], &b.as_bytes()[44..56]);
        assert_ne!(a.as_bytes(), b.as_bytes());
        assert!(a.unlock(password()).is_ok());
        assert!(b.unlock(password()).is_ok());
    }

    #[test]
    fn portable_bundle_authenticated_invalid_metadata_still_not_importable() {
        // Test-only construction of a valid envelope with authenticated but
        // invalid DTO; public seal accepts only a validated PortableDocument.
        let mut plaintext = Zeroizing::new(br#"{"password":"synthetic-invalid-field"}"#.to_vec());
        let salt = [42; 16];
        let nonce = [77; 12];
        let header = make_header(plaintext.len(), salt, nonce).unwrap();
        let key = derive(password(), &salt).unwrap();
        let tag = Aes256Gcm::new((&*key).into())
            .encrypt_inout_detached(
                &Nonce::from(nonce),
                &header,
                plaintext.as_mut_slice().into(),
            )
            .unwrap();
        let mut wire = header.to_vec();
        wire.extend_from_slice(&plaintext);
        wire.extend_from_slice(&tag);
        err(open(&wire, password()), BundleError::InvalidMetadata);
        // Tampered ciphertext is rejected at authentication, rather than JSON.
        wire[HEADER] ^= 1;
        err(open(&wire, password()), BundleError::AuthenticationFailed);
    }

    #[test]
    fn portable_bundle_bounded_serializer_refuses_insufficient_budget() {
        assert!(matches!(
            fixture().encode_bounded(16),
            Err(super::super::PortableError::Limit)
        ));
        let plaintext = fixture().encode_bounded(4096).unwrap();
        assert!(plaintext.as_bytes().len() < 4096);
        assert!(PortableDocument::parse_untrusted_metadata(plaintext.as_bytes()).is_ok());
    }
}
