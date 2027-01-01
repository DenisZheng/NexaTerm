# Native encrypted WebDAV backup UI

> **V1 remote publication is disabled in the native product.** A real owned
> loopback Apache WebDAV test demonstrated lost-update races despite conditional
> PUT and an expired LOCK lease; V1 does not provide universal atomic CAS.
> **原生 V1 WebDAV 远端写入已停用：条件写入及锁租约不能保证原子提交。**
> Read-only remote restore and local encrypted-file export remain available.
> Do not try to bypass this gate or use the historical publish sequence below.

Connections → **加密备份** → review V6 portable metadata → use the local
encrypted-file export. For remote restore, Connections → **WebDAV 加密恢复**.
The local and remote flows share the same authenticated DTO review, explicit
host-pin/auth/local key choices and one whole-catalog CAS. No Tauri protocol 2/3
compatibility, credential backup, automatic sync, saved account, login,
unreviewed command, or local private-key read.

## Explicit destination and authentication

The target draft starts empty. Enter a canonical HTTPS root URL (numeric
loopback HTTP only for explicit local tests), a 1–64-byte restricted ASCII
collection identifier, and choose anonymous or Basic explicitly. Basic requires
a username; no URL credential, query, fragment, path injection, proxy or
redirect. A pure local review computes the actual independent namespace
`nexaterm-native-profile-backup/v1/<collection>/manifest.json`, showing the
canonical target before any network request. Directory creation/discovery is
not part of this UI; pre-provision the independent manifest/object directories
on the service. If absent, the transaction stops with the actual server error.
No automatic MKCOL, delete or garbage collection.

Every explicit network action consumes a distinct masked service password
for Basic (or explicit anonymous consent). Password fields are masked, context
menu disabled, bound to the current operation nonce; no unfinished IME
composition, one-shot move to the typed core credential, clear on submit/cancel
or retirement. The Basic username is held only in the current reviewed scope;
no password cache, logs, previous-password reuse or anonymous fallback.
The historical core-only publication sequence requested three separate service inputs for object-create PUT,
readback GET and manifest-commit PUT, checked against the exact scope before
the first socket. This matches the existing one-request credential contract.
The independent encryption passphrase is never the service password by design;
the UI explicitly warns against reuse.

## Historical publish sequence (core/synthetic tests only; disabled in product)

The following describes retained protocol code, not an available UI workflow.

1. Local metadata selection and review are shared with the local encrypted
   backup. Review canonical destination, type independent backup passphrase
   twice, confirm exact source V6 CAS, and perform background KDF/encryption.
   The result is fresh typed **SealedPortableMetadata**, not raw DTO bytes.
2. Explicitly send one manifest observation GET with one-shot service input.
   Display a 404 missing result or the observed immutable snapshot ID, exact
   strong ETag, size and SHA256. No write in this phase.
3. Prepare the typed publication plan from that exact observation and fresh
   sealed payload. Show both precise object and manifest URLs, observed
   prior ETag (or create-only), new ciphertext hash and length, and the three
   independent service inputs. Historically only the final explicit action admitted publish; the current product
   rejects publication before service credentials or a worker can be started.
4. The shared transaction sends create-only object PUT, validates actual full
   object GET and hash, then sends conditional manifest PUT. No overwrite of
   published objects. Exact server receipt is reported as accepted, condition
   rejected/conflict, or possible/unknown effects at the real stage. Lost
   response, cancellation after dispatch, malformed reply, 412, or hash failure
   never trigger automatic re-observation, retry, or object cleanup.
   The user must explicitly acknowledge the retained receipt. Unknown outcome
   resolution is a fresh explicit observation only, not re-sending a write.

## Download and restore

Explicitly review the remote target and send one manifest GET. Only an observed
valid nonmissing manifest with exact strong ETag produces a downloadable
immutable URL. Display its snapshot ID, byte count, SHA256 and ETag. Another
explicit click with fresh service input requests only that object. Full bounded
transport size/hash check, then structural ciphertext envelope validation,
return only **UntrustedPortableEnvelope**. The transport hash does not prove
AEAD authenticity. Enter the independent backup passphrase for background
authentication/decryption of the exact downloaded bytes. A wrong password,
tampered or unsupported envelope leaves the local catalog untouched; no
automatic network repeat. Successful strict DTO parse enters the shared local
import review with the snapshot URL/hash/metadata as source label. All rows
remain unselected, blocked routes/credential binding stay blocked, independently
verified exact host pin, chosen local auth/key path and duplicate confirmation
are required; existing V5 needs a separate explicit upgrade and missing
catalog explicit initialization. One reviewed full-catalog CAS saves only new
entries with no overwrite or auto login.

## Worker and receipt lifetime

The workspace has one bounded type-specific task slot. A dedicated one-shot
thread/Tokio runtime owns exactly one Observe or Download task and move-only
inputs in the current product; the retained Publish task is core/test-only. The GPUI thread polls only explicitly admitted active work;
no timer initiates any request. Monotonic task ID, precise workspace/pane/
visibility/close context and stage nonce reject stale callbacks. The worker
slot remains occupied through runtime shutdown and until exact terminal result
is consumed; no second operation while an earlier worker is active or its
receipt is unconsumed. Window/pane/visibility retirement cancels in-flight work;
reads cannot transition from a revoked result to download/decryption;
publication retains its outcome even if the original context is retired.
Window close must wait for the active worker and user acknowledgement of a
terminal receipt; force process termination cannot guarantee a receipt.
No task holds a plaintext metadata backup or user credential after core
consumption. Password masking/cleanup is best effort, not RAM confidentiality.

Historical and current synthetic local TCP worker tests cover exact target construction before
network, single-task admission, observe/publish/download roundtrip, stale task
ID, active read cancellation/no retry and lost manifest reply retaining unknown
receipt. Existing WebDAV transport/opaque/typed encrypted core and portable
AEAD/import regression remain required. Actual GPUI fileless remote
interaction, platform TLS/network behavior and real WebDAV service acceptance
are separate; no actual user profile, credential, or remote service used.
