# Private one-shot monitor approval broker model (not a tool)

This slice implements a `cfg(test)` private model for the next live
monitor bridge. It exercises **actual existing** managed Gateway
authentication, typed permit/header/session admission, pending nonce,
revocation/rotation/lease, cancellation and exact RequestPermit lifetime,
but only with the synthetic policy grant (no listener). The typed RPC
key grammar is shared with the existing protocol codec. No code registers,
advertises, executes or serves `server_monitor`.

A reviewed local model scope includes a private pane-incarnation identity
and selected-row witness, exact window/tab/pane and connection generation,
files context/close epoch, selected stable ID and catalog revision.
The same numeric IDs are not sufficient to substitute a new incarnation
or row. Future actual Workspace adapter must verify full SavedProfile
equality and V5/V6 whole-catalog witness, exact live connected direct pane,
active interaction/focus and actual BoundService owner/readiness. No
profile or credentials are stored in this synthetic broker.

- One explicitly selected metadata row in the authenticated grant.
  No other row, malformed RPC ID, wrong MCP session/service or mismatched
  permit generation can claim the operation. Future real deferred protocol
  decoder must first consume the validated typed unique JSON-RPC ID and
  reject extra args (this model is **not a second protocol decoder**).
- One valid request consumes the reviewed grant, retains the actual
  RequestPermit through inbound approval, fake dispatch, exact typed result,
  final local approval and move-only writer loan. No second request, queue,
  duplicate callback, retry or grant reset by token rotation. Wrong old
  callbacks are inert, true scope loss fails closed.
- Before dispatch, require explicit affirmative local review and current
  exact active owner, visible connected pane and clear interaction. After
  dispatch, accept only an exact typed `remote_exec::Outcome` paired with
  the fixed probe's move-only PendingProbe. No cached metrics or untrusted
  raw JSON. Decline/no-admission/cancel/failure retire the grant; an admitted
  request means **possibly run**, not proof of remote execution. Trusted
  explicit no-run outcome can refine that conservative receipt.
- Separate exact returned normalized JSON review and explicit approval.
  The move-only reply loan retains the old original permit during fake
  bounded writer callback, never releases a later rotated permit, and
  rechecks scope/owner/generation/session/lease before giving the exact
  original RPC ID and approved bytes to the sink. Indeterminate writer
  receipt does not authorize retry.
- Actual service and local cancellation tokens/deadline are carried by the
  fake operation gate (45 seconds total, clipped to existing lease).
  Revocation/stop/client cancel/expiry during or after dispatch suppress
  late disclosure and preserve possibly-run. Policy mutex is never held
  across fake dispatch or writer callbacks. Future real async worker must
  actively select both cancellation tokens/deadline and drop actual ExecTask,
  and retain the permit through actual header/body write/close.

The broker is intentionally compiled only under tests until a real bound
deferred Gateway and exact Workspace adapter exist. Tests invoke no actual
socket, local shell, remote command, clipboard, credentials or user data.
No production fake tool availability.
