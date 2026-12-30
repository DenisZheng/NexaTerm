# Native encrypted portable metadata (V1)

This independent, native-only envelope protects the allowlisted portable metadata
DTO. It is not native Vault's format, Tauri's WebDAV/secrets protocol, a generic
secret backup, or an import authorization. It does not read a selected file, save
anything to disk, access real credentials or connect to WebDAV. The separate
local core still owns the user review, independently confirmed host pin / local
authentication decisions and exact target catalog CAS.

## Interface

- Create a confirmed `PortableDocument` via the local export review. Supply a
  separate move-only `BackupPassword` and consume both with
  `SealedPortableMetadata::seal`. Use a strong unique passphrase; an offline
  attacker can attempt guesses if they obtain the envelope. No password recovery,
  OS credential, SSH password, Vault fallback, caching, or auto-publish.
- `UntrustedPortableEnvelope::from_untrusted_bytes` accepts only bounded
  structurally valid ciphertext. This distinct type cannot be passed as a
  freshly sealed publication object. Structural validation is **not** authentication. `unlock` consumes the
  ciphertext and an independent password, authenticates the whole envelope,
  then parses the strict portable DTO. Only a separate, explicit import review
  can change a catalog. Never automatically apply an unlocked document.
- Entire envelope at most 4 MiB, including overhead. It contains private
  infrastructure metadata encrypted rather than raw host/user/label/path text.
  Metadata size and format parameters are public; ciphertext leakage still
  enables offline password guessing. No private keys, credentials, identity
  paths, Vault refs, or unreviewed settings are added by this envelope.
  Remote publication uses the separate
  [typed encrypted namespace adapter](NATIVE-WEBDAV-ENCRYPTED-PROFILE-BACKUP.md),
  not opaque-nonsecret publication. Actual user-selected upload UI is separate.

## Binary wire layout (V1)

| Offset | Size | Contents |
|---:|---:|---|
| 0 | 8 | ASCII `NXPMETA\0` (NUL terminator) |
| 8 | 4 | version = 1, little-endian u32 |
| 12 | 4 | Argon2id memory KiB = 19456, little-endian u32 |
| 16 | 4 | iterations = 2, little-endian u32 |
| 20 | 4 | lanes = 1, little-endian u32 |
| 24 | 4 | plaintext/ciphertext length, little-endian u32 |
| 28 | 16 | fresh SysRng salt |
| 44 | 12 | fresh SysRng nonce |
| 56 | declared length | AES-256-GCM ciphertext of portable metadata JSON |
| following | 16 | GCM authentication tag |

Argon2id v0x13 derives 256 bits from the one-operation password and salt using
the fixed public context `NexaTerm portable metadata encryption v1` as the
Argon2 secret input for domain separation from the native Vault (not a pepper).
No password-dependent or untrusted KDF settings. Entire fixed header is AEAD
associated data. Check magic/version/length/size/exact KDF parameters before any
KDF, allocation of plaintext, or JSON parse. Authentication happens before any
decrypted JSON deserialization. No error includes input, path, password or
decrypted bytes.

Use the already locked RustCrypto AES-GCM/Argon2id and SysRng implementations.
Maximum KDF allocation is 19 MiB and operations in this module serialize this
allocation. The native Vault has its own bounded lock. Password, derived key,
Argon2 blocks, fixed-size/no-reallocation encoded byte buffer and decoded
temporary byte buffer are zeroizing. Owned portable DTO strings are wiped
on drop; this is best-effort cleanup, not a guarantee against process memory
inspection, allocator/serde temporary copies, OS swaps or crash dumps. UI
must separately handle password ownership and cleanup; no UI implementation here.

Synthetic tests cover authenticated roundtrip, wrong password, salt/nonce/body/
tag tampering, header version/parameter/length/truncation/oversize rejection, new
salt/nonce per operation, no plaintext marker in wire, authenticated invalid
metadata and bounded serializer behavior. No new cryptography crate versions,
network, real files, GUI, or platform acceptance.
