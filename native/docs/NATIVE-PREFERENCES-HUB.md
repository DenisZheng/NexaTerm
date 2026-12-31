# Native Preferences gateway and OpenSettings route

Base cumulative native 3647efd1027824cc19d480701c135133d6327c53.
This replaces the three direct toolbar entries for global display, language
and keyboard shortcuts with one actual bilingual Preferences/设置 gateway.
Existing terminal context menu per-pane appearance remains a distinct scope;
local shell profile launch/management and credential vault remain operational
entries. The gateway does not start sessions, access credentials or save
preferences simply by opening or selecting a category.

## Actual category handoff

workspace/settings_hub.rs owns the real hub and unified existing
UiSettingsDialog lifecycle. The hub displays only three actual settings
categories: Language, Keyboard shortcuts, Terminal display (global defaults
for next launch). Uses the existing LanguageDialog, ShortcutDialog and inline
global Display settings panel, preserving their actual draft/save/close and
next-launch semantics. No fake/dormant categories.

- Exact hub window, focus scope, one-shot category gate; selecting twice or
  stale callbacks cannot retarget. Focus loss, window deactivation and
  explicit Close retire the choice. Workspace verifies original TabId,
  active pane, split/container EntityId, member entities and generations,
  Files context and close epoch before consuming.
- Retire hub before exact dialog close-by-id. Pinned GPUI 0.13 DialogEntrance
  None opens/closes in one frame, and has_active_dialog ignores closing
  surfaces (window_ext.rs 201–208, dialog/entrance.rs 10–14).
  After semantic close, advance Files context once, prove the remainder
  of the owner unchanged, retain an exclusive Handoff variant with new
  token/expected origin/deadline, then defer actual leaf opening to the same
  window. Until consumed/dropped this is still the existing Workspace
  settings exclusion; no other route can claim it.
- Deferred callback checks exact token, owner/window/layout generations/
  context/epoch, active window/no drag/no active dialog, and full existing
  settings gates before opening the selected leaf. No auto retry; stale/
  unavailable selection reports reopen Preferences. Window/tab close or
  deactivation drops pending token; old callback cannot close or reopen
  a newer hub. Bounded expiry handles lost callback. No accepted transfer,
  log, unknown receipt or editor draft is erased; existing unadmitted Files
  and parked unconfirmed review retirement retained.
- OpenSettings is now an actual configurable global registry route (default
  Ctrl+,) with same Preferences gateway and full live workspace known-focus
  eligibility before consumption. Held eligible chord is consumed without
  another open. Other eight actual routes unchanged, no global keymap
  mutation. All nine canonical IDs are editable only for these actual scoped
  native routes; AI remains local review only, not outbound send.

## Validation

Independent source fmt/exact diff checks only. Root warm strict compile/tests
pending. Synthetic ChoiceGate test proves one category, cancellation and no
revival; PendingSettings test rejects wrong nonce, expiry, window, tab,
pane, generation, container/layout, Files context, close epoch. Adapter tests
prove default/rebound/disabled/reset OpenSettings and ineligible focus/
composition/availability/held semantics. Existing settings CAS test now
preserves unrelated OpenSettings on another action edit and restores default
on explicit reset all. Real GPUI category focus/close-before-open, toolbar
discoverability, OS keyboard/IME and open panes/dirty display/receipt
acceptance remain platform manual verification.
