# Native localization slice: read-only operational panels and command library

Base cumulative native fdb019fb59a5cc5914896d1ce71d3d972c286136.
Actual five existing workspace panel implementations only, plus shared typed
presentation catalog. No transport/worker/dependency changes.

- Host monitor: basic and detailed view labels, exact read-only sample
  controls, partial/error/stale/auto-stop semantics, all CPU/GPU/disk/network/
  process field captions and unknown values. Numeric units, values and parser
  behavior unchanged. Raw partial-section error list retained.
- Network diagnostic: fixed tool selection/input/review/confirm and history,
  exact complete exit with explicit non-reachability caveat, rejected or
  incomplete/MayHaveRun, capped display markers, no auto retry.
- Docker inventory: exact read-only policy, selector/form/review/history,
  complete empty versus nonempty, invalid output/source/type, rejected,
  failure and incomplete/no inventory/no retry. Bounded safe field and error
  preview markers localized without modifying source values or escaping.
- Scheduled inventory: explicit current-user read-only crontab review/receipt
  and history, complete empty versus managed/unmanaged lines, declared status
  versus real execution, command text reveal warning and actual line display.
  No command text altered, no privilege change or writes.
- Command library primary panel: local storage/cleartext policy, input
  captions, CRUD/copy/group/show history and version/conflict review, one
  fixed target send confirmation with raw byte/CR caveat, optional plaintext
  history affirmative action and usage outcome. Actual QueueReceipt labels
  retain queued/remote outcome unknown versus not queued; no claim remote
  execution. Existing nested history module outside scope remains.
- Typed OpsText formats dynamic receipt and parse/partial status without
  interpreting raw evidence. All protocol commands, escaped fields and user
  content unchanged. Existing receipt builder Chinese test wrappers retained.
  Previously stored notices/receipts may remain in their original display
  language; newly generated statuses use the current preference.

Frozen Owner.label / SingleCommandTarget.label strings are deliberately
untouched where existing equality/review binds them into recipient identity.
Those identity-related strings and other not-yet-localized child panels/raw
error messages need separate typed presentation migration; locale changes
cannot change reviewed recipient or authorize actions. No changes to
Workspace, SSH view, profile store, command execution path, upload/editor,
multi-exec or child history. No production SSH or user data.

Source-only independent fmt and exact diff checks; parent warm strict desktop
and complete workspace tests pending. Existing fixtures cover old Chinese
status and exact recipient gates. Additional ops_receipt_translation_keeps_unknown_and_raw_evidence
and english_queue_receipt_remains_unknown_not_success cover bilingual dynamic
receipt/unknown and queue-vs-execution output. Real GUI/IME locale/actual host
verification separate.
