# Live terminal search ownership and local jobs (no GUI yet)

The actual Alacritty Terminal owns its process-unique checked instance ID and
content revision. Frames publish the opaque stamp; callers cannot construct
one. Every nonempty feed (including control-only or buffered synchronized
output), actual synchronized-output expiry, and changed resize invalidates
old plans. Empty feed/no-op expiry/same-size resize, local scroll and live
palette/cursor changes do not invalidate grid content. Revision or owner
exhaustion disables search rather than reusing identifiers. Search checks
the stamp against the actual terminal, and visible ranges check the actual
published frame stamp, not a caller's claim.

The existing capacity-one history request queue is now a typed local lane
shared by history, literal search and navigation. History's public receiver
and behavior remain unchanged. SSH, Local Shell/WSL, Serial and Telnet carve
out this lane in their existing owning terminal worker, not the PTY input
channel. Search is bounded by the existing projection limits. Navigation
accepts only an immutable opaque plan and index, validates and scrolls
the same terminal atomically, and publishes its frame before the receipt.
A pending resize rejects both jobs; search rechecks resize after scanning.
A resize posted after the navigation check follows that local operation
and advances the stamp on actual geometry change. Dropping an unclaimed
task cancels it; a claimed navigation can finish only in that old terminal.
Never retarget a late receipt. No automatic retry, no wire bytes.

PaneSession requires Connected, exact generation and matching visible
frame stamp at admission. The worker repeats actual-terminal validation.
Future GUI must also bind each request to its own search UI nonce, debounce
requests, discard stale results, and use receipt/frame stamps on render.
This slice has no keyboard shortcut, search widget, result overlay, or
select-all UI. It does not change the independent live display lane or
enable search against another pane or completed history export.
