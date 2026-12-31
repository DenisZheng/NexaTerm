# Live same-grid terminal display for local and plaintext protocols

Ordinary direct SSH retains its original reviewed input, connection and
display eligibility. The existing bounded live_display::Request now also
has one capacity-one queue on actual connected Local Shell / WSL /
reviewed local Shell, Serial and reviewed Telnet workers. No SSH reviewed
input, auth prompt, SFTP, exec or reconnect capability is introduced on
these routes. PaneSession admission requires exact connected generation,
actual connected worker, live cancellation handle and a published frame;
the request uses the observed display revision and worker CAS.

Apply only outside synchronized terminal output. The owner changes only
scheme and default cursor on the actual terminal, publishes its immutable
Frame before returning the same exact revision receipt. Display-only
serial frames always mask remote_mouse, including this local operation.
No PTY bytes, socket bytes, NAWS, resize, protocol negotiation, connection
restart, history mutation, or global/persistent settings write. Content
GridStamp and existing search plans remain valid for same-grid appearance.
Dropped caller before worker admission yields no change; an already
admitted appearance change belongs only to the original terminal.

Existing transient current-pane dialog now uses neutral terminal labels;
its original window/owner/generation/revision/modal review gates remain.
The local lane is shared by the existing default/WSL/reviewed launch
implementation; no physical Windows WSL/device or IME claim is made.

Synthetic actual transport fixtures extend local reviewed Unix PTY
(stty size read of the same synthetic slave before/after and zero input
bytes checked by child), Linux serial TTY loopback (remote mouse mode
remains masked; zero wire bytes), and loopback Telnet (NAWS enabled, no
appearance-related wire bytes). Each asserts selected scheme/cursor,
actual palette, unchanged grid stamp/geometry/content/cursor position,
and previous live search plan still navigates. Existing direct SSH
fixtures remain unchanged.
