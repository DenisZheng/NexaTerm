# VNC reviewed remote ASCII text host candidate

This module compiles only with `native-vnc-reviewed-text-preview`, a
separate forwarding feature not included in the existing
`native-vnc-preview` or default feature set. Even with that feature,
`HOST_GUI_ACCEPTED` is deliberately false. The surface displays a disabled
notice and cannot collect, prepare or confirm text in production.
Do not change this gate merely because compilation succeeds.

The candidate manual printable-ASCII keypad creates an inert local draft,
preserves the complete reviewed bytes (spaces displayed as U+2420),
and invokes no OS clipboard API, generic text editor, IME, synthetic remote
key input, or automatic send. The host binds each draft to the actual
nonrecycled VNC tab, original window and host scope revision, and the
verified connection summary (numeric endpoint, TLS SAN, CA fingerprints
and access). A separate explicit physical-click arm action obtains a new
host scope; preparation requires actual current painted interactive pane;
the final displayed review uses the bridge's opaque move-only draft and
exact frame/paint/recipient checks. Confirmation reserves one exact receipt
slot first, then consumes the draft. No notify is issued after accepted
queueing. Receipt results apply only to their original tab, survive
disarm/leave/close, and need exact user acknowledgement before tab/window
close releases the barrier. Local write/flush is not peer receipt, paste
or execution; unconfirmed never authorizes replay.

The current S106/S111 strict GPUI witness conservatively revokes on
dirtiness/redraw and actual prepaint. Mouse-only confirmation buttons
prevent focus transfer in the reviewed gpui-component source, but the
actual runtime event/paint order has not been verified. In particular,
hover/pressed-state redraw may invalidate strict scope before or during
queueing. Native modal completion is also not observable at the framework
seam, so a platform picker/prompt may terminally retire a witness.
The separate S107 owner-only witness surviving routine redraw does not
solve this independently: the bridge still explicitly revokes on
prepaint, must prove exact actual projection/viewport/frame ownership
through each lifetime change, must revoke before every app-owned overlay
and recipient transition, and still needs actual user-action/IME
provenance and physical focus/visibility evidence. Never substitute a
weaker witness merely to make a send succeed. This gate is intentionally
closed pending real Windows/macOS/Linux host GUI, close and cancellation
acceptance, plus bridge feature compile/Clippy/test evidence.
