# Standalone native RDP GPUI bridge (source candidate)

This is a standalone, nonpublished Windows-embedded-lane exploration. It does
not edit the native workspace or Tauri main, enable the production route,
open a window automatically, or claim real Windows/GPUI interoperability.

- Reuses the VNC GPUI bridge's actual `gpui-kit=0.13.0` `RenderImage` ownership
  conversion, BGRA channel order, half-open letterbox math, canvas prepaint and
  actual `Window::paint_image` receipt, visibility/focus/bounds/overlay checks,
  33ms polling and explicit stop/cleanup workflow. This is a direct adaptation
  of the same renderer implementation, not a bitmap encoding or separate
  texture stack. During integration extract the shared projection, viewport,
  scope and paint helpers into one desktop-surface module for VNC+RDP; no
  concurrent edits to the VNC agent's source.
- An RDP Frame's opaque witness moves separately from RGBA allocation, contains
  private owner/generation/attempt nonce and exact sequence/dimensions; no
  clone/public constructor. `RenderImage` conversion consumes the same Vec.
  Alpha and fixed dimension caps checked; no untrusted PNG/JPEG decoder or
  historical pixel buffers. `NativeSession` checks exact reservation and
  revalidates witness before enabling typed input, separate from a numerical
  paint stamp. Input grant disappears when new pixels arrive or scope changes.
- Host constructs review, reserves exact owner/attempt and obtains `(handle,
  runner)` using `into_gui_runner`. It owns/awaits the runner on its Tokio task
  (potentially dedicated LocalSet/thread; Send is not assumed) and passes the
  matching owner+handle to the pane. Receipt means the scoped RDP attempt
  returned, not an arbitrary caller task joined. A dropped or timed-out runner
  is `ScopeUnconfirmed`; GUI uses its own 3s executor timer for cleanup and
  cannot fabricate a receipt or automatically replace the reservation. If the
  host needs caller-task join evidence, retain and join that task separately.
- `RdpTabLane` is a dedicated maximum-four-pane collection; never inserts an
  `SshView`, PTY, terminal split, Files, or synthetic terminal. When switching
  SSH/local/other tabs host must suspend this lane before enabling the other
  route. Default hidden/manual disarmed. First focus click only acquires focus.
- Manual events: limited explicit unmodified US Set-1 nonextended key mapping,
  left down/up and absolute move. No extended/Unicode/IME/chords/paste/macros,
  right/middle/wheel, hidden input, auto release/replay or retries. If a known
  down cannot safely be paired with a reviewed up, close; actual remote effect
  unknown. Busy intermediate moves are dropped. Actual physical key layout,
  window scale/layout, focus/dialog hooks and GPU paint need Windows acceptance.
- Default supplied-loopback fixture adapter preserved. `reviewed-direct-dial`
  feature is OFF by default and merely reexports separately typed reviewed
  direct runner. It does not open sockets itself. Real TLS credentials,
  strict fork hostile-packet coverage, SSPI plaintext-copy/trace audit and
  platform dependency/licensing requirements remain production blockers in
  the adapter audit; no claim of complete RDP feature parity.

Build with the exact sibling guarded `probe-rdp-gpui-adapter-agent` and pinned
GPUI dependencies. See `prepare_lock.py` to reproduce the independently merged
lock from the actual accepted VNC GPUI lock and RDP adapter lock (no app lock
mutation). Retain third-party license texts, exact fork revisions and source
patches; Windows runtime closure/PE imports/MSVC CI and real GUI run required.

Lock result: 909 package identities, SHA-256
`980edb3d7aa8fb11d71c07f7b16a5bb520673480a559220cce167d1558d93bcb`.
Attempted union merge of accepted VNC bridge and RDP locks conflicts on
`tracing 0.1.44/0.1.45`, `bitflags 2.13.2/2.13.3`; no forced override.
Resolution from RDP seed succeeds, but this standalone graph upgrades some
shared native transitive identities (e.g. `rustix 1.1.7`, `tracing 0.1.45`,
`bitflags 2.13.3`, `zlib-rs 0.6.10`); these are **not** authorized native-main
lock changes. Nine identities outside prior union include bridge itself plus
`adler32furious`, `pxfm`, `rustix`, `sirocco`, `toml_edit`, `zlib-rs`,
`zune-core`, `zune-jpeg`; exact selected graph/license/security review required
before integrating. Adapter-only dev server and rcgen are absent from this
bridge runtime lock. `cargo metadata --locked --offline` with default and
reviewed-direct-dial feature succeeds; not a compilation/target/GUI claim.


### Optional logical modifier diagnostic lane

The standalone `reviewed-logical-modifiers` feature is OFF by default, and
the native workspace/host does not enable it or render a control. It exposes
separate `RdpTabLane`/pane hooks for a future inline explicit reviewed
single-action host control. Only one canonical logical-left Shift/Ctrl/Alt
can be pressed, and only that same modifier may be released after the exact
bounded local-write receipt. A second independent reviewed left click is
required for release; keyboard/touch/modified/focus/double-click admission
is excluded. These are host-reviewed click shapes, not hardware provenance.
No modifier combinations, regular key or pointer input while the lease is
active, chord, AltGr, Meta, IME, clipboard, Ctrl+Alt+Del, automatic release,
retry or replay.

Host integration must keep the same active pane and exact focus/owner/paint
scope, display the exact action and the local-write-only limitation inline
(no modal ownership change), and require a distinct explicit confirm click.
Review is move-only and bound to window/entity, host epoch, exact frame
generation/sequence/image and viewport, and monotonic one-action revision;
the existing actual adapter nonce/owner witness is checked on each send.
The press and release are separate actions over the same sealed adapter
lease. Frame replacement/owner loss/uncertain or partial receipt/timeout
closes the exact session without pretending a release reached the remote.
The diagnostic action is bounded to eight seconds; after a neutral local
release receipt the bridge disarms manual input and requires explicit rearm.
If the remote updates its framebuffer in response to a modifier press,
the fixed-frame lease intentionally closes; this can make the diagnostic
unusable on that server and is not general interactive modifier support.
No claim of physical keyboard support or remote delivery is made.

Required further work: compile the optional standalone bridge, run the
focused gate tests and actual adapter receipt tests, then perform authorized
isolated Windows GUI acceptance of inline review/focus and fixed-frame
press/release, frame replacement, close/partial receipt and rearm behavior.
Actual host wiring and production enablement are separate, and do not bypass
the pending platform keyboard-origin and US remote-layout limitations.
