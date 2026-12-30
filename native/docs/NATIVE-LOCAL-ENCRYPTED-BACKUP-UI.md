# Native local encrypted connection metadata backup

Two entries in the Connections workspace: **加密备份** and **恢复加密备份**.
This route uses the existing portable metadata/AEAD and exact catalog CAS, not
Tauri's legacy migration format or the Vault's secret format. No WebDAV upload,
auto-sync, external launcher, connection test, remote login, secret migration,
real identity-file read, or DisplayStore export.

## Explicit export

1. Select connection/group stable IDs from a paginated list; optional remote
   directory, catalog theme and recent record limit start unselected. Explicit
   select-all is available. An existing source catalog must already be V6.
2. Review the actual captured portable DTO, source revision, group ancestry,
   auth/route hints, fingerprint and selected settings. No credentials or
   absolute local identity paths are portable. A routed/bound row is a hint,
   not a recoverable route or credential.
3. Choose a new absolute ordinary `.nxpbackup` filename via system save picker.
   The app checks the destination parent, reserved/unsafe path rules and
   occupancy, captures/retains the parent handle/identity; it creates nothing.
4. Confirm a separate masked backup passphrase (minimum 12 characters,
   maximum 4096 bytes, no unfinished IME composition) twice. Only the consuming
   core password object is sent to a background KDF task, input fields cleared.
   Exact source V6 CAS confirmation precedes encryption. The result is only
   freshly sealed ciphertext, never a plaintext temporary file.
5. Explicitly confirm writing the named new ciphertext file. The one-shot worker
   rechecks parent identity and no-follow path, atomically create-new/no-clobber
   (Unix parent descriptor, mode 0600; Windows retained parent handles without
   delete sharing), writes, flushes/syncs and reads back exact ciphertext via
   an opened regular file with identity checks. Success carries byte count
   and SHA256. If creation was dispatched but write/readback/location is
   uncertain, report possible partial/completed ciphertext; no automatic
   deletion, replacement, or retry. The selected parent can be renamed by
   other Unix processes; an identity/path mismatch fails rather than claiming
   the requested location. This is not an atomic multi-file save or a guarantee
   against all hostile same-user filesystem races.

## Explicit restore

Choose a single ordinary absolute `.nxpbackup` file. The common selected-file
core reuses the MobaXterm traversal strategy (Unix no-follow/nonblocking and
opened parent FD; Windows no reparse/device/reserved/ADS paths, held directory
handles). Reject >4MiB, special files and symlinks; read exactly bounded bytes
through pinned handles and check metadata and parent/leaf identities.
The first trusted handle is obtained after the OS picker returns a path;
the picker does not return an already opened file. Display path, byte count
and digest of the exact ciphertext snapshot. No file is read a second time
for import; a later pathname change does not substitute reviewed ciphertext.

Enter one independent masked backup passphrase; the background task authenticates
the AEAD envelope before strict DTO parse. Wrong password, tampering, malformed
or unsupported bundle leaves the local catalog untouched. Retry requires
explicit user file/passphrase input.

The actual current target catalog is reviewed only after successful decryption.
Display each source row and conflict status. Blocked Vault/proxy/jump, protected
matches, exact duplicates and fingerprint conflicts are not importable.
For each desired row, explicitly choose a new unique name, type an independently
trusted exact SHA256 host pin (not prepopulated), confirm auth mode, and select a
new local private-key path with the native chooser if required (not read).
Same target/duplicate requires explicit independent confirmation; favorites are
optional. Then choose ungrouped, a new distinct root + group tree, or restore
tree into a verified empty catalog. Optional theme/recent limit are conditional.
Existing V5 requires a separate explicit upgrade, while a missing catalog needs
an explicit initialization choice; no automatic upgrades, overwrite, route
fallback or login. Prepare the full selection in a background no-write task,
then confirm one exact ProfileStore catalog CAS; any revision conflict rejects.
Existing rows, credentials, IDs and groups are not overwritten; theme takes
effect after restart, consistent with existing legacy import behavior.

## Lifetime, resource and acceptance

The workspace owns a distinct operation nonce/context bound to original
window, pane/tab, Files context and close epoch. Native chooser callbacks can
complete after temporary window deactivation but never after a different
operation/context. Password input clears on cancel/retirement; background
KDF/prepare results are dropped if stale. Before file-write dispatch, cancellation
does not create an output; once dispatched, wait for exact receipt (window
close guard). Import CAS only on a final active reviewed click. Password masking
and zeroizing core are best effort, not absolute memory protection.

New synthetic temporary local-file fixtures cover roundtrip AEAD, no-clobber
competing creation, wrong password, oversize/invalid format, special/directories,
Unix symlink/parent swap/FIFO, plus existing Moba/portable core regression.
UI nonce test checks old/reopened/context-changed callbacks. Native file picker,
real desktop interaction, Windows/macOS filesystem semantics and IME require
separate platform/true-device acceptance. No real user data, account, credential
or remote object involved.
