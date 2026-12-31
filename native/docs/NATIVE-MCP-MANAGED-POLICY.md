# Native MCP managed HTTP policy and explicit bound manager (no UI or auto-start)

Fixed Tauri 98fb921 bundles stdio/HTTP/SSE **server**, loopback-only managed HTTP at 127.0.0.1 and mandatory bearer. See docs/plans/2026-09-29-mcp-loopback-only.md; src-tauri/src/bin/mxterm_mcp.rs:464–617,645–667,695–707,937–984,1043–1191; src-tauri/src/mcp.rs:436–518,1949–2023,2102–2197. Do not copy plaintext persisted token, process-name kill/reconnect, unauthenticated health probe, unbounded SSE queue, generated-but-unbound session ID, or arbitrary remote/local path/command authority. The original policy-only slice uses existing pinned Hyper Request/Method/URI/HeaderMap/StatusCode, serde JSON, SysRng/SHA256/subtle/zeroize, CancellationToken. That policy-only path has **no TCP listener, external process, actual catalog, SSH, command, auto startup, remote service or UI**. transport_bound=false is intentional; no readiness claim. The reviewed bound library below is a separate explicit entry and does not activate a default listener.

## Explicit lifecycle
- ManagedReview::new(NonZeroU16, intended_client, SnapshotReview) exact numeric 127.0.0.1 endpoint, intended client label and only complete immutable already-reviewed projection (no port-zero or remote alias). The label is for human review, not proof of which same-user process possesses a bearer. Show endpoint/label/full projection before approve(true) by trusted UI. RPC cannot create/widen grant. No hidden profile, credentials, key path or terminal output.
- Explicit approval yields unique ServiceOwner, matching Gateway, move-only BearerPresentation. 32 OS-random bytes (SysRng), base64url 43 bytes, SHA256 hash in bounded zeroizing storage; fixed-size digest subtle::ConstantTimeEq. Presentation reveal matches exact owner/generation/active grant, returns non-formatting BearerSecret; consuming disclose rechecks. No callback under policy lock, no raw token in persisted state/logs/Debug/Display/Serialize/argv/env. External client must hold its own approved capability; code cannot retract revealed copies. HTTP parser/library buffers cannot be promised zeroized; future adapter never logs headers. Token must not be disclosed until actual listener ready receipt matches reviewed endpoint/owner.
- capture_peer(actual_socket_peer) before header reading returns move-only ConnectionEpoch for exact 127.0.0.1 IPv4 and active generation. Future connector keeps cancellation during header reading, consumes proof only once with admit; an old accepted socket with even a fresh token after rotation is denied. Cross-owner proofs/permits cannot touch another gateway.
- ServiceOwner.rotate(expected_generation, explicit_approval) changes bearer and generation, cancels old generation/accepted sockets/requests, clears session/pending/old hash, no extension/regrant of same immutable snapshot's 10-minute expiry. Old presentation/secret/proof/permit can't release or reveal new generation; stale prepared response suppressed. Owner stop/drop atomically retires grant then discards state/cancellation even if mutex poisoned (admission never recovers poison). Gateway checks trusted monotonic lease deadline; actual listener task also must schedule deadline cancellation even idle. No automatic restart. Bytes already handed to writer cannot be recalled; transport must select cancellation and report uncertainty if needed.

## Strict HTTP policy
Header budget: 32 values/8192 bytes + URI ≤128; future actual Hyper parser must cap wire headers first. Every method, /health, unknown route and OPTIONS requires exact valid bearer before route/Host/Origin/session/body policy (resource limits and exact peer first). Fixed global per-service 120 heads/min; wrong/absent bearer failures 5 then exponential 5–60s backoff; valid auth clears failure streak, not count. One pending permit/response writer per generation, no queue. Future accepted socket concurrency separate.
- HTTP1.1 origin-form only; exact single Host "127.0.0.1:<reviewed port>", no localhost/DNS/absolute URI/query, Origin/Referer/cookie/Sec-Fetch, forwarded headers, upgrade/Expect/alternate token/transfer encoding/content encoding/trailer. No CORS wildcard. Strict single Authorization "Bearer <43-base64url>" (no query or alias). Parser must reject invalid framing, conflicting duplicate CL/TE before body.
- GET /health authenticated, no session/body, policy authorization/generation/transport_bound=false only. Future bound listener may report real worker readiness and exact nonsecret nonce.
- POST /mcp canonical JSON (also exact charset=utf-8 variant), Accept if present must permit JSON (no SSE-only), exact one decimal Content-Length 1..64KiB, no chunked/encoding/trailers in this subset. Admission returns opaque RequestPermit for exact body length, 3s monotonic deadline, cancellation. Body never read before grant; finish requires exact owner/gen/nonce/deadline/length then invokes actual strict MCP V1 codec. No direct executable calls.
- First POST without session id creates a session only on successful handshake transition; no-session other methods produce protocol error/deny without installing session. Initialize produces fresh 56-char id (epoch+monotonic sequence+16 OS-random bytes); exact single header thereafter. One session per generation; missing/wrong/old id generic unavailable. Same V1 initialized gate, typed unique request ids, input/output cap and only selected metadata. Optional protocol header must match old baseline 2024-11-05 (compatibility subset, not full latest Streamable HTTP). Notifications 202/no body; known protocol response 200/json; DELETE /mcp authenticated exact session no body revokes; new initialize fresh id. GET /mcp SSE and legacy /sse,/messages deferred.
- PreparedReply retains exact permit after serialization, body unavailable until authorize_write matches owner/generation/grant. AuthorizedReply rechecks current grant/permit on body and session id access, holds permit and connection cancellation until actual writer completion/drop. Static no-store, content-type JSON only when body, no token echo. Wrong/stale old drops can't release new permit. Future Hyper Body/connection task must retain AuthorizedReply through actual write completion, not drop when returning a Full body. Timeout/cancellation/error closes exact connection; no replay.

## Historical Hyper-server dependency blocker and intended acceptance
Pinned hyper 1.13.1 currently client/http1 only. Cached source Cargo.toml server feature requires optional httpdate ^1.0, absent native Cargo.lock and configured offline crate cache/index. Actual isolated cargo metadata --offline enabling exact pinned hyper http1/server failed exit101: "no matching package named httpdate found". No network fetch, lock changes or unsupported fallback occurred in that attempt. The Hyper-based listener remains blocked absent approved dependency acquisition. The later independently reviewed bounded strict mature-parser adapter below is not that Hyper server feature and does not acquire httpdate.

Historical proposed Hyper server approach: hyper::server::conn::http1::Builder (server/conn/http1.rs max_headers/max_header_size/max_buf_size/header_read_timeout/timer/keep_alive) with TokioTimer, 32 headers/8192 wire cap, short header timeout, half_close false, no keep-alive or pipeline, no invalid-header relaxation; numeric TcpListener exact reviewed nonzero port, actual bind/peer verification and readiness nonce, accepted sockets ≤8 try-acquire before spawn, one policy pending writer. Use http-body-util bounded collect only after RequestPermit with exact content length and timeout; reject trailers; whole connection/write deadline and per-generation cancellation, explicit stop/drop/rotate join, no automatic restart. No token/headers logged. Two actual synthetic localhost clients; port conflict, wrong Host/Origin/auth, duplicate framing/oversize/slow headers/body, stop exactly before auth/admission/writer, old accepted socket/new token, session delete/rate/rotation, late response cancellation. Real UI from already-open ProfileStore only exact selected row metadata with fresh CAS and explicit endpoint/client/lease review, no default sidecar repository/vault. Actual SSH/SFTP tools individually reviewed and synthetic-tested in separate slices; no production claim.

## Independently reviewed request-head parser experiment (no transport)

At the time of the pure experiment the production gate remained unchanged: no socket/listener, no ad-hoc full HTTP
server or alternative live activation. This isolated source experiment adds a
direct edge to the **already locked/cached** mature parser `httparse 1.10.1`
(MIT OR Apache-2.0, license texts bundled); no Hyper server feature,
httpdate, new version, download, or external transport. Unlike the fixed Tauri
parser (mxterm_mcp.rs:818–891), it preserves multiplicity before conversion to
the existing Hyper request type, rejects malformed framing, and cannot read
body or socket itself. It is not a general HTTP/1 implementation or complete
MCP transport. At that stage no production path called it.

`mcp_head_experiment::HeadCollector` accepts exactly one byte at a time,
maximum 8192 wire bytes including CRLFCRLF, and never intentionally reads past
the head. The caller must stop on Complete; providing any later byte poisons the
collector. EOF/incomplete/over-limit/invalid requests cannot be reused. The
strict wire subset rejects bare LF/CR, leading empty lines, obsolete folded
headers, tabs/non-visible bytes, malformed request line, HTTP/1.0, extra header
values and any duplicate header (case-insensitive), and paths other than exact
origin-form /health or /mcp (no query/fragment/authority/encoding aliases).
`httparse` default config is not relaxed and its consumed length must equal
the complete head. Exactly one numeric Host matching the explicit nonzero
127.0.0.1 endpoint is mandatory. Browser/proxy/forwarded/alternate token,
transfer/content encoding, TE/trailer, Expect/Upgrade headers fail closed;
decimal Content-Length (if supplied) is bounded to 64KiB and non-POST must be
bodyless. Ordinary space OWS trimming by httparse is allowed. The collector
zeroizes its bounded raw storage and marks converted headers sensitive; the
HTTP library's internal allocations are not promised zeroized.

The result is only a parsed `Request<()>` for existing `Gateway::admit`.
Raw syntax/framing rejection is before admission, not an authentication or
permission check; validly parsed requests still require Gateway's exact
generation/peer/bearer/rate/route/session/media/body permit and the existing
RPC codec. No body length permission comes from this experiment. The separate
pure bridge fixture checks unauthenticated denial and authenticated policy-only
health (`transport_bound:false`). Future listener design, if independently
approved, still requires actual bind/ready-before-disclosure, timeout/cancel,
concurrency, exact body and bounded writer receipts, no keep-alive/pipeline,
no SSE, and synthetic TCP lifecycle tests. Cannot claim to detect bytes that
arrive after a completed first request; only never dispatch a second request
on that connection. That pure slice creates no listener, reads no data and discloses no real token; the separate explicit bound manager below is the only reviewed library listener entry.

## Test-only actual synthetic loopback transport experiment

`mcp_loopback_experiment` is compiled only with `cfg(test)`. It uses
the existing Tokio TCP stack and the pure mature request-head adapter above;
it introduces **no production listener API, feature, dependency or activation**.
Synthetic fixtures alone obtain an OS-assigned 127.0.0.1 port, then create the
exact nonzero reviewed endpoint and frozen synthetic metadata grant. Only after
that test bind succeeds is the one-shot synthetic bearer revealed. No real
catalog, credential, client or SSH/remote tool is involved; production health
continues to report `transport_bound:false`.

The test listener owns at most eight accepted socket tasks (excess peers are
closed rather than queued by the adapter). It captures the actual peer and
policy generation before reading one head octet at a time, with a 2-second total
synthetic header deadline. Any parse/admission failure closes the socket
without draining or replying with sensitive data. Only an existing Gateway
permit authorizes an exact bounded body read, with that permit's 3-second
absolute deadline and cancellation; premature EOF or rotation discards it.
An authorized reply retains its permit during actual bounded response
header/body write, flush and write-side shutdown (3-second total synthetic
deadline). Static HTTP status/framing, Content-Length, Connection: close,
Cache-Control: no-store and only policy-generated session IDs are emitted.
The adapter never parses the next request; TCP may already contain tail bytes
and previously written response bytes cannot be recalled. It does not retry
or infer acknowledgement from a partial write. As a deterministic test seam,
one fixture pauses immediately after actual response-header IO to prove the
permit remains held and revocation prevents writing the body; this is not a
claim to reproduce OS socket backpressure.

The listener checks the actual lease deadline and uses a 20 ms policy status
poll for listener-lifetime retirement in this isolated experiment (existing
generation cancellation independently stops accepted workers). On retirement
it drops the listener, cancels and joins all its own tasks; rotation leaves the
same synthetic listener but retires prior-generation sockets. Real TCP
fixtures exercise auth-before-body, strict headers and one-request closure,
exact JSON-RPC session/selected metadata, slow header/body deadlines, old
accepted socket rotation, incomplete and rotating bodies, capacity, idle
stop/join, and partial writer stop. At this test-only stage a future production listener still needed
independent architecture/authorization, bound readiness and event-driven
lifetime review, actual platform/GUI acceptance, and no production descriptor
or disclosure before explicit local approval. This does not implement SSE,
external clients, remote MCP tools or a production health attestation.

## Explicit bound numeric-loopback manager (library only)

`mcp_managed::bound::BoundService::start(review, approved)` is an explicit
trusted-caller API in an entered Tokio I/O/time runtime; there is still **no
GUI, default startup, external process/real-client integration, actual
ProfileStore access, SSH/SFTP remote operation, SSE or public/LAN bind**.
No code path starts the service automatically. It reuses the verified strict
httparse request-head adapter and existing Gateway/JSON-RPC/immutable metadata
grant. This is independent of the blocked Hyper server feature; no httpdate,
new package version, network dependency download or general HTTP implementation.

- The reviewed port is nonzero numeric IPv4 127.0.0.1 only. Decline returns
  before bind. Reuses locked `socket2 0.6.7` (direct edge, all feature for
  Windows `SO_EXCLUSIVEADDRUSE` before bind and readback). No reuse
  address/port, alternate port, DNS, retry or remote bind. Socket2 sets
  close-on-exec/non-inherit on new sockets. The exact actual local_addr is
  checked before moving the listener to the worker.
- Start waits at most 3 seconds for an actor-owned readiness one-shot, with a
  functioning Tokio I/O/time driver. The policy grant/digest is created only
  after successful bind, but the move-only BoundPresentation is returned only
  after the actual actor marks its private Arc-identity transport marker ready.
  Bind/entropy/runtime/readiness/cancel failure returns no bearer; dropping
  a pending start retires and cancels that worker. A late readiness message
  cannot disclose a token. The separate pure policy approval remains
  unchanged and cannot attest a listener. The public bound handle exposes no
  raw ServiceOwner or Gateway.
- Bound-only private peer capture takes an actual TcpStream, checks exact
  local_addr and loopback peer_addr, and attaches the same non-forgeable
  transport marker to the accepted generation before reading any bytes.
  Raw policy-only capture is rejected for a bound control. Health and
  PolicyStatus report transport_bound=true only with that marker actually
  Ready and the current live bound grant; pure policy remains false. This
  is bind ownership, not client interoperability, external-client health,
  remote tool support or delivery acknowledgement.
- Actual adapter caps accepted tasks at 8 and uses a small backlog. Single
  request, 2 s head, 3 s permit body, 3 s writer, exact Host/Origin/auth,
  body only after Gateway admission, no keep-alive/second request/retry.
  Parse/admission error closes without sensitive response. Writer holds the
  actual AuthorizedReply through header/body/flush/write-side close. Stop
  may interrupt partial IO; already written bytes are not recallable and a
  prefix never proves acknowledgement. This strict subset is not a full
  HTTP/MCP implementation.
- Lifetime cancellation separate from token generation; rotation cancels
  old accepted sockets/promises/session but leaves same exact ready listener
  and original 10-minute lease. Every token reveal/disclose rechecks live
  bound phase, owner and generation. Actor holds a real absolute lease timer
  and a pre-spawn RAII guard (also retires on unexpected loss); no status
  polling needed. Retire clears readiness before socket release, cancels
  all tasks. Explicit async stop waits for actual actor and child task joins
  and returns an exact endpoint/exit receipt, or join failure without a
  false receipt. Drop immediately revokes/cancels but does not claim a join
  receipt or block on GUI join; caller must keep its Tokio runtime driven
  until cleanup. OS TCP TIME_WAIT may delay rebinding after real connections;
  no reuse bypass is added. Same-port rebind tested on a stopped listener
  with no accepted sockets, port refusal after active worker stop.
- Real synthetic localhost fixtures cover decline/port conflict, competing
  socket reuse, actual authenticated bound health, denied raw peer capture,
  old accepted/partial body across rotation, wrong owner/old secret,
  pre-ready abort/timeout and late receipt, actual bound metadata handshake
  and tool list subset, partial writer cancellation, owner Drop/idle closure, real cap/deadline
  enforcement, lease timer branch (test-only shortened actor deadline), task abort without
  false join, and explicit exact-port rebind. The actual workspace tests and
  native Windows/macOS/Linux acceptance must be checked before shipping GUI.
  No real catalog/credential/remote service was accessed for these fixtures.

Future caller/GUI must separately implement fresh exact ProfileStore review,
explicit endpoint/recipient/metadata scope, masked one-shot disclosure after
ready, current handle status, rotation/stop acknowledgement and app teardown.
The 2024-11-05 metadata subset only remains; do not advertise the eight
unimplemented remote-operation tools, full Streamable HTTP or legacy SSE.

## Manual profile-panel UI and owned runtime worker

The manual local MCP entry is separate from the offline snapshot/export
button. It accepts an explicit local client label, numeric nonzero port
(fixed 127.0.0.1), and 1–64 user-selected saved SSH rows. The full redacted
projection is displayed before a separate Start confirmation. No startup
setting, saved bearer, remote endpoint, default catalog exposure or new
MCP tool capability is installed. The catalog projection is identical to
the offline metadata field scope. The existing ordinary catalog lock and
exact V5/V6 content/revision comparison are reused before bind, after bind
before ready receipt, and before disclosure or rotation. These are fresh
checks of the reviewed frozen snapshot, not a continuously synchronized
catalog or atomic claim about later external edits.

The worker owns one dedicated driven current-thread Tokio runtime and
BoundService, with a cap-one command/event channel. Start is explicit
only. Later catalog checks execute outside the driven runtime; even a
blocked local file check cannot prevent the listener from observing
cancellation and actual stop. Final worker receipt waits for the local
checker/runtime thread to retire (local OS file IO has no strict
cancellation deadline). The core UI-facing Worker joins only finished
threads; stop is an independent cancellation path even if a command is
pending. Full/disconnected receipt channel closes, never blocks the
listener actor. Ready receipt contains exact endpoint/generation/deadline
and never a bearer. The worker holds move-only BoundPresentation until
deliberate Copy; it returns a move-only BearerSecret, not raw text.
The profile panel must still check exact task/request generation,
window/pane/context/ticket, active focus and unexpired ready state before
its sole explicit clipboard disclosure. Core BearerSecret checks live
transport/generation again. No automatic clipboard write, raw token field,
stdout/history/log/argv/environment/persistent token. OS clipboard may
retain or expose a copied bearer; copying is one-shot per generation,
rotation explicitly revokes old token/session without extending lease,
and copied metadata cannot be recalled.

Before review/start readiness and during Copy/Rotate, actual window
deactivation invalidates the action, including deactivate/reactivate
before a polling tick. Ready with no pending sensitive action may survive
ordinary app focus loss so the user can paste into their intended local
client. Hidden profile panel/changed tab/pane/files context/close epoch
retires the original service. Pending or stale receipts never restore a
retired UI. Window close requests revoke and wait for the owned worker
receipt; explicit stop reports actual endpoint/join outcome, not
optimistic cancellation. No real MCP client, actual credentials, remote
tool or production account were accessed for synthetic validation.
