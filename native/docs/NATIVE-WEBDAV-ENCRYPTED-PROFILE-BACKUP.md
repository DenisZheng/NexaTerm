# Native WebDAV encrypted portable profile metadata backup — V1

See the independent [native WebDAV backup UI](NATIVE-WEBDAV-ENCRYPTED-BACKUP-UI.md) for explicit user operations built on this typed core.

> **V1 native product remote publication is disabled.** Owned loopback Apache
> 2.4.72 with mod_dav/mod_dav_fs accepted two overlapping PUTs with the same
> old strong If-Match ETag (both 204) and overwrote the first commit. Two
> overlapping create-only PUTs also both returned 201. A separate real fixture
> showed that a PUT admitted under an expired LOCK lease could overwrite a
> later successful PUT while the newer lease was held (both 204). Conditional
> HTTP responses and a LOCK token are therefore insufficient evidence of
> atomic CAS. Publication below is retained core/synthetic-test behavior only.
> Read-only remote restore and local encrypted-file export remain available;
> no change to Tauri or generic transport behavior is implied.

This typed adapter shares the existing immutable object and conditional manifest
publication implementation with native opaque sync. It is not Tauri protocol
2/3, the opaque `nexaterm-native-sync` format, a Vault/secret backup, or a
general-purpose encrypted file transfer. It does not read real local data,
credentials, key files, select a folder, automatically connect/apply/replicate
a catalog, or implement a GUI. Actual remote service/platform acceptance remains
separate. The production transport permits HTTPS and the existing explicitly
allowed numeric loopback HTTP development fixtures, no proxy/redirect/retry.

## Namespace and wire

The user supplies a reviewed canonical WebDAV endpoint, ASCII collection ID
(1–64 bytes, lower-case alphanumeric / '-' / '_'), and explicit anonymous or
Basic account mode. Pre-provisioned paths on that endpoint:

- `nexaterm-native-profile-backup/v1/<collection>/manifest.json`
- `nexaterm-native-profile-backup/v1/<collection>/objects/<snapshot_id>.blob`

No automatic directory creation/discovery, DELETE, garbage collection or retries.
Same bounded path/segment and HTTP request preparation as native WebDAV transport.
This namespace is disjoint from opaque `nexaterm-native-sync/v1/...`.
Manifest uses the shared strict JSON fields, <=16 KiB:

```json
{
  "format": "nexaterm-native-profile-backup",
  "protocol_version": 1,
  "snapshot_id": "<32 lowercase hex characters of the 128-bit ID>",
  "payload": {
    "kind": "encrypted-portable-metadata",
    "version": 1,
    "bytes": "<actual envelope byte count as integer>",
    "sha256": "<exact SHA-256 lowercase 64 hex>"
  }
}
```

This is a schematic, not a valid instance. The actual manifest contains no
plaintext infrastructure metadata, username, password, native profile or Vault
ID, arbitrary URL or path. The body is a fresh
[native encrypted portable metadata envelope](NATIVE-PORTABLE-METADATA-ENCRYPTION.md)
bounded to 4 MiB including header/tag. Strict format/version/kind mismatch,
unknown manifest fields, malformed ID/hash/length, or weak/missing ETag fail
closed. Object path derives only from validated snapshot ID. The private
domain is fixed by the typed scope, not any remote field or caller's raw string.

## Core operations (publication is historical/core-only)

1. After local export selection, review and exact V6 CAS source confirmation,
   create the encrypted DTO with a distinct move-only user backup password.
   `SealedPortableMetadata` cannot be constructed from arbitrary bytes or a
   downloaded envelope. It is not a credential backup; do not copy SSH/API
   passwords, private keys, absolute identity paths, or local Vault references.
2. `profile_backup::BackupScope::anonymous/basic` and `authorize` create a
   distinct reviewed scope and independent one-request credentials. The service
   password is supplied per request and is separate from the encryption
   password. Even matching textual endpoint/account/collection does not make
   two independently constructed scopes interchangeable.
3. `profile_backup::observe` returns `BackupObservation` after manifest 404
   (first publish) or complete 200 with exact strong ETag and validated manifest.
   Use the observation to create `BackupPublishPlan::prepare(observed, sealed)`
   only with fresh `SealedPortableMetadata`. The caller can review the object,
   manifest targets, prior ETag, byte count and hash. The opaque payload and
   observation types are not accepted by this typed constructor.
4. `profile_backup::publish` checks all three credentials against the exact
   scope before any socket. Create-only PUT the immutable object (201), GET its
   full contents and check exact size/hash, then conditional manifest PUT. If
   missing, create-only (201); otherwise exact observed strong If-Match
   (200/204). A lost reply can mean the operation happened; 412 or readback
   failure stops, does not retry or delete. No overwrite/lost-update guarantee
   is established for arbitrary servers by these status checks. Explicit observation resolves
   uncertain receipt; old published objects remain.
5. `profile_backup::download` consumes a reviewed observation and one exact
   scope credential. It must GET the bounded immutable object and verify exact
   size/hash before checking envelope structure. Returns only an
   `UntrustedPortableEnvelope` (no raw metadata). Caller must explicitly
   unlock with the separate user backup password. AEAD authentication precedes
   strict DTO parse; a valid transport hash alone cannot authenticate the
   ciphertext if a malicious server replaces both object and manifest.
6. Successful decryption yields a validated but not automatically trusted
   metadata document. The separate local portable import review, independently
   confirmed SSH host-key pins, explicit target local auth/key selection and
   whole-target-catalog revision/CAS remain mandatory. No code in this network
   adapter can import, connect or modify a local profile.

Opaque public API and wire remain unchanged. The shared engine selects domain
internally; its opaque publish constructor refuses an encrypted-domain
observation. A `BackupScope` never exposes the internal `SyncScope`; no
public constructor accepts an arbitrary kind or raw backup payload.
Compile-fail doctests cover rejection of both `NonSecretPayload` and
`UntrustedPortableEnvelope` in the typed publish constructor.

## Acceptance boundaries

Synthetic loopback TCP fixtures exercise real network calls and actual
encryption: disjoint namespace/format/kind/version/path rejection, weak ETag,
first publish/readback/hash/CAS and explicit password unlock, no plaintext
marker in stored object/manifest, two writers with one 412 and old immutable
object unchanged, exact account/scope admission before writes, corrupted
readback, unknown commit receipt resolved by explicit observation, object
tamper rejected by hash or (if server updates manifest) AEAD, invalid envelope
with matching hash rejected before unlock. No real remote address, secret, or
user catalog. Existing opaque and transport fixtures remain required.
A hostile service can deny access, replay prior authenticated snapshots, or
observe ciphertext sizes/timing; this is not global rollback prevention or
proof of server-side CAS correctness. No automatic synchronization, encrypted
credential sync, Tauri compatibility or user-visible feature parity is claimed.
