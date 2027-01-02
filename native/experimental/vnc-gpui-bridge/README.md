# Native GPUI VNC pane/tab bridge — isolated integration candidate

Compiles as a standalone crate against the exact already-resolved NexaTerm
desktop GPUI identities. It contains an actual GPUI framebuffer canvas and
a separate bounded desktop-tab lane. It does not open a production VNC
connection, change Tauri/native main, or mark external VNC as native parity.

## Reviewed connection input

Use the adjacent tested `nexaterm-vnc-session-adapter` crate, not a new RFB
parser. Its public `EndpointReview` and `SessionOwner` are re-exported:
the UI/controller must present the numeric endpoint, TLS DNS/IP SAN
identity, SHA-256 fingerprints of explicit CA DER trust anchors, and
ViewOnly/Interactive access, then consume a real positive review action.
Call the one-shot password provider only after verified TLS, never persist,
retrieve automatically, replay or pre-capture credentials. Exact connected
TCP peer must match review. Supplied TCP streams remain loopback-only.
A separate non-default `reviewed-direct-dial` Cargo feature forwards the
adapter opt-in; `SessionAttempt::start_reviewed_direct` then admits exactly
one reviewed numeric dial, with separately verified TLS SAN/CA. No resolver,
fallback, bypass, or auto-reconnect. The bridge does not call that entry
itself; no production Connect route is added. Existing FrameWitness and
renderer/controller APIs remain unchanged.

Do not reinterpret the existing `ProtocolInput::external` profile's
host/port/runner metadata as a native trust/auth review. It has no explicit
native TLS identity/anchor selection. The future native setup UI would
need a distinct typed draft, explicit anchor file selection with bounded
DER parsing (not blanket OS trust), identity and access review, then manual
post-TLS credential dialog. Only inert nonsecret configuration could be
persisted after separate review; no secret/captured response/trust override
in saved session JSON. Existing external runner remains separate. No new
dialog or production connection route is enabled by this slice.

## Actual GPUI rendering and input

- `gpui-kit=0.13.0` re-exports `gpui-pre=0.3.16`.
  `gpui-pre/src/assets.rs` defines RenderImage as BGRA, and
  `window.rs::paint_image(bounds,image_bounds,Corners,data,index,grayscale)`
  expects that byte order. Adapter exposes a move-only `FrameWitness`
  plus owned RGBA buffer, preserving the exact underlying owner/attempt and
  frame sequence. The bridge checks the original 2048×1200 cap, exact
  width×height×4 and alpha=255, swizzles R/B in place, then moves this
  allocation into `image::RgbaImage` → Frame → Arc<RenderImage>. No PNG,
  resource URL, hidden terminal cells, or extra retained CPU framebuffer.
  At most one projection per pane; replacing/retiring calls
  `App::drop_image(old, Some(window))` or release callback for the atlas.
  GPU resource behavior still requires actual platform validation.
- Canvas prepaint invalidates the manual-event witness. Actual paint
  recalculates centered aspect-fit letterbox bounds in logical pixels,
  checks exact window and current adapter witness, and uses `paint_image`
  on the already-projected image. Only successful paint plus current
  revalidation can create a paint receipt. Unsuccessful upload stops the
  pane on the next bounded poll. Input checks receipt scope epoch,
  owner/generation/attempt/sequence/image identity, current adapter
  witness, exact window, visible host, active window/focus, no dialog or
  active drag. Pointer maps through that painted logical rectangle, not
  whole panel/terminal bounds; reject letterbox/outside/NaN, no edge clamp.
- Host scope defaults hidden/disarmed. `VncTabLane::activate` first hides
  all nonselected panes; host explicitly chooses reviewed manual access.
  `suspend` precedes switching to any SSH/local/file tab,
  `disarm_active` precedes modal/overlay/picker; returning requires a new
  explicit host activation. Window blur/visibility change/resize invalidates
  local scope and paint receipt. First focus click only focuses, not sent.
  A→B→A never reuses an old scope epoch. OS visibility reporting is not
  comprehensive; event-time window/focus/dialog/drag checks remain mandatory.
- Basic manually pressed printable ASCII and navigation/Insert/F1–F12,
  with one ordinary held key and logical Shift/Ctrl/Alt. GPUI aggregate
  ModifiersChangedEvent has no side-specific scancodes, so these map to
  Shift_L/Control_L/Alt_L. Positive arm/focus and a fresh neutral actual
  state must precede modifier forwarding; an unknown pre-held modifier or
  multi-bit aggregate transition is never synthesized. Retain exact admitted
  keysym for release, including case-normalized letter identity if Shift
  changes. Keyboard event snapshot must agree with actual tracked modifiers;
  Ctrl control characters only when exactly corresponding to ASCII letter.
  Reject platform/function modifiers, local CapsLock, ambiguous shifted
  punctuation, AltGr/prefer_character_input, dead-key/IME-transformed text,
  repeats, multiple ordinary held keys and unrelated release identities.
  Mouse left/middle/right down/up/move/drag uses the exact current painted
  coordinates and tracked logical modifiers; GPUI reports only one
  pressed_button, so simultaneous buttons and navigation side buttons
  are not guessed or silently mapped to wheel bits.
- Discrete GPUI pointer ScrollDelta::Lines, single finite nonzero axis,
  moved phase and no modifier/held key/button: map positive Y/X to up/left,
  negative to down/right (pinned GPUI X11/Windows source convention).
  Exactly one pulse per admitted event through typed WheelDirection
  (RFB button masks 8,16,32,64 then zero at same coordinates); no
  accumulation, clamping, replay, touch/precise trackpad or momentum.
  Other cases remain unsupported pending physical validation.
- At most two local receipts (adapter one queued + one in-flight); worker
  rechecks exact current frame sequence before first wire message in
  addition to the owner and deadline at each actual write. A wheel pulse
  has one original queue slot, one receipt and two sequential mature
  fork pointer messages under the same absolute 250ms deadline. Neither
  an uncertain first half nor a failed release is retried. Drop busy
  intermediate motions/pulses without accumulating. Remote may have
  accepted a down before uncertainty: lost release, scope/focus/hidden/
  stale image while held or in-flight, local/remote modifier divergence,
  or unconfirmed receipt causes explicit stop. Never synthesize releases
  to other frames or owners; no assertion a remote server releases held
  keys on disconnect. The physical event ordering/keyboard layout still
  requires OS-specific acceptance. No clipboard, paste, synthetic macro
  or programmatic key injection.
- Poll via weak entity/window task every 33ms, not a continuous render
  animation or network read on GPUI. Bounded CPU transformation occurs on
  UI poll for newly received frame only; no wait for I/O or mailbox lock.
  Draw revalidates at paint, but no atomic guarantee of a GPU composition
  already in progress on another thread. Actual latency/CPU/GPU memory
  and hidden-window behavior remain untested.
- One lane up to four preview tabs, stable monotonic IDs, no implicit
  replacement. Check `can_insert` before auth; actual controller rechecks
  on insertion. Rejected already-started worker receives stop and a
  detached best-effort join (no success claim). Explicit `request_close`
  stops, clears image, and joins away from UI. Keep exact closing tab
  until actual receipt; unconfirmed cleanup/join needs an explicit
  `ReviewedUnconfirmed` removal decision. Unexpected entity release asks
  stop+best-effort detached join, not a confirmed close receipt.

## Tauri input compatibility audit (read-only reference)

The retained Tauri frontend in the accepted native host source has
`src/features/layout/VncViewerSurface.tsx` blob
`5101eef8dd2920f656142d48aeed37a8ae17d26c`, SHA-256
`38b1fb8a26245aee9e5d4f2dcf963e51cc54f0eb0722380f3bdcfc073a81f8f2`;
`@novnc/novnc` is resolved at 1.7.0. The separately pinned Tauri main
98fb921 object was not available in this local reference repository;
do not claim source identity across that pin without an additional check.
Viewer delegates keyboard/mouse to noVNC, sets viewOnly/focusOnClick,
has explicit toolbar Ctrl+Alt+Del and optional clipboard paste, and
installs wheel normalization (pixel/line/page modes, multiplier 2.5,
50px steps, max four pulses per axis/event). Pinned mature (vnc-rs)
X11Event supports KeyEvent, PointerEvent (u8 mask) and CopyText; the
strict admitted adapter intentionally rejects CopyText. Route continues
to require X509Vnc, verified TLS and Raw only.

This slice adds actual ordinary modifier/key releases and discrete wheel
pulses without extending the strict security/encoding surface. It does
not implement noVNC's continuous multi-pulse wheel profile, side/multi
buttons, left/right modifier distinction, system-reserved platform
shortcuts, CapsLock/NumLock sync, IME/Unicode text, relative pointer,
clipboard or explicit toolbar Ctrl+Alt+Del. Physical manually pressed
Ctrl+Alt+Delete may work only when the OS delivers those events; never
promise OS-reserved sequence delivery. A future dedicated reviewed
Ctrl+Alt+Del action would require its own scoped confirmation and
bounded compound-delivery evidence, not a generic injection API.
Full Tauri VNC input parity remains open.

## Native Workspace integration plan (deliberately not merged)

Reviewed cumulative native desktop tree:
`7b0c9717c9f3455f96de8593f69a39d7bb89d195`.
`desktop/src/workspace.rs` existing Tab stores
`panes: Vec<Entity<SshView>>`, active EntityId, TerminalTab::{One,Split,Quad},
Files/transfer/editor maps, snapshot restore, and terminal focus hooks.
Injecting VNC as a fake SshView would permit SSH-oriented guards and wrong
ownership. Integrate `VncTabLane` alongside the existing terminal lane, and
a distinct top-level active-target discriminant. Render the VNC lane's
`active_element` only for that exact active VNC tab. Existing terminal
`active_pane` must return None in VNC mode; suppress Files, shell/terminal
shortcuts, split/move/quick-connect/recovery/paste, AI/MCP/macros and
MultiExec targeting, and SSH saved-ready receipts. Explicitly suspend VNC
before terminal switch (existing `Workspace::switch` retires modal,
editor/Files and focus scopes); disarm before any new overlay. On tab/window
close request VNC stop+join and retain cleanup receipt before removal,
independent of SSH transfer barrier/Workspace snapshot. No VNC connection
restore, credential persistence or automatic launch. Actual UI wiring,
window close collector, settings/localization, keyboard mapper and true
platform acceptance are separate follow-on integration, not claimed here.

## Packaging and verification

Standalone local path to `../vnc-strict-probe` (adapter package name
`nexaterm-vnc-session-adapter`), which in turn depends on the exact audited
fork tree85f8aa2e42b4da5a244ae89f4aed0da1f64749ac. Adapter root-v2 input
tree2a6347d612898f9c52c601e251f762ed9dec85f5 plus the small render-witness
ownership patch; no fork change. The source-only portability candidate
relocates the fork into the repository at `native/vendor/vnc-rs` with
exact source/provenance manifest and preserved MIT/Apache notices. Both
local experimental packages and the vendor remain unpublished; no native
Cargo.lock changes during relocation, no copied dependency assets or
production credentials. A path alone is not a content pin; verify the
vendor manifest and actual GPUI/image/smallvec platform dependency/asset/
license graph before packaging any binary. Existing
assets feature matches native dependency selection; no new copied asset
bundles, sample media or runtime third-party downloads in this source patch.

Exact standalone lock: 805 identities, only new identity compared with
the native + adapter lock union is this local crate. gpui-kit0.13.0,
gpui-pre0.3.16, image0.25.10, smallvec1.16.6, Tokio1.54.2 already resolved.
SHA-256 of bridge Cargo.lock:
320c093c7c423ed8d2213d9a3e6c3b545533e0bcdb753c58246d69ce5da23add.
Seed lock from the pinned union of full package records, prefer native
record on exact duplicate, run offline cargo metadata to prune/resolve;
then verify no new identity and the exact hash. See `prepare_lock.py`
for reproducible candidate setup only; don't substitute a new main lock.

```sh
cargo metadata --locked --offline --format-version 1
cargo fmt --all -- --check
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
```

Source synthetic tests: RenderImage actual BGRA bytes/shape/alpha caps;
letterbox hit mapping; stale generation/attempt/frame/image/scope and
A→B→A; narrow keys/buttons; logical modifier transition/release, exact reviewed base keysym/chord rejects, single-axis discrete wheel mapping; confirmed versus unconfirmed close removal.
Adapter's existing synthetic TLS wire test additionally transfers RGBA
ownership and checks the same FrameWitness input path; all original adapter
tests require actual rerun after this patch. No real running GPUI widget,
platform GUI, host, credential, display timing or full Tauri VNC parity
claimed until separately verified on Windows/macOS/Linux.

## Reviewed ASCII text transport (separate, default-off integration candidate)

`reviewed-text-transport` is **not** part of the existing
`native-vnc-preview` route. It enables only the dedicated adapter/bridge
candidate and installs no Workspace action, OS clipboard access, generic
paste binding, text source, or automatic send. The protocol operation is
RFB ClientCutText to the exact remote clipboard, **not** execution or
typing into a remote input. Send is bounded to 1–1024 printable ASCII
bytes; no controls, Unicode, or empty text.

A future host action must explicitly prepare `VncTabLane::prepare_text_review`
with the user-supplied text and exact active tab. Display its complete
`VncTextReview::text()` and exact destination to the user. The move-only
review is inert: it has no grant, no queue entry and no worker authorization.
Consume it only from an explicit confirmation action via
`VncTabLane::confirm_text_review`. The same tab/pane/window, current
authenticated frame, interactive scope, painted image/viewport and current
focus must all still agree. A dialog/sheet/prompt or drag is not a valid
confirmation surface. Do not substitute ordinary toolbar keyboard
activation, a copied approval, a hidden pane, a cached bool, or a generic
manual input event. The bridge captures the actual strict GPUI
`InteractionScopeWitness` on final confirmation, which the worker checks
before vendor admission and on each underlying write/flush poll along with
the exact owner/stop/deadline and its one-way explicit revocation lease.

The host must not mutate the UI after queueing and before terminal receipt
or assume that closing a review means success. S106's strict GPUI epoch
also revokes on routine dirty/repaint and the text lease is explicitly
revoked before prepaint, projection replacement, host scope changes,
focus/window retirement, close, drop, or competing manual input. This is
deliberately fail-closed and can cause conservative rejections/cancellation
in a frequently refreshed scene. No unproven replacement with a weaker
owner-only witness. Native modal lifetime may make the optional witness
unavailable for the remainder of the window/App lifetime; do not bypass
that restriction.

Collect the original tab's result using `take_text_outcome` after
terminal completion; the bridge retains the typed receipt and refuses to
remove the closing tab before it is consumed. A synchronous reject from
confirm never queued the text. The later outcome is one of WrittenLocally
(local write/flush, never remote receipt/execution), RejectedBeforeWire,
or Unconfirmed (including potential partial wire publication). Do not
retry/replay automatically, even after disconnect. The host must explicitly
collect/display an unconfirmed result before a window/host close barrier;
entity drop revokes but is not proof the user received a cleanup receipt.

The session adapter feature is a host-contract boundary, not a standalone
source of GUI consent: it validates actual owner/interactive frame and
bounded text but accepts the host's per-poll scope checker. The bridge's
only reviewed route supplies the genuine opaque GPUI epoch, not an
arbitrary cached predicate. No callers are installed, and enabling this
feature elsewhere without proving equivalent scope and explicit review
is unsafe. Build/test the feature and real GUI lifecycle on all target
platforms, and review the actual host confirmation/receipt/close path
before offering it to users. Synthetic TLS/worker tests alone do not prove
the full GUI flow.
