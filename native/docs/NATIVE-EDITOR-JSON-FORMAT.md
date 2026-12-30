# Native editor strict JSON formatting

In the SSH remote text editor, **格式化 JSON…** is enabled for an ordinary
case-insensitive `.json` suffix on the current presented document. It
operates exclusively on the in-memory draft already shown in the native
editor. No SFTP read, write, save, shell, execution or external formatter
takes place; the saved remote baseline and local line-ending format remain.
This is a strict JSON slice, not Monaco's other language formatters, JSONC
comment support, syntax highlighter, linter or general compile/run feature.

The action checks the current owner, generation (including observed current
generation), live workspace presentation, exact draft revision and Rope
content through the existing draft ticket/nonce. Busy save/reload/compare,
a changed presentation/owner/path/generation, new edits (including text
ABA), or ongoing IME composition reject old action. Preview computes a
validated full formatted draft and reports original/output byte counts;
user explicitly confirms or cancels. Confirmation rechecks live authority,
the exact draft ticket, IME, and output under original wire encoding.
No output on invalid grammar, unpaired Unicode surrogate escape, unsupported
extension/newline/format, input/output over 1 MiB or depth over 128.
Already-formatted input creates no edit or undo entry.

The locked serde JSON parser validates syntax as ignored tokens, preserving
raw numbers and repeated keys. Individual quoted strings are checked for valid
Unicode text without emitting the decoded value. A bounded lexical pass
changes only whitespace outside string literals: two-space indent, line
breaks at structural separators, compact empty arrays/objects. It never
serializes a JSON AST, changes key ordering, removes duplicate keys, converts
numbers or exponent spellings, or normalizes string escapes. Preserve the
entire original trailing whitespace suffix (including terminal newline or
multiple terminal newlines). Existing editor `Format` handles BOM and CRLF
conversion on eventual normal save; it is also checked before offering the
format so resulting wire content remains bounded.

Confirmed formatting invokes the pinned GPUI editor's real
`EditorState::replace_all` (undoable whole-text replacement), not
`set_value` (clears undo/history and suppresses Change). The same editor
entity, saved text, transport baseline, target path and generation stay
unchanged. Change event advances revision/dirty status. An eventual save is
a separately reviewed existing remote save operation, with existing baseline
and path safeguards.

Tests: core strict grammar, duplicate keys/order, huge raw exponent/numeric
lexemes, escaped Unicode and valid surrogate pairs, exact trailing whitespace,
idempotence, invalid input, bounded payload/expansion/depth; desktop synthetic
format preparation preserves BOM/CRLF/tail and baseline, rejects actual wire
overflow and stale ticket/ABA. An explicit Linux-only headless GPUI test uses
the shipped no-display platform and real editor, dispatching Undo/Redo after
formatting. It is ignored by the routine parallel suite because it owns an
application event loop; run it alone under a host timeout, and do not claim
actual UI undo acceptance unless this test or real-device interaction succeeds.
