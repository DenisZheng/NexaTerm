# Native select-all active-buffer snapshot

Fixed Tauri TerminalPanel uses xterm.selectAll() then the separate copy
action reads getSelection(). The native core now acquires an immutable
exact-stamped select-all snapshot, not a clipboard write or PTY key.
The primary buffer includes retained scrollback and screen; the active
alternate includes only its own retained grid, never hidden primary history.
Pure scrolling does not change the grid stamp or selection content.

The existing HistoryText retained-grid projection is shared rather than
using raw Alacritty bounds-to-string (which can expose concealed cells).
Both preserve complete wide glyphs and combining marks, soft wraps and hard
breaks; tabs map to display padding spaces, concealed and incomplete-wide
cells are redacted without reading their plaintext. The shared projection
redacts a whole wide glyph if either its lead or actual paired spacer is
concealed; Frame rendering/visible selection and live search use the same
width/visibility rule. Static history retains
its existing primary-only behavior and public reply API. Ordinary complete
history output remains unchanged.

New Terminal::select_all requires the actual immutable frame stamp and
refuses synchronized pending output. The snapshot is non-Debug, owned,
read-only, provides buffer kind and CopyCompleteness. It uses the existing
geometry bound of 3,045,000 cells and 16 MiB projected UTF-8 bytes (including
trimmed padding), with a cooperative 100 ms budget checked within row and
combining-cell chunks. Partial returns the collected prefix of complete
cells (never a split UTF-8 or combining/wide cell), with explicit Cells,
Bytes or Time reason. The prefix may end inside a logical line. This is
not a hard real-time promise or a fabricated complete result.

PaneSession::request_select_all(generation, stamp) accepts only the exact
currently connected pane and observed Frame; the actual worker rechecks
its own Terminal stamp and pending resize before and after acquisition.
It shares the existing capacity-one typed local lane for SSH, Local/WSL,
Serial and Telnet, no new transport or clipboard path. Dropped unclaimed
tasks cancel; a claimed read may finish only in that original terminal, and
its result cannot be retargeted. No scrolling, no frame changes, no PTY
bytes or remote commands, no persisted selection. The future GUI must show
selection and copy as distinct explicit actions, reject stale ownership/
generation/stamp/focus, and clearly refuse or separately review partial
snapshot copying. No hardware GUI or IME acceptance claimed here.

Explicit Copy may use PaneSession::request_verify_copy with a complete
snapshot. It sends only the opaque stamp (no selected text) through the
same capacity-one local lane. A pending resize, owner/stamp change,
synchronized output, closed task or dropped unclaimed request fails.
The returned CopyReceipt certifies the actual worker grid at its local
validation instant, not a clipboard action or perpetual authorization.
After receipt the GUI must still check its exact UI nonce, window,
focus, generation and latest observed frame stamp before copying.
No redundant text scan or wire input is needed.
