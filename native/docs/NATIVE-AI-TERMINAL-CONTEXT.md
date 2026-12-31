# Native AI terminal context

The initial alignment slice provides two explicit frame attachments:
ordinary mouse-selected terminal text and the current displayed terminal
grid. A frozen selection frame, including a scrolled viewport, is treated as
the actual displayed grid. It does not silently capture retained scrollback
or raw output bytes, use the clipboard, or auto-attach a command/history block. Only an explicit click captures a weakly
identified exact frame/selection for the active pane and generation; changed
frame, changed selection, disconnect, IME or other disallowed scope refuses.
The existing terminal projection preserves wide/combining cells and wrapped
lines, hides concealed/incomplete wide cells, and now refuses the entire
projection before any append beyond 32 KiB. The additional context cap is
8000 characters. No truncation, raw control output or automatic retry.

Four independently removable slots do not overwrite the manual context.
Each attachment is static once accepted. Frame-only changes thereafter don't
replace the selected content or invalidate review; stale pane, session,
workspace scope and provider changes invalidate attachments. Same-kind
duplicate insertion refuses; remove first to take another snapshot. The
existing full canonical JSON review, endpoint/model check, separate
authentication choice and single-send confirmation continue to govern
transmission. The V2 AI-local shortcut still only initiates review, not send.
No automatic persistence occurs. If the existing separately reviewed local
conversation save is chosen, its exact reviewed current turn can contain
these attachments; the panel discloses this.

The explicit retained-output button requests the existing bounded SelectAll
worker on the current live active buffer, not the frozen selected viewport.
Only a Complete result with the exact pane/generation/grid stamp, current
pending nonce/draft revision and still-valid UI scope can become an attachment.
The existing 100 ms collector may return a partial prefix; every partial
result is refused, never mislabelled as recent output. The complete returned
projection is sliced on UTF-8 boundaries to its last at most 8000 characters
and at most 32 KiB, and titled with the actual primary/alternate buffer and
complete-versus-tail status. One pending read may be cancelled and expires in
2 seconds. Changes of scope, provider, draft, grid, or connection retire a
pending read; no automatic retry or subsequent history capture. No PTY input,
clipboard use, raw ANSI, or storage is involved.

The explicit connection metadata button reads only the active SSH session's
frozen safe label and exact user/address (host:port), plus an optional passive
OSC 7 reported directory clearly labelled unverified. It never serializes the
profile/target, reads a key/vault/password, probes CWD or inspects remote files.
A local shell without SSH metadata has no such offer.

Acceptance scope: actual projected selection (wide characters, combining,
hidden cells, wrap, exact byte cap/no partial return); synthetic frame
identity, stale selection, generation and empty/oversize; actual complete primary/alternate retained projection with hidden cells, UTF-8 tail limits, partial-prefix refusal and stale binding; explicit metadata scalar allowlist; exact prepared
OpenAI/Anthropic JSON with manual text and independently selected blocks,
duplicate/stale-owner refusal and review invalidation on removal. No real
SSH, account, clipboard, network, provider authentication or remote data
is used in the tests. The command sender draft/history and terminal context-menu entry remain separate
Tauri alignment items; this feature does not claim them.
