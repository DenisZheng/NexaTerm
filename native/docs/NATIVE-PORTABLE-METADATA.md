# Native portable connection metadata (local core, V1/V2)

This module is a separate allowlisted, versioned review format, not a Tauri sync
payload or a copy of the native catalog. It has no UI, file picker, network
adapter, auto-sync, application launch, or key/credential migration.

## Intended workflow

1. From an explicitly chosen native profile store, call
   `review_portable_export` with selected stable profile/group IDs and explicit
   flags for catalog preferences and remote initial directories.
2. Display those rows/groups/preferences for review. Call
   `confirm_portable_export` on the same store. The whole catalog and its
   monotonic V6 revision must still match the originally reviewed view, including
   a re-read under the normal writer lock; edits and edit/revert (ABA) invalidate
   the review. An existing V5 store first requires a separate explicit
   **portable metadata** upgrade; this also applies to key-only, routed, or
   persisted empty V5 catalogs. The separate V5→V6 Vault-binding review still
   requires an eligible direct password profile. The portable review changes
   no credentials or references. Preserve a quiescent pre-upgrade V5 file if
   old-reader rollback is needed; the V6 catalog is incompatible with the old
   V5 reader, and the preserved snapshot cannot include subsequent edits.
   Cancellation before confirmation leaves the catalog unchanged. Confirming
   the exact upgrade only changes local schema and revision; it never resumes
   a picker, export/import, or remote operation. Begin a fresh review afterward.
   A genuinely missing import target still creates V5 when separately approved.
3. The confirmed read-only document may be sealed using the independent
   [authenticated-encryption envelope](NATIVE-PORTABLE-METADATA-ENCRYPTION.md).
   The lower-level `encode_for_sealing` produces a move-only,
   zeroizing, bounded plaintext buffer. Host/user/label/pin/group/directory are
   private infrastructure metadata. Do **not** put this plaintext into
   `opaque-nonsecret` WebDAV objects, logs, plaintext backups, or telemetry.
   No remote/file adapter is provided here. Arbitrary text entered by users may itself
   be sensitive; the allowlist does not certify redaction.
4. `parse_untrusted_metadata` validates schema/format/version/limits/canonical
   addresses and SHA256 pins/group topology. It proves neither origin nor trust.
   The encrypted envelope verifies authenticated encryption first; its decoded
   DTO still requires review.
5. `review_portable_import` binds the document to the chosen target store and
   exact full catalog/revision. Each row displays name/target/pin conflicts,
   blocked route/credential modes and local key selection requirements.
6. `prepare` requires explicit reviewed row decisions, unique new names,
   independent exact host pin confirmation, local private-key selection (if
   needed), and explicit duplicate-target approval. It never writes.
   `apply_portable_import` performs a single normal catalog CAS, not a sequence
   of per-row writes. Stale review, validation or write error produces no
   successful receipt.

## Portable schema and conflicts

Format string: `nexaterm-native-portable-metadata`, version 1 or 2. Strict DTO,
document-local ordinal row/group aliases, independent capture nonce and source
revision. The format has no native profile/group/catalog IDs, timestamps,
recents, identity paths, Vault references, passwords, API keys, jump IDs, proxy
endpoint/credentials, commands/history or secret file contents. Labels,
canonical SSH address and account, SHA256 host pin, optional remote absolute
initial directory, supported auth/route hints, group name/color/parent,
favorite flag, theme/recent-limit preference are allowable. Unknown fields and
malformed groups fail closed. Explicit source selections include ancestor
groups. Limits include native catalog byte ceiling, 10,000 rows, 1,024 groups,
32 hierarchy levels, bounded text/fields and no control/bidi override characters.

Metadata V2 is emitted only if the explicit selection includes at least one
saved advanced direct SSH policy. V1 rows retain the exact old field allowlist,
including absence of `advanced`; V1 explicitly refuses a present advanced
field (even null). A V1 compatibility export request refuses selected advanced
rows as a typed error, without stripping them. V2 optional row `advanced`
must be a complete validated object: connect_timeout_ms, auth_timeout_ms,
keepalive_interval_ms and terminal_encoding. Ranges and canonical supported
labels are the native AdvancedOptions constructor/strict serde contract.
Explicit null, unknown/invalid fields, ISO-2022-JP, V2 with no advanced rows,
and advanced policy with proxy, jump or Vault-bound route/auth are refused.
The metadata version is independent from the unchanged authenticated
envelope and WebDAV backup manifest/namespace versions. Local and WebDAV
flows share the same immutable portable DTO and existing encryption.
Export review, import list and each import row decision show all four exact
values; import preserves the typed object, does not read a key or connect.
Same address/user with different advanced policy (including presence vs
absence) is a blocked conflict on source or target, never an exact match or
ordinary downgrade. Same policy/name/pin exact match remains blocked as an
existing row; a distinct label/same policy still needs explicit duplicate
approval. Existing native row and local identity are not overwritten.

Vault-bound and routed source rows are visible but cannot be applied; target
matches protected by Vault, proxy, or jump are blocked. Direct prompt-password
rows remain prompt-only; private-key rows require a newly chosen local path and
do not read/decrypt the key. No route fallback. Same-host conflicting pins
(including source-internal conflicts) block; same-target nonexact ordinary
profiles need explicit duplicate consent and a distinct label; exact duplicates
are blocked. Existing rows, bindings, favorites, recents and groups are never
overwritten. IDs are newly allocated on the destination. The user may choose
ungrouped rows, a separately named new root containing the reviewed group tree,
or restore the tree into a verified empty destination. No name-based automatic
group merge. Optional theme only when absent, recent limit only when empty
target still has its default value; other preferences are not imported.

A missing target is a separate explicit new-catalog operation, uses no-clobber
first creation under the writer lock and remains V5. Existing V5 files require
explicit revision-bearing V6 upgrade; fresh V5 restore must likewise explicitly
upgrade before subsequent portable export/import. Persisted V6 writes use the
existing complete catalog CAS; successful import increments revision once.
No claim of multi-file transactional display settings, encrypted secret sync,
Tauri interoperability, remote publication, or true-device/UI acceptance.

Tests use temporary synthetic stores only: strict wire format / no credential
fields or identity paths, source and target edit/revert rejection, selected
new rows preserving protected existing entries, explicit key/pin and duplicate
review, new group IDs/empty target tree, preference conflicts, first-creator
no-clobber, and whole-plan validation before local commit.
