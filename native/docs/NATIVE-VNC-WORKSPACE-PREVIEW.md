# Native VNC Workspace preview (private integration candidate)

Host baseline: native cumulative source tree
`7b0c9717c9f3455f96de8593f69a39d7bb89d195`. Strict direct adapter / GPUI
bridge source baseline: `156e4dfa15635f6a52e8cfde0ed327ed8e07bfe7`
(includes base `ed975a2078e0c0286232c730e296df31d5d22ebf`). Host
changes are isolated; the one missing ParentElement import in the copied
GPUI bridge is a separate compile correction, not a protocol change.

## Explicit preview only

The desktop's default features are empty. `native-vnc-preview` explicitly
forwards `reviewed-direct-dial` and installs the "原生 VNC（预览）"
Workspace action. Never build/release it as an automatically enabled
production feature until source/CI/authorized physical GUI gates pass.
This is a separate VNC-only surface with a real VncTabLane (cap four),
not an SSH terminal, an external process handoff, or a fake framebuffer.
There is a separate dedicated tab strip, not yet a unified mixed tab strip.
Existing external VNC profile metadata is untouched; it is not safe to
infer a native certificate trust policy from a legacy external runner.
Native saved VNC profiles, localized strings, unified tab strip and
full Tauri protocol/encoding compatibility remain future work.

1. Enter the dedicated surface from the Workspace tab strip only when the
   existing launcher/profile/close/focus/drag gates permit. Invalidate old
   SSH and live-input review scope, clear the active terminal recipient,
   retain terminal entities/documents without attempting a new login.
   Existing global terminal shortcut, Files/action and connection guards
   fail closed while the VNC lane is visible.
2. "新建" starts an inert entry: input numeric SocketAddr (including explicit
   IPv6 scope if needed), independently selected TLS DNS or IP SAN, choose
   one public CA PEM file using system file chooser, choose ViewOnly
   (default) or Interactive. The existing bounded no-follow file reader
   accepts only user-selected ordinary UTF-8 regular files up to 1 MiB;
   restrict PEM to 64 KiB / exactly one CERTIFICATE block and reject
   private material/multiple blocks, paths with parent traversal and UNC
   on Windows. On Unix a selected local-looking path could still reside
   on a mounted filesystem; this is not a local-disk identity proof.
   Read once off the GUI event loop, recheck the exact picker before read
   and before installing inert CA DER; don't reopen it on Connect. The
   existing path/handle checks do not prove an ancestor is immutable.
3. Review displays exact numeric address, SAN, DER SHA-256 fingerprint and
   access. Review is move-only; field edits (including A→B→A), CA/access
   change, focus loss, resize, blur and invalid scope invalidate it.
   Keyboard activation of outbound confirmation is refused. The only
   start is the explicit positive current review button. A separate
   one-worker-thread Tokio runtime exists for the lifetime of the VNC
   lane, avoiding the bug where dropping a temporary current-thread
   runtime kills the ongoing session. It is shut down in the background
   on unexpected Workspace drop, not treated as close confirmation.
4. Exactly one pending start outside the lane, and capacity reserved before
   starting. Bounded single-slot request/result channels. Adapter consumes
   owner generation and numeric reviewed address with one 15s startup
   deadline. Only verified TLS permits a credential request; compare
   endpoint/SAN/fingerprint/access against the consumed review first.
   Create a new masked one-shot field then; no saved secret, no GPUI mask
   toggle, no context menu, input validator limits 1–8 printable ASCII.
   Pinned GPUI base masked input's is_copyable=false, so copy/cut cannot
   read its selection. Build move-only Zeroizing password bytes from
   Rope byte iterator with length recheck, clear the actual field with
   set_value("") (pinned implementation clears editing history), drop
   prompt and send to the single one-shot receiver. GPUI/OS/editor
   allocations are not guaranteed zeroized; no guarantee against OS IME,
   paging, keyboard capture or user clipboard outside app.
5. No automatic reconnect. Callback/send requires current mode/attempt/
   window, visible and active, no dialog/drag, no cancelled ticket;
   owner retirement invalidates late results. Worker receipt only after
   task is_finished and bounded result message. If stale worker returned
   a session, issue stop and await actual join on runtime; unconfirmed
   receipts persist and need explicit user acknowledgement.
6. Actual VncTabLane renders each frame through existing BGRA GPUI image
   canvas and bound witness. Every tab switch, overlay, return, window
   activation/visibility/bounds change revokes manual scope; explicit
   enable button for each currently visible tab, separately from
   Interactive connection policy, checks exact mode+scope revision.
   Existing bridge additionally checks actual paint image/witness,
   exact focus/window and no dialog/drag. No paste/clipboard/IME/macros
   or auto-send in remote VNC input. No automatic arm after return.
   Background hidden VNC may continue reading its bounded worker until
   stopped (no new input); returning to terminal does not restore it.
7. Tab removal requires actual closed receipt. Unknown cleanup displayed
   and explicit acknowledgement bound to exact stable tab/result.
   OS-window close preflight collects ALL VNC pending/hidden/visible
   workers, including stale cleanup jobs, before existing dirty/transfer/
   final-snapshot barriers; no positive receipt from request-stop alone.
   Window stays open; user may close again after receipts or return to
   terminal. Existing recovery snapshots remain terminal only,
   recorder pauses while VNC surface is visible, prior active terminal
   is restored before final snapshot close. No VNC host, cert, credentials,
   frames, input or autoconnect stored in recovery.

## Private lock / packaging

The parent native lock is untouched in the formal worktree. The private
trial lock adds 19 package identities compared with the exact pre-VNC
native lock: 16 registry identities and three local packages (mature
vnc-rs, session adapter and GPUI bridge). No package identity was removed
or replaced; existing dependency references/features may differ.
Existing mature fork pinned upstream
`nyakang/vnc-rs@76c47c318a57a334bdb3d2110833899b2aee9351`,
strict audited fork tree `85f8aa2e42b4da5a244ae89f4aed0da1f64749ac`.
The source-only portability candidate vendors the exact reviewed source
under `native/vendor/vnc-rs`; adapter path is entirely repository-local.
See `native/vendor/vnc-rs/VENDORED.md` and `SOURCE-MANIFEST.tsv`.
Both upstream licenses and embedded notices plus exact archived notices
of the 16 newly locked registry identities are retained; see
`native/licenses/VNC-PREVIEW-DEPENDENCIES.tsv`. Target-filtered metadata
and notices of six previously locked Windows/macOS newly active and five
already active feature-expanded registry identities are listed in
`native/licenses/VNC-PREVIEW-PLATFORM-ACTIVATION.tsv`.
Relocation changes no lock file, feature default, runtime Rust source, or
production route.
All three local experimental/vendor workspaces are excluded from parent
membership while optional path dependencies use the same native resolver.
This inventory is not a release-wide license audit; audit all enabled
platform licenses and transitive assets, regenerate/review the actual
native lock at later formal integration, and run actual verification.
No new dependency downloads in this source-only relocation.

## Verification requirements

Source-only slice. Run (offline already-resolved graph) both modes:
```sh
cargo fmt --all -- --check
cargo metadata --locked --offline --format-version 1
cargo metadata --locked --offline --format-version 1 --features native-vnc-preview
cargo clippy --locked --offline -p nexaterm-native --all-targets -- -D warnings
cargo clippy --locked --offline -p nexaterm-native --all-targets --features native-vnc-preview -- -D warnings
cargo test --locked --offline -p nexaterm-native --features native-vnc-preview native_vnc_ui::tests
```
Run complete native workspace regression and adapter/bridge strict tests
before any integration. Pure synthetic host tests cover stale mode/owner,
cancelled and ineligible acceptance, rotation of same-action review, and
unsafe/malformed PEM rejection. Existing actual synthetic TLS loopback
tests validate adapter direct route, not physical Workspace actions.
Physical GUI acceptance still requires real visibility/focus/paint/DPI/
keyboard/mouse/IME/CA picker/credential dialog/resize/window close and
terminal/VNC tab switch, external profile behavior and no restore on next
launch, plus authorized actual compatible server on each target platform.
No real host or production credential accessed in this source trial.

Secure mode strictly RFB 3.8 / VeNCrypt 0.2 / X509Vnc with verified TLS.
It does not support legacy plaintext VncAuth, None, private keys/client certs,
anonymous TLS, other encodings/security types, or automatic auth fallback.
Raw frame cap 2048×1200, limited key combinations, static/input absolute
bounds and 30 min lease apply. Do not call this full VNC or Tauri parity.


### Strict saved-template selection (source candidate)

Explicit saved selection in the existing VNC setup may read only the local
protocol-template catalog and list strict V3 VNC rows. External VNC rows
never enter this route. Choose an exact row, retain its original move-only
prepared document guard, and display endpoint, SAN, one public CA SHA-256
fingerprint and access as immutable metadata. Selection starts no socket,
TLS, password prompt or worker. Explicit detach clears the proposal and
returns to blank, view-only manual setup; catalog refresh requires a new
selection. The CA chooser is still mandatory for every attempt: only a valid
selected single certificate whose actual reviewed DER fingerprint matches is
accepted, with no saved path or certificate bytes. Fresh endpoint review
and explicit start remain separate. The same prepared snapshot is checked
before review/start, TLS prompt admission, password delivery and result
admission. Changed/deleted/ABA catalog data cannot silently rebind; stale
attempts are cancelled, pending prompt text cleared, successful stale workers
stopped with existing cleanup receipts. Checks establish point-in-time
identity, not defense from noncooperative same-user rollback/race.
No migration/create UI is introduced here, no saved password or usage receipt,
no auto-connect/retry, no external fallback. The normal feature remains
default off. Synthetic binding tests are source-only until actually executed;
real multi-platform UI and strict server interop remain unverified.

### Explicit V3 catalog migration and strict creation (source candidate)

With the default-off native VNC feature explicitly enabled, the existing
local protocol catalog offers a separate V3 migration review if the loaded
snapshot is absent, V1 or V2. Confirmation warns that old versions cannot
read V3; the migration is a whole-document CAS preserving existing template
IDs, external runner rows and organizer metadata. An absent catalog starts
an empty V3 document. The migration never creates a VNC row or connects.
A later, distinct creation form is enabled only after V3 is read/committed
and the write receipt acknowledged. It accepts a unique non-secret label,
canonical numeric SocketAddr, canonical SAN, explicitly entered public CA
DER SHA-256 (lowercase 64-hex) and ViewOnly (default) or Interactive policy.
No certificate bytes, file path or password fields exist in this form;
labels and fingerprint values must not be used to store arbitrary secrets.
There is no certificate file read, probe, launch or runtime approval in
the catalog; the exact saved metadata must still pass fresh reviewed
CA selection and strict TLS connection admission. The save review captures
all fields and identity; query change, focus/owner invalidation, composing
or input changes retire it; a different catalog document fails existing CAS.
Duplicate labels fail without overwrite, and stale/unknown receipts are
handled by the existing single admitted writer ledger. Existing external
rows retain all legacy edit/duplicate behavior. Strict rows show their
typed metadata and can be organized or deleted. With native VNC explicitly
enabled, a strict edit or duplicate uses the same dedicated typed form, shows
the original metadata, and requires a separate exact review of the proposed
fields. Edit may keep its own label and retains the source identity and
organizer. Duplicate requires a new unique label, exact original row/group
path and new ID, inheriting only group assignment, not favorite or recency.
Both fail closed on stale whole-document CAS (including cooperating ABA);
external forms cannot accept strict raw metadata and no kind conversion,
automatic launch, certificate read, password or TLS authorization occurs.
This slice only provides metadata authoring. Native desktop feature
remains default-off and real GUI/server interop acceptance remains pending.
