# Native shortcut runtime V2: actual instance and review routes

Base native 0b435d9e5a09d09fa0e60943b995c4a7d9e500ee. The preceding V1
document describes the original four-route slice; this slice adds four more
actual guarded actions (eight of the nine registry IDs). OpenSettings remains
explicitly unavailable until a real unified native settings gateway is agreed.
No global toolkit rebind, no new dependency or worker/control protocol change.

Reference fixed Tauri 98fb921538c98163c545f67cdf0bb770ae5327be:
- WorkspaceShell.tsx 1822, 1829–1843 dispatches command sender toggle,
  close exact instance (not split group), new terminal using default local
  profile or same saved SSH connection. The existing openCommandSender
  toggles at 6099–6107.
- AiAssistantPanel.tsx 817–834: local question textarea, IME guard, plain
  Shift+Enter for newline, configured send chord. Native intentionally routes
  the local action to existing explicit outbound-body review only, never
  skips authentication selection or user confirmation.

Actual native:
- NewTab: exact active terminal focus, full launcher/profile/store scope,
  ordinary platform-default local through existing open_local, or exact
  current saved SSH row via fresh store verification and existing open_profile.
  No title/name inference or non-SSH fallback; temporary SSH, changed/deleted
  persisted row, reviewed custom local, serial/Telnet/WSL, unsupported advanced
  jump/vault/X11 route are not silently cloned. The new read-only launch-kind
  accessor checks exact PaneSession identity; no worker logic changes.
- CloseTab: exact active tab and pane; one-pane uses request_close, split/
  quad uses precise PaneClose container/view/count/entity via existing
  guard_close and close_pane. All pending/unknown remote edits, log receipts,
  special keys, dirty drafts, transfer and close protections remain; blocked
  request displays the normal guard and no sibling is closed. The existing
  confirm-close route still controls any necessary follow-up.
- CommandSender opens actual current reviewed multi_exec via its existing
  can_open gate. The exact active modal captures the same configured chord
  for toggle-close using its current token/origin/scope and IME guard. It
  retires the draft/review without queueing, and already accepted/unknown
  Workspace receipts remain. No replay/send via shortcut.
- AiLocal only from exact focused question textarea, non-composing, current
  panel/owner, no previous review/local edit/delete/history-preview or
  in-flight/result run. Valid locally prepared body and exact history
  inclusion scope required before consuming; no actual HTTP until the
  preexisting explicit full-body review + auth selection + separate confirmation.
  Invalid draft/unavailable action does not consume ordinary input.
- Known terminal/organizer focus only. Active window/no drag/dialog/pane
  modal/settings, real route gates before consumption; held eligible chord
  consumed without re-dispatch. Unknown/stale focus does not fallback to
  another instance. Existing QuickOpen and live-search routes remain.

Settings dialog now allows eight actual IDs, preserving unavailable OpenSettings
override on whole-document CAS; user sees explicit supported scope and AI
review-only semantics. No new external access or credential handling.

Source-only fmt/diff checks; parent warm strict compile and tests pending.
New pure tests: actual default-local identity distinguishes inert serial,
Telnet, custom local, SSH/restore fixtures (no process/socket); exact instance
close target does not become whole split/sibling; configured runtime scope for
new/close/sender/AI and unavailable OpenSettings; existing CAS test now verifies
unavailable OpenSettings metadata preservation. Actual GUI keyboard routing,
IME and Windows WSL/ConPTY require platform acceptance.
