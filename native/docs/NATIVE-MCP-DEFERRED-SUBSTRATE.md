# Private production deferred response substrate (no exposed monitor tool)

This is the narrow reusable transport stage below any future reviewed
Workspace executor. The existing metadata-only bound start **always**
passes no monitor grant. A private synthetic test hook alone can create a
capacity-one local request lane and an explicit selected-row monitor offer.
No public setter, constructor, schema advertisement, settings, recipient
expansion, command queue, SSH, remote data or user UI is added. Public
Gateway.finish, stdio and offline snapshots remain metadata-only.

The actual existing strict Session codec consumes typed unique JSON-RPC
IDs and lifecycle state once. Under a current private exact ready-bound
marker and an explicitly installed selected-row offer only, exact
`tools/call` + `server_monitor` + a single selected `connection_id`
may return a typed deferred call instead of immediate bytes. Notifications,
unknown/unselected IDs, malformed/duplicate requests, extra arguments or no
offer never reach the decision lane. There is no second JSON parse, raw
client body, arbitrary command, credentials, reply JSON or synthetic
permission flag transferred to it. Even the private synthetic fixture
does not list server_monitor in tools/list or announce SSH functionality.

The deferred path releases the existing Gateway state mutex **before**
moving the original authenticated RequestPermit, claiming one private
generation-bound operation, or handing it to a bounded capacity-one
request/oneshot decision path. An accepted request consumes the one-shot
grant permanently, even on a failed or declined local review. A move-only
private request and reply share exact binding identity (generation,
nonce, session, selected row and absolute deadline); the decision may
carry only the fixed monitor probe's `ApprovedSnapshot`, or an unavailable
result. An approved snapshot is still synthetic in these tests. A future
trusted Workspace adapter must prove actual pane incarnation/generation,
full catalog/selected row, live request ownership and approve the exact
operation and result; this substrate alone does not do that.

The deferred response holds the **original** cap-one permit through the
actual writer. The exact existing permit cancellation token is also the
per-request local cancellation capability; revocation, client cancel,
rotation or stop suppress late decisions. A private response deadline
(maximum 45 seconds total, clipped to actual service lease) follows the
permit through prepare, authorize and both header and body write; normal
metadata keeps its old body and 3-second writer limits. No mutex across
await, queue send, permit drop or write. One byte or EOF while waiting
cancels (strict one-request connection; half-close is conservatively
treated as abandonment). No standard cancellation notification or SSE,
no retry, no scope growth. Once partial header/response bytes have been
sent they cannot be recalled or claimed delivered.

Actual synthetic loopback tests prove the strict decoded original ID,
one-shot typed approved response, no catalogue exposure, malformed/extra/
wrong-row/duplicate/notification rejection, abandoned local review,
disconnect/cancel/rotate/deadline while waiting, and actual deferred
writer cancellation/rotation/deadline after header before body. Existing
managed, strict codec and policy-only fixtures retain their behavior.
No actual monitor operation or other remote command was run. The next
reviewed executor integration is separate, not claimed complete here.
