# Native select-all and verified Copy

The terminal context menu adds "全选当前终端". Ctrl+A remains ordinary
terminal control byte 0x01. A successful worker select-all highlights the
currently visible complete selection (including when locally scrolling);
the immutable active-buffer text is retained separately and is never
reconstructed from visible Frame rows. The short absolute panel does not
shrink the terminal viewport. Primary refers to retained primary history
and screen; alternate is only its own grid.

Selection acquisition never writes the clipboard. The panel displays scope
and bytes, with Copy All, Retry and Cancel. The existing Copy menu and
Ctrl+Shift+C also act on the exact complete full selection; they never
fall back to visible selection while full selection is pending, partial or
otherwise ineligible. Partial prefix shows a reason and count, Copy is
disabled, and retry/cancel are explicit. No automatic retries or copy.
Ordinary visible mouse selection/copy behavior remains separate.

Each selection binds exact pane/connection generation, private actual grid
stamp, window and fresh UI nonce. A context menu's exact PopupMenu focus is
registered for that selection before focus changes; other menus/panes do not
inherit it. Explicit Copy obtains a new stamp-only typed VerifyCopy receipt
from the original worker, then checks exact current visible frame, focus,
window, nonce and completeness before writing once. A pending or stale
reply, changed scope, timeout or partial result never writes the clipboard.
An already executed worker validation certifies its local check instant,
not a permanently frozen terminal. Selection/verify tasks are cancelled on
new selection, focus loss, tab/window change, teardown, reconnect, ordinary
input, paste/IME, reviewed commands, and remote pointer actions; local
scroll and same-grid live visual changes preserve an exact selection.

No selected plaintext is logged or saved, no clipboard read is required,
no PTY key/remote command is sent by full selection or copy. Tests use
synthetic terminal frames; physical cross-platform focus/IME and actual
user clipboard acceptance remain separate.
