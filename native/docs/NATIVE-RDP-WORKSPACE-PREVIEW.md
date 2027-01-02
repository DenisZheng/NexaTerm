# Native RDP workspace preview (private source experiment)

Base native tree: 7b0c971. Reuses the RDP strict adapter and GPUI bridge, and
the tested VNC workspace host lifecycle patterns. No Tauri behavior or default
native preview enabled. Compile-time `native-rdp-preview` is off by default.
Only Windows exposes the entry; start/enter recheck Windows independently.
Linux feature compilation is available for source checks without a dial path.

A manually reviewed numeric SocketAddr is distinct from the independently
reviewed TLS DNS/IP SAN, selected single public CA PEM, and 64 hexadecimal
digits of a trusted leaf certificate DER SHA-256. The complete exact summary
includes a fixed initial canvas resolution (1280×720 by default), NLA-only,
and 30-minute absolute lease; each
review action has a fresh monotonic scope and raw text checks. Never discover
or trust a leaf from the connection itself. No stored credentials or refresh,
fallback, DNS, redirects, automatic reconnect, or legacy security.

After exact TLS validation, the same verified connection may supply a single
masked username/password prompt. The total reservation-time handshake deadline
is ten seconds, including user input; expiration cancels, without automatic
retry. GPUI text/IME allocation zeroization is not proven; the credential
copy passed to adapter uses Zeroizing<String>. The existing SSPI scoped
clone cleanup and compile-time log filters are partial mitigation, not full
credential memory proof.

One dedicated OS thread owns one current-thread Tokio runtime and LocalSet,
with scoped runner only. No artificial terminal/SFTP/SSH pane. The host waits
for a complete initial framebuffer without consuming it; only the bridge
projects actual pixels and records actual paint before reviewed typed input.
The user separately arms current-frame manual input, default off. Blur, move,
visibility, drag, dialog, tab, stale frame, close and cancellation revoke the
input scope; no replay. One lane/session may exist; new setup waits until the
earlier worker and pane are gone. A stopped session requires exact local scope
receipt and finished OS thread join before removal. Unknown is acknowledged
explicitly and does not claim remote termination. Closing can remain blocked
if a worker fails to finish; normal close never silently detaches a live thread.

This candidate's relative IronRDP path uses the separate accepted local fork
tree from the strict RDP source experiment. The workspace lock is exact for
this candidate; standalone copied locks are intentionally omitted. For a
portable product tree, pin and vendor the reviewed fork (including strict
guards and scoped clone patch), keep upstream MIT/Apache notice and audit its
full Windows runtime closure, static logging feature interactions, DLL imports
and packaging, then regenerate and audit lock. This candidate changes tracing
0.1.44 → 0.1.45 in the shared dependency graph; the root must revalidate
default platform CI and explicit preview. No standalone Cargo lock or
workspace change is an authorization to push.

None of actual Windows GUI/IME, display/HiDPI, real server negotiation, MSVC
linker/package, authentication success, or supported RDP server compatibility
is established by source review, Linux feature tests, or metadata. Do not
connect actual endpoints during this trial. Strict bitmap/NLA route is still
a narrow preview, with no audio, drives, clipboard, virtual channels or
interactive extension claims. No parity sign-off.


### Reviewed pointer follow-up (source candidate)

The existing fresh actual-paint witness and one-slot manual input route now
also map right/middle button down/up and one vertical discrete wheel detent
(±120 RDP wheel units). No horizontal wheel, pixel/touch/momentum, modifiers,
keyboard expansion, paste or synthetic releases. A second down or mismatched
held release/move scope closes rather than guessing a remote button state.
Wheel input is accepted only from an unmodified pointer line event while no
button/key is held, with finite nonzero vertical and zero horizontal delta;
busy events are dropped without accumulation/replay. GPUI physical direction
and Windows right/middle/scroll event delivery still require authorized
device acceptance. Existing exact NLA/TLS/credential and default-off gates
are unchanged.


### Reviewed navigation/function keyboard follow-up (source candidate)

The same one-slot fresh-frame input route now maps semantic Left/Right/Up/Down,
Home/End/PageUp/PageDown/Insert/Delete to dedicated E0 Set-1 codes and F1–F12
to their nonextended codes using IronRDP FastPathInputEvent KeyboardFlags.
These are semantic keys, not a physical keypad or scan-code fidelity claim:
locked Windows GPUI maps VK_* to immutable names and does not expose the
original extended/keypad provenance. Require no character text for these
keys, no held repeat or prefer-character input, and neutral event/window
modifiers. A release must match the original held typed key and name with
neutral modifiers, plus a current owner/frame/actual-paint receipt. Only
an exact held repeat is ignored; another down, ambiguous release, or
modifier transition while input may be pending closes the scope. Windows
GPUI exposes aggregate modifier changes, not reliable independent left/right
make/break, so modifiers remain transmission-disabled. No chords, Ctrl-Alt-Del,
IME, clipboard, macros, Pause/PrintScreen, system/lock/keypad events, E1
sequences or auto replay. The existing basic unextended wire input accepts
only its already exposed US semantic code set, not arbitrary scan codes.
Windows real GUI delivery, keyboard layout, focus and remote behavior remain
unverified; strict TLS/NLA and default-off gates are unchanged.


### Fixed initial canvas resolution (source candidate)

The Windows-only, default-off preview exposes 1024×768, 1280×720 (unchanged
default), and 1920×1080 choices during setup only. These fixed presets are
inside the existing IronRDP adapter/strict bitmap and GPUI bridge bounds.
Changing a preset clears the previous review and advances its action stamp,
so returning to an earlier resolution cannot restore the earlier approval.
The selected dimensions are in the exact reviewed endpoint summary, confirmed
connection reservation and credential-review comparison. The existing
connector aborts on a negotiated desktop-size mismatch; it does not resize
or retry. The existing aspect-preserving local viewport letterboxes the
actual frame, with its existing exact-owner, frame and paint-bound pointer
mapping; neither render mapping nor input semantics change. No arbitrary
dimensions, persistence, auto reconnect, server/display-control resize or
new transport routes. A higher resolution may increase CPU, GPU and network
cost; actual Windows GUI, remote compatibility and performance remain
unverified.

### Inert strict RDP catalog core (source candidate)

V4 is an explicit whole-document CAS upgrade from V3; it preserves existing
IDs, catalog identity, organizer, favorites and recency. V1/V2 must first go
through the existing reviewed V3 upgrade. Merely reading, selecting or
deleting a row does not migrate or demote a catalog. V3-only readers reject
V4 even with no RDP rows; before consenting, preserve a separate quiescent V3
catalog if rollback is needed. V4 still supports strict VNC and the existing
external rows without conversion.

The distinct strict RDP record stores only canonical numeric address, TLS
SAN, lowercase CA DER SHA-256, nonzero leaf SHA-256, explicit view-only or
interactive choice, and one fixed-resolution preset. No username/domain,
credential, certificate DER/path, external runner, raw arguments, or stored
security mode; it supplies neither connection authority nor usage receipt.
The core decoder is feature-independent and inert. Creation/migration,
editing/duplication and saved-template launch have no GUI entry in this
slice. Later Windows-only UI must separately review the upgrade and record,
select a fresh matching public CA and confirm exact endpoint/leaf/summary;
a saved row never starts a socket or prompt. Existing strict TLS/NLA, fresh
credential and paint/input review gates remain unchanged.


### US keyboard layout request and actual Windows acceptance

The connector requests en-US (0x0409) for the already reviewed US semantic
Set-1 mapping. The pinned connector propagates that field to both GCC Client
Core Data and the client's Input Capability Set; its existing tests
`gcc_blocks_carry_the_configured_keyboard_layout` and
`input_capability_carries_configured_keyboard_layout` cover those projections.
The adapter test checks the actual authenticate-path configuration. No remote
layout guarantee is implied: a remote account or session may select or switch
layouts regardless of the request. Server input capability fields are not an
active-layout witness. The explicit input review reminds users to confirm both
layouts. Existing input eligibility, feature defaults, modifiers, IME and
clipboard remain unchanged.

Authorized Windows GUI acceptance only, with non-production accounts and an
isolated empty editor (no shell, command or other application): fix the local
keyboard to US. Connect with remote US and type the benign string `yz19` one
key at a time, record actual editor text and any unsupported gating. Repeat
with remote German QWERTZ, recording the same evidence, then deliberately
switch the remote layout across focus loss and explicit input rearm. Check
that focus loss disables input and no held key or queued input replays.
Record requested and actual local/remote layouts independently, before and
after each action. Exact `yz19` under confirmed US/US is the expected baseline;
German or switched-layout results may differ or be unsupported and do not
establish cross-layout correctness. Never infer the remote active layout from
the requested layout, a successful connection or server capability flags.
