# Native localization slice: Files and transfer receipts

Base cumulative native b738baf9f6e682fc01e508688a9bc6665b367f22.
Existing typed catalog is extended; no new dependency. English terms correspond
to Tauri file menu/transfer semantics (src/shared/i18n/locales/en.json and
zh-CN.json; native-specific exact safety/receipt policy text translated directly
from actual code). Raw remote data/errors and file names are not translated.

Implemented actual Files UI source migration:
- workspace_files.rs: navigation, follow reported directory, upload/drop,
  mkdir/empty file, file row context menus including Windows local copy menu,
  properties/comparison entry, multi-select, transfer queue all sessions,
  paused/new attempt/old receipt, active/stopped/complete/cancelled/failed
  before write distinctions, exact upload/download tree byte/file counts.
- Actual single mutation receipts retain confirmed/cancelled-before-publication/
  rejected and old generation context, and Unknown remains a distinct exact
  receipt with no automatic retry; raw error text preserved. Existing
  acknowledgement and guard state unchanged. Partial admission explicitly
  reports queued/not-queued counts with first raw failure. Queue labels do
  not change retry eligibility, task state, or remote input.
- Batch deletion and recursive deletion actual review/receipts: exact counts,
  all paths, irreversible, review expiry, wait for submitted results, stop/
  unconfirmed/no-auto-retry distinctions. No mutation logic changed.
- Retry panel review exact anonymous task owner/generation/metadata/path and
  no-overwrite/no unique-object-proof warnings. Comparison panel read-only
  controls and same/different state; read-only properties labels and unknown
  values, preserving displayed numeric values, octal permission spelling,
  UTC timestamps and raw path.
- Picker instructions explicitly distinguish individually created directories,
  no overwrite/merge, partial content possible on failure/cancellation.
- Typed parameterized FileText rendering inserts counts/user/remote values
  directly; no text substitution or interpretation of raw errors. Existing
  Chinese tests retain exact strings via locale-specific render wrappers.

Scope intentionally excludes editor implementation/notice strings that double
as poll state sentinels, external copy action outcome strings, other pure
worker/I/O errors, comparison validation messages, remaining asynchronous local
drop/retry/recursive error details. Those are still visible in original wording;
do not claim complete translation. Preserve full receipt/retirement behavior
and avoid translating string-valued state sentinels before typing them. No
Workspace/SshView/worker/share/selection changes. No real host, files or user
credentials; parent warm compilation and tests pending.

Acceptance: fmt+exact diff checks source only, existing Chinese wrapper
fixture tests plus new English receipt-state test. Real GUI should check
English and Chinese with existing live pane, unchanged selections/owners,
unknown receipt acknowledgement still explicit, old-generation receipt
never refreshed as current, partial admission not presented as complete,
source paths and raw errors intact, context menus and retry controls. Windows
menu and OS GUI acceptance remain separate.
