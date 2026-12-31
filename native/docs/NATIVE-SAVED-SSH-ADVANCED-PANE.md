# Dedicated reviewed saved advanced SSH pane (core)

This is a core PaneSession admission path, not yet a new GUI entry.

- A move-only exact saved advanced review creates an inert pane. Its random
  runtime owner ID and generation, pending ticket, no connection and actual
  measured viewport are required to admit. Ordinary polling, reconnect, local
  shell, batch, restore, proxy, jump, or vault lanes cannot launch it. Wrong
  owner/generation is inert; a matching missing viewport consumes the initial
  ticket and refuses.
- Hold the profile writer lock over exact catalog comparison, row revalidation
  and advanced worker admission. Reuse the existing persisted reviewed-route
  counter (wire key `jump_route_revision`) when an advanced row exists, so
  cooperating edits and ABA retire old reviews. Ordinary legacy rows without
  a route counter retain their original serialization.
- Keep the frozen saved row separate from the generic target field; no raw
  ordinary fallback. Reconnect needs a new review of the same immutable row,
  actual viewport and matching owner/generation. Changed row requires a fresh
  pane selection. Each password/passphrase retry needs a fresh review, exact
  current prompt, matching one-shot credential and viewport; input never waits
  for layout or persists. A stale consumed review fails closed with no worker.
- Reuse the actual advanced worker, SFTP, output-log owner/generation and raw
  receive routing. The fixture initially exposed a strict UTF-8 log-writer
  rejection after the 7-byte ANSI prefix. Explicitly reviewed RawBytes capture
  is now required on a legacy advanced pane; ordinary UTF-8 review remains
  unchanged and mismatched format refuses before file creation. Raw capture
  preserves arbitrary received bytes, and its byte cap may split a character. Typed text/paste is strictly encoded; invalid input yields
  a typed notice and no wire bytes. Reviewed command/macro/MultiExec and remote
  exec are intentionally unavailable on this initial saved advanced lane
  (including explicit UTF-8 advanced), pending dedicated review coverage.
- Actual synthetic loopback fixture validates explicit admission, no worker on
  hidden/cancelled/stale review, cooperating ABA, raw GBK/ANSI Data and
  ExtendedData receipt vs decoded frame, absence of outgoing bytes/DSR reply
  in receive-only log, exact log stop/clear, generation change no capture
  replay, and fresh password retry. No real service, user profile, key or
  terminal content was used.

Remaining: GPUI visible admission and advanced settings editor, typed keyboard
and IME integration, portable v2, all platform CI and real device acceptance.
