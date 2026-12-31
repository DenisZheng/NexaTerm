# Native editor: guarded mature formatting

The editor connects the existing mature worker to an explicit local-draft
action. It does not introduce another parser, remote operation or formatter
dependency. Supported explicit paths: JSONC, JS/MJS/CJS/JSX/TS/TSX,
CSS/SCSS/Less and HTML/HTM (excluding `.component.html`). The shipped
strict JSON formatter, its synchronous preparation, extension behavior,
explicit confirmation, and exact JSON Undo/Redo remain unchanged.

For a supported non-JSON draft, the localized action starts the existing
bounded background worker only for the exact current visible editor and
connection generation. The worker receives normalized UTF-8 draft text
and a fixed language mode; it never receives the remote path or executes
project configuration. Refuse an over-128 KiB draft before materializing its
Rope; reject a leading BOM, CR, or NUL in the editable draft
rather than silently normalizing it. Original file BOM and CRLF convention
remain in the editor's existing Format and are validated on the draft and
candidate physical bytes. Preserve the complete trailing ASCII whitespace
suffix, including spaces, tabs, line endings and ASCII form/vertical feed: if the worker output would change it,
reject that result. Never append or alter bytes after the worker's syntax
verification. Conservative refusals are intentional.

One global mature-format worker may run even across editors. Its RAII permit
is owned by the background computation through actual child completion,
including kill/reap on timeout, and is not released by retiring the UI.
Cancelling an editor request removes its UI slot; it does not permit another
child while the old worker is still unwinding. Closing/hiding or switching
document/owner, generation, path, presentation, exact Rope or revision,
and observable IME composition invalidate the mature request. Worker
completion revalidates the actual Workspace authority and current exact
ticket before showing a separately confirmed plan. The final confirmation
again validates the ticket, connectivity, language, original wire format,
IME state and candidate. No automatic mutation occurs when the background
worker returns. Only the current editor entity receives a single Undo/Redo
-capable local replacement. The saved baseline, remote path/transport
generation and conflict handling remain intact; only explicit existing
save actions can write remotely.

On worker error, present a typed localized generic refusal / inability to
verify / timeout warning without forwarding source or parser diagnostics.
The worker-only tests cover the actual process and status handling;
synthetic editor tests cover dispatch, exact draft binding, caps, suffix,
BOM/CRLF and the exclusive permit. Separate actual Linux headless GPUI
tests exercise Undo/Redo with real local parser results in two synthetic
language buffers; they do not pretend to stage a live remote connection
or run the worker via the unit-test harness. Existing strict JSON headless
Undo/Redo is still its original test. Cross-platform real GUI/IME, remote
device acceptance and distribution license review remain separate.
