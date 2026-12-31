# Explicit advanced ordinary direct SSH

This adds a separate API, Connection::start_direct_advanced, with reviewed
Target, AttemptInputs, viewport and validated AdvancedOptions. No Profile
schema, UI, CLI, test-login, proxy, jump, vault, X11, transfer-forward,
batch or restore route is changed. Unsupported choices (including
stateful ISO-2022-JP pending a verified terminal-aware boundary) are rejected
before worker or socket creation. Internal route validation repeats the preflight.
No implicit conversion from any existing profile or session.

Fixed Tauri 98fb921 validates connect/auth 1000–300000 ms, keepalive
5000–600000 ms. Explicit options use these ranges and selected interval,
russh 0.61.1 keepalive_max=3 (existing terminal default, also Tauri terminal).
No Default implementation: ordinary native callers preserve their exact
prior 20 s combined initial startup budget, 15 s keepalive, and separate
20 s shell acknowledgement budget. No silent Tauri-default adoption.

AdvancedDirect uses the same trusted pinned handshake helper as legacy
routes. A configurable connection deadline covers DNS/TCP/SSH/pin;
the independent auth deadline begins only after successful host pin,
before local key read/decryption or selected password submission. Local
synchronous KDF may take longer than an async timer can preempt, so a
monotonic deadline check after key loading and before actual auth admission
ensures no newly expired request is submitted. A timeout after admission
is reported as possibly submitted, never silently repeated. No alternate
auth method, proxy or direct fallback. A bounded disconnect is attempted
on auth failure; cancellation retains existing ordinary direct semantics
and drops the attempt/runtime, not a claim of zero prior auth messages.

The advanced route then gives channel opening + PTY request/ack + shell
request the existing fixed 20 s phase budget; shell acknowledgement in
the actual interactive pump remains its own existing 20 s deadline.
A checked overall cap is the sum of explicit connect/auth and fixed open
and cleanup budgets. Connected is still only published on actual shell ACK.
UTF-8 retains the original parser and input/output path. Explicit supported
legacy encodings use the strict streaming decoder, typed text and paste path
described in NATIVE-TERMINAL-ENCODING-CORE.md; Files/SFTP/exec remain raw and
unchanged. Reviewed input/macro/MultiExec and reviewed display lane remain
UTF-8-only in this core slice. No saved profile/UI selector is added.

Synthetic actual loopback tests cover success/pin/PTY/exact bytes, stalled
TCP peer handshake timeout and socket release, delayed password response
timeout with possible-submission status and no PTY, wrong pin before file
read, and unsupported encoding/proxy pre-socket rejection. Unit fixtures
check exact range boundaries, actual pinned client config/legacy interval,
and expired auth admission guard. No real remote or user credentials.
