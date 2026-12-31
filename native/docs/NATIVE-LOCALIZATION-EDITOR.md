# Native localization slice: remote text editor

Base cumulative native 55c068f4e53d7c186e800037b4fc5e2615de0f7c.
Actual editor source migration, no new dependency or transport/worker changes.
Native safety wording translated directly from actual source; common
Find/Replace/Save As/Cancel/Back terminology aligned with existing paired
Tauri files.editor locale keys where applicable; toolkit component text uses
the existing GPUI component locale setting.

- workspace_editor.rs: remote document status/dirty/baseline/connection
  generation, comparison text and read-only captions, Find/Replace,
  Format JSON, Save/Save As, Cancel save, Reload, Discard, explicit review
  warnings and confirmation labels, new filename placeholder/validation.
- Save/format/reload feedback, IME/stale/changed draft, acknowledgement and
  original-generation write notice; exact pending/confirmed/failed/cancelled
  behavior and next-baseline restriction retained. User content/path and raw
  remote error text are not translated. Error context is added in actual locale.
- Nine local validation outcomes use EditorValidationError. Validation remains
  the same and does not compare a translated string. Boundary converts to the
  chosen localized static message. Existing raw worker failures are not
  interpreted or classified by rendered messages.
- Typed EditorText dynamic first differing line, exact draft byte counts and
  old-generation write path. No changes to ID, operation nonce, presentation or
  owner checks, actual draft buffer/format, strict JSON formatter, Undo/Redo,
  save confirmation, recheck or worker calls. Existing file panel string-valued
  loading sentinel is outside this file and untouched. Existing stored one-off
  notices can retain their previous language until a new event.

Initial language UI/localized workspace and Files already integrated separately;
no claim all remaining app modules are translated. Real GUI focus and IME,
locale switch, raw error and conflict acceptance are separate. Parent warm
workspace strict tests needed (source-only independent fmt/diff check).
Existing headless formatter/Undo/Redo and wire-format tests remain; new
editor_validation_errors_are_typed_and_localized_without_mutating_draft
verifies NUL rejection and JSON error identity plus unchanged source content.
