# Native shortcut runtime V1 (actual routed subset)

Base cumulative native 109e6815244fda024c7172e8452ca4cf061c5a38.
Existing bounded native UiPreferencesStore/Overrides model is authoritative;
no new dependencies, no toolkit global keymap replacement, no keyboard
synthesis. Actual GPUI events use logical key and exact control/shift/alt/
platform/function, held and prefer-character-input flags; never key_char.
The registry's focus/action eligibility, reserved clipboard/raw Ctrl/IME and
conflict policies remain authoritative.

## Live routes

- QuickOpen: actual current Workspace global search route. Full active
  window/visible and unblocked surface/no drag/no dialog/IME checks
  BEFORE consuming; focus must be exact current terminal, ordinary organizer
  search field, or unfocused empty workspace. Unknown widget/editor/menu/pane
  focus deliberately not assumed. No capture when ineligible.
- Find: actual focused current pane in live-search scope with a connected
  generation and real grid stamp; open/focus its existing search panel.
- FindNext/FindPrevious: exact current search panel owner/window/generation/
  query/grid stamp, valid navigable plan, no pending job, no composing/drag.
  Held matching eligible chords are consumed without a second invocation;
  ineligible chords remain unclaimed. Esc and Enter/Shift+Enter remain
  independent local panel controls with modifier/held/IME checks.
- No NewTab/CloseTab/OpenSettings/AiLocal/CommandSender route in V1.
  Explicitly unavailable, not configurable in this UI, never invoked even if
  persisted overrides exist. Preserved on all saves. Raw Ctrl letters,
  Ctrl+Shift+C/V, Fn, platform, AltGr/composition and unrelated keys are not
  claimed. No first slice claim of nine routes or real platform IME acceptance.

## Actual settings and lifecycle

Startup uses the same exact bounded UiPreferencesStore read as language;
unreadable preferences fall back to native defaults and show warning, no
repair. Language confirmed save retains and republishes saved overrides.
Shortcut Apply only publishes current confirmed shortcut overrides; saved
locale fields are preserved exactly and running language unchanged.

Root integration: store Option<shortcut_ui::ShortcutDialog>, toolbar title
shortcut_ui::toolbar_label(cx). Only open from same Workspace-level exclusive
clear-surface gate as LanguageDialog, including empty workspace. Guard all
other actions/modal owners while handle retained; retire unadmitted
Files/profile/pane review tickets without dropping accepted/unknown receipts.
Call ShortcutDialog::open(window,cx) only after that gate. Poll should_close
and consume close(window,cx) from exact owner window on cancel, focus/activity
loss, external close, tab/scope retirement or window close before releasing
workspace exclusion. Do not auto connect or assign the OpenSettings hotkey
until it has its own actual safe route. No shared Workspace edits in candidate.

The dialog lists all nine registry actions with active/draft and availability.
Only four supported actions can be selected. Enter canonical chord text,
explicitly set draft, disable, reset one or reset all supported. Unstaged input
blocks select/apply; composing input cannot save. Exact validation/conflict
reserves unavailable defaults. Apply performs a whole-document CAS preserving
all unrelated fields and unimplemented action overrides. On uncertain/stale
save, retain original runtime, disable further save until manual reload;
reload discards uncommitted draft. No silent fallback/reset or mouse/keyboard
event injection. Actual UI scope retirement permanently disables late callback.

## Evidence

Independent source-only fmt and exact diff checks. Parent warm compile,
strict Clippy and tests pending; actual real OS GUI/IME/hardware acceptance
separate. Tests on actual GPUI KeyDownEvent adapter prove configured rebound,
disabled, held, owner/focus, composition, Fn/AltGr, raw Ctrl/clipboard and
unimplemented action refusal. Existing live search exact query/grid/owner tests
remain, fixed-default shortcut helper test replaced by local Esc/Enter guard
test. Settings local temporary-file test proves explicit CAS preserves locale,
unsupported override and rejects stale writer, reset only supported actions.
