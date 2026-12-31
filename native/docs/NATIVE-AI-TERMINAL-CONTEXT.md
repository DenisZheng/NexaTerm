# Native AI terminal context

This first alignment slice provides two explicit local draft attachments:
ordinary mouse-selected terminal text and the current displayed terminal
grid. A frozen selection frame, including a scrolled viewport, is treated as
the actual displayed grid. It does not silently capture retained scrollback
or raw output bytes, use the clipboard, auto-attach a command/history block,
or read connection metadata. Only an explicit click captures a weakly
identified exact frame/selection for the active pane and generation; changed
frame, changed selection, disconnect, IME or other disallowed scope refuses.
The existing terminal projection preserves wide/combining cells and wrapped
lines, hides concealed/incomplete wide cells, and now refuses the entire
projection before any append beyond 32 KiB. The additional context cap is
8000 characters. No truncation, raw control output or automatic retry.

The two independently removable slots do not overwrite the manual context.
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

Acceptance scope: actual projected selection (wide characters, combining,
hidden cells, wrap, exact byte cap/no partial return); synthetic frame
identity, stale selection, generation and empty/oversize; exact prepared
OpenAI/Anthropic JSON with manual text and independently selected blocks,
duplicate/stale-owner refusal and review invalidation on removal. No real
SSH, account, clipboard, network, provider authentication or remote data
is used in the tests. The recent-retained-output tail, connection metadata,
command sender draft/history and terminal context-menu entry remain separate
Tauri alignment items; this feature does not claim them.
