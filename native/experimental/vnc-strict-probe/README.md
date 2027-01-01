# NexaTerm native VNC session adapter (standalone, not enabled in the app)

This package is the deployable boundary candidate distilled from the strict
X509Vnc/Raw fixture. It deliberately remains a standalone Cargo workspace
under the earlier experiment directory. It neither modifies the main native
workspace/lock nor enables a production connection route. In this build,
only exact already-connected numeric loopback TCP is admitted. Tests own
direct loopback peers and ephemeral in-memory CA/leaf keys. A localhost
proxy is not proven absent by address checks alone; the actual product
connector must be independently reviewed before remote admission.

## Public session boundary

Only `session_adapter` exposes the session worker. The original
`raw_handoff` is internal; pre-auth/first-frame fixture entry points are
compiled only for unit tests. No API dials a server, exports TLS/VncClient,
accepts a saved credential reference, reads a password store, auto-reconnects,
or supports clipboard, remote input replay or arbitrary wire messages.

1. Present `EndpointReview` to the person: exact numeric SocketAddr, exact DNS
   or IP certificate identity, SHA-256 fingerprints of the supplied trust
   anchor DERs, and ViewOnly or Interactive access. Nonempty bounded explicit
   trust only (32 anchors, 64 KiB each, 256 KiB total, no duplicates).
   An IP SAN identity must match the reviewed IP; DNS identity is distinct
   from the numeric address and is not looked up here. Confirm only after the
   current actual review action. Calling `confirm` is an application-level
   boundary, not independent evidence of a human click.
2. `SessionOwner::begin_attempt` reserves the exact owner channel, generation,
   nonreused attempt and move-only review. The caller supplies an already
   connected TCP stream. Its exact peer address must match the review; this
   build also refuses all non-loopback local or remote endpoints before any
   RFB traffic. A stale failure or joined session cannot clear a newer attempt.
3. RFB 3.8, VeNCrypt 0.2, only X509Vnc (261), maximum 32 modes/subtypes,
   reject duplicates and downgrade. Strict stock rustls chain/validity/SAN
   checks using exactly the explicitly supplied trust anchors, ring provider
   TLS 1.2/1.3, no unsafe verifier or system trust fallback. No raw remote
   diagnostics, identities, certificates or credentials in error/log output.
4. Only verified TLS triggers one one-shot `CredentialReview` containing
   the same endpoint/identity/anchor fingerprints/access and sanitized
   TLS proof. Integrator must display the review and collect new manual input
   at this point, not capture or read a stored secret before TLS. The API
   cannot prove what an arbitrary caller captured in its callback; it has no
   credential persistence or retrieval path itself. `VncPassword` consumes
   1–8 printable ASCII bytes via `Zeroizing<Vec<u8>>`, no truncation, trim,
   Unicode split, Clone/Debug/Display. Standard pinned RustCrypto DES
   bit-reversed VncAuth only inside verified TLS; legacy challenge is not
   strong standalone authentication. Only security result 0 permits the
   exact same private TLS stream into the worker. No retry/rebind.
5. Owner retirement/cancel select and explicit checks before/after the
   credential callback, before challenge/response and subsequent auth I/O
   prevent a callback synchronously returning after retirement from admitting
   a new response. A previously begun partial write cannot be recalled;
   no replay or other-owner delivery. Cooperative provider must not block the
   runtime. Post-auth token is immediately consumed by the worker; no public
   token can be retained past its bounded handoff window.

## GPUI integration contract (not implemented here)

* Bind one `SessionOwner` to the actual pane/view lifecycle. Drop or advance
  generation on replacement; exact same-generation attempt is additionally
  identity-bound. Explicit cancel can clear the current reservation, but
  async completion must use `release_failed` or `release_joined` for the
  exact old stamp, never unconditional cancel.
* On a UI tick, `NativeSession::poll_frame` transfers an owned latest RGBA
  snapshot. No async I/O, blocking mailbox acquisition, or image copy on
  this path. Worker converts the bounded BGRA working frame to RGBA in its
  one publication copy; alpha is 255. `FramePoll::Empty` is not authorization
  to retain stale pixels: always call `frame_is_current` at actual display,
  and clear the texture on false/Retired. Try-lock contention is fail-closed.
  This API is not lock-free across every watch-channel primitive or atomic
  revocation of a paint already executing elsewhere. Retain at most one
  owned snapshot and cap host/GPU copies separately.
* First image needs complete unique pixel coverage; incremental rectangles
  update only the existing same-size base. Hard max 2048×1200 = 2,457,600
  pixels = 9,830,400 bytes/frame, plus coverage bitset and independently
  bounded decoder/transport. Working + old mailbox + new snapshot <=3 full
  frame buffers inside worker; host retained image is separate; no history.
  Bounded RGBA conversion is included in absolute publication deadline.
* One initial nonincremental frame request; subsequent incremental refreshes
  only after full update plus 125 ms gap, <=8/s locally, one outstanding.
  After initial coverage a static screen may remain dormant until the fixed
  30-minute absolute session lease. Ordered Raw first-byte marker precedes
  rest-of-header/payload, including empty updates; unsupported kinds rejected
  before body. Absolute update deadline = first RFB type byte consumed by
  decoder +5s, capped by overall lease; initial request also retains its
  original 5s admission limit. Input/drip cannot extend it. Marker timestamp
  is decoder consumption of authenticated RFB, not a physical network
  arrival timestamp; bounded bridge may prebuffer. No RFB request IDs,
  so no cryptographic attribution of peer responses.
* Interactive access requires a current owner and exact current image for
  each typed explicit keysym/down or pointer coordinate/button action.
  One queued + one in-flight request, absolute 250 ms per input; same owner
  and deadline checks at actual wire-write admission. Worker compares the
  queued witness's exact sequence with its latest published frame before
  wire admission (publication and input writes are on the same sole
  worker). Ordinary pointer bits are restricted to 0x07; a typed single
  directional Wheel request uses two sequential mature pointer messages
  (8/16/32/64 then zero, same coordinates, one request/receipt/deadline).
  No replay or synthesized release if the second message fails. `ManualReceipt::poll`
  is nonblocking, one terminal observation; WrittenLocally only after local
  write+flush, not proof of remote execution. Unconfirmed is never replayed.
  ViewOnly cannot admit any input. No clipboard/macros/paste/keymap/focus
  release integration; GPUI must validate actual manual interaction/focus
  and implement safe key/button-release UX without sending to stale owner.
* `request_stop` revokes reads/input before trying mailbox lock; no blocking
  wait for worker. Call `join`/ `shutdown` off the UI event loop. Actual app
  worker JoinHandle and both strict fork joins+lease drain under absolute
  cleanup deadline are tracked separately. Only NoDecoderStarted or Joined
  cleanup plus actual app worker return permits `release_joined`.
  Unconfirmed cleanup requires explicit owner action, not automatic
  reservation release or reconnect. Drop requests stop but is not join
  proof. One partial already admitted write cannot be revoked retrospectively.

## Separate opt-in reviewed direct entry

Default features remain empty. `SessionAttempt::start(stream, provider)`
still admits only exact supplied numeric loopback sockets, even when the
feature is enabled. `reviewed-direct-dial` exposes a *separate* entry:
`SessionAttempt::start_reviewed_direct(provider)`. It takes no socket,
connector, alternate target, host resolver or fallback. The endpoint,
independently selected DNS/IP SAN identity, explicit DER CA roots and
SHA-256 fingerprints, and ViewOnly/Interactive access come from the
consumed move-only positive EndpointReview. No DNS lookup occurs in this
transport; an explicitly reviewed DNS SAN can be paired with a numeric
SocketAddr. An IP SAN must match that address. Reject unspecified,
multicast, broadcast, v4-mapped IPv6, hidden nonzero flowinfo and port 0.
IPv6 scope IDs are part of the reviewed SocketAddr/peer equality; real
IPv6 scoped interoperability has not been validated.

The host must reserve a pane/attempt only on a current positive Connect
action, then immediately start this future (no saved review token, no
background auto-launch). One absolute 15-second deadline starts at
begin_attempt, covering time before first poll, exactly one
TcpStream::connect(SocketAddr), peer-address check, RFB 3.8/VeNCrypt 0.2
X509Vnc strict selection, TLS verification, cooperative manual credential
review, challenge/response and SecurityResult. The same deadline also caps
the already stricter 2s worker-init/handoff window; the existing first
complete image deadline, strict update bound and 30-minute session lease
remain separate. A valid auth receipt is not evidence the worker has yet
initialized or delivered a frame.

The unique owner ticket/attempt watch and synchronous ready-result checks at the
transport stages prevent a retired attempt from moving on. Biased owner
retirement select wakes pending connect/handshake/provider, and exact
generation checks occur before dial, after connect, before greeting
read/reply and each security selection write, before/after TLS, before
provider and after its ready return, before/after challenge and response,
and before worker handoff. Fresh rustls verifier/config; no resumption,
early data, client cert, trust-on-first-use, platform root augmentation
or override. TLS identity/chain/validity failure invokes zero callback.
FnOnce password closure receives only the verified review/proof; UI must
show a new masked one-shot dialog bound to the exact live pane/attempt,
never read a saved secret or persist/capture it in advance. Expiry or
owner retirement drops the future and closes its owned stream; the UI
must independently clear its dialog/input and must never deliver a late
result to another pane. A cooperative callback cannot be forcibly
preempted while running synchronous code, and already-admitted kernel/TLS
bytes cannot be recalled: no claim of atomic remote cancellation. No retry,
reconnect or saved password; exact failed-attempt release remains explicit.

This is only the strict secure direct mode, not the full Tauri VNC security
mode matrix. RFB 3.3/3.7, None, legacy unencrypted VncAuth type 2,
anonymous-TLS, X509None, other VeNCrypt subtypes and unverified/insecure
peer options are NOT supported by this route. Do not silently migrate the
external-runner template to this mode or claim legacy interoperability or
full feature parity. Current native external profile lacks explicit trust
anchor/identity review; actual GPUI Connect dialog/credential lifecycle,
host-side address resolution and positive review policy, native build
integration and authorized real-device server tests still need work.
Feature is off by default even in the GPUI bridge and installs no launch
route. No actual external host was accessed for this patch.

## Pin and packaging gate

Mature decoder lineage: NyaTerm helper uses
`nyakang/vnc-rs@76c47c318a57a334bdb3d2110833899b2aee9351`.
Exact reviewed root-stacked strict Raw/worker join/input/timed-idle fork tree:
`85f8aa2e42b4da5a244ae89f4aed0da1f64749ac`.
This source-only portability candidate uses the repository-relative,
unpublished vendor `../../vendor/vnc-rs` rather than a sibling checkout.
Its library source is byte-identical to that exact audited fork tree;
the only manifest adjustment is `publish = false`. The vendor provenance,
exact source manifest and upstream license notices are in
`native/vendor/vnc-rs/VENDORED.md`. A Cargo.lock path entry alone still
does not pin mutable bytes; verify the actual source manifest and audited
tree before use. Retain upstream notices:
`LICENSE-MIT` blob a0f844cfd5a6e0e7c355ac4c30d7a1217d19fbf1, SHA-256
b105d2982ff9299c0935d2270b8b9e0d11b7f5a8d89ff6e38a2363d6357fb16b;
`LICENSE-APACHE` blob f49a4e16e68b128803cc2dcea614603632b04eac, SHA-256
43070e2d4e532684de521b885f385d0841030efa2b1a20bafb76133a5e1379c1.
No dependency assets, example media, binaries, certificates or secret
material copied into the vendor relocation. All reviewed Rust source and
synthetic tests are preserved.

Standalone lock retains exactly 143 package identities (old package name
renamed, all other name/version/source/checksum/features lock records
unchanged); direct sha2=0.10.9 for exact DER review fingerprints was already
resolved transitively by the mature fork. No newly resolved package.
Existing exact pins: des=0.9.0 + zeroize, zeroize=1.9.2, rustls=0.23.49
ring/std/tls12, tokio=1.54.2, tokio-rustls=0.26.6, rcgen=0.13.2 runtime
test-only synthetic keys, no OS trust store. Before main integration audit
the actual enabled dependency graph/feature set and notices (including
platform-specific/transitive licenses and decoder assets), copy only
authorized required source/notices, require reproducible source tree,
then explicitly regenerate/review the main lock. No claim of package-ready
license audit merely from MIT/Apache labels.

## Verification

Standalone commands:
```sh
cargo metadata --locked --offline --format-version 1
cargo fmt --all -- --check
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
cargo test --locked --offline --features reviewed-direct-dial
cargo clippy --locked --offline --features reviewed-direct-dial --all-targets -- -D warnings
```

Preserves the source tests of strict TLS/one-shot auth/first frame/bounded
persistent timed Raw/input (prior exact 43 app tests, prior exact 11 fork
strict tests; this source candidate requires actual rerun). New adapter
fixtures cover invalid endpoint/identity/root review; exact socket mismatch
and stale failure release; verified credential review and RGBA/manual wire
receipt/current image; wrong SAN with zero callback; synchronous owner
cancellation during callback before returning a password, zero response;
ViewOnly input rejection/retire. Added actual synthetic wire tests for
  paired Ctrl/letter release and four directional wheel pulses, invalid
  ordinary wheel bit / outside coordinate rejection, worker stale queued
  witness rejection before either half, and exact owner retirement before
  worker claim. No arbitrary compound macro input. Feature-gated actual synthetic numeric
loopback self-dial tests add same TLS authenticated Raw worker/frame/witness/
stop, wrong SAN or CA zero callback, legacy plaintext rejection, retired or
expired reservation zero dial, incomplete greeting deadline, revocation
while awaiting greeting, synchronous generation change inside credential
callback with zero response, and shared deadline for pending credential
callback. No real host or production credential.

Remaining: GPUI host setup/lifecycle/real interaction tests, reviewed direct
connector platform/remote interoperability and certificate-selection
UX/trust policy, session/pane lifecycle/close tests incl physical OS,
interop with actual supported servers on Windows/Linux/macOS, product
lease/rate tuning and complete Tauri compatibility feature matrix. RFB
security mode remains intentionally restricted to verified X509Vnc + Raw;
do not count as general VNC parity or publish as a release.
