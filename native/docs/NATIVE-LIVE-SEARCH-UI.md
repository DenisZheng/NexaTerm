# Native live terminal find UI

The in-pane absolute overlay implements explicit literal search, case toggle,
previous/next wrap, count (including partial count), and close; it does not
change the terminal viewport. Ctrl+Shift+F and terminal context menu open
the find panel. F3 / Shift+F3 navigate an eligible current plan; Enter in the
field searches or navigates, Esc closes. Ordinary terminal keys outside
the eligible pane remain on their original path. Repeated/IME/AltGr/platform
shortcuts are not intercepted. The existing static scrollback export stays
independent.

The panel is a sibling of the actual grid under an owner-specific focus
scope, so search-field mouse clicks never dispatch through grid pointer
handlers. It is bound to exact window, active workspace pane, connection
generation, query text/case and actual Frame GridStamp. Requests use the
capacity-one typed local lane. Query edits/case changes, focus exit, tab
switch, retirement/reconnect, close intent, window deactivation and
changed content cancel and retire pending results. No automatic rescan;
while output changes, the user may explicitly search again. Initial
positioning and next/previous accept only the exact opaque worker plan,
and selected count requires observed frame offset and stamp, not just
a success reply. Timeout is reported, no blind retry. A local scroll that
already won worker claim may complete in that original pane only.

Results are drawn as translucent visible-range quads on actual measured
grid geometry; no old selection snapshot, mismatching geometry, composing
query, or stale frame is decorated. Grid cells, selection text, history,
clipboard and PTY input are unchanged. No search query/result is saved,
logged or sent to any service. This slice does not implement select-all
copy or assert physical cross-platform IME acceptance.
