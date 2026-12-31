# Native transfer dispatch concurrency

The Tauri baseline `98fb921` exposes a 1–10 concurrent transfer setting
(default 3). The native Preferences hub now offers File transfers, with
explicit Apply, Reload and Close. It reuses the revision-bound UI preference
store: old version-1 documents without this optional field still load as 3,
default serialization remains unchanged, corrupt or stale documents are not
repaired or overwritten, and failed or unverified saves do not update the
running scheduler. The current and saved values are displayed separately.

The existing workspace poll consumes the current validated limit for every
queue drain. Reducing it never cancels or changes already submitted jobs;
new dispatch waits for terminal receipts to free enough slots. Increasing
it enables additional eligible moves on the next poll. Pause, strict FIFO,
one submitted operation per owner/connection generation/direction,
stale-undispatched cancellation, and manual acknowledgement of unknown
receipts are unchanged. This does not alter the transfer backend, paths,
SFTP write admission, or per-protocol safety; a blocked FIFO head can still
use less than the configured limit.

Tests cover legacy default, bounds including malformed JSON, save/reload
and cross-editor CAS, cancel/stale draft, and existing scheduler policy with
live lowering/raising, FIFO, pause and exact lane ownership. Real GPUI
interaction and transfers on target platforms remain separate acceptance.
