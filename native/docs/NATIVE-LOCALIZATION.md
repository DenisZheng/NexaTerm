# Initial native language UI

This is a presentation-only first slice, not a full translated application.
The reference is Tauri `src/shared/i18n/index.ts` and language settings in
`src/features/settings/SettingsView.tsx`: system, English, Simplified Chinese;
Chinese variants map to Simplified Chinese and unrecognized preferences to
English. GPUI toolkit translations use its existing rust-i18n catalog via
`gpui_kit::component::set_locale`, not copied toolkit strings. The pinned
sys-locale 0.3.2 was already locked; only the desktop dependency edge is added.

The app initializes its actual locale after GPUI initialization and before the
first window. The typed `UiMessage` catalog covers the language dialog and
generated workspace/replay/error window titles. Legacy feature text, typed/raw
worker errors, terminal output, arbitrary user data and saved labels are not
implicitly translated. System locale is recomputed at startup and explicit Apply,
not continuously. Linux reads effective message locale/environment; other
platforms call sys-locale. Unreadable settings are retained; runtime falls back
to system and panel displays the failure. No repair or save at startup.

## Actual dialog integration contract

Independent `LanguageDialog::open(window, cx)` requires active window, no active
dialog or drag and caller-confirmed exclusive workspace surface. Workspace owns
the returned `Option<LanguageDialog>`: include it in operation/hotkey/scope gates,
invalidate unadmitted Files/profile/jump/IME-related action tickets where relevant
before opening, preserve pending/unknown accepted receipts. Do not require an
active SSH pane (language can be changed in an empty workspace). Toolbar label
`localization::tr(cx, UiMessage::Language)`. Poll `should_close(window)` and
consume `close(window,cx)` on cancel, focus/activity loss, external dialog close,
layout/owner conflict, tab switch or window close. Close-by-id is exact and
retire-first; keep the workspace exclusion until closed. No arbitrary focus
restoration or subsequent operation while old dialog remains active. If the
workspace invalidates scope outside normal polling, immediately close before
allowing a new action. No changing language from a hotkey that bypasses this.

The dialog reads one exact revision at open/reload, chooses only a language draft,
and does no write until explicit Apply. Save preserves all other preference fields
using existing exact-document CAS. No implicit retry; save uncertainty leaves the
actual running locale unchanged, disables Apply and demands explicit reload;
reload discards draft and displays exact current saved preference. Confirmed
save publishes current runtime, toolkit locale, refreshes windows and updates the
workspace title, with no restart/reconnect/worker command or keymap mutation.
Focus/window loss permanently retires dialog; stale callbacks no longer save.
This is a local bounded synchronous user-initiated write, matching the existing
terminal global display settings save pattern.

## Acceptance

Root must connect actual Workspace toolbar and exclusion before compiling. Run
workspace fmt, strict Clippy and normal tests including `localization::tests` and
`language_ui::tests`. The latter verifies no write on discard, exact stale CAS
without overwrite, explicit reload and preservation of non-default shortcut.
Fixture files are in isolated temporary directories. Native GUI verification:
English↔Chinese options, same connected pane/session/generation/scrollback/IME
and no network bytes on change; safe actual modal focus, cancel, close, tab switch,
late callback and unreadable config. Windows/macOS system language detection and
toolkit widget text are separately platform-tested. No real GUI acceptance from
source-only tests.

## Remaining migration

Gradually move actual workspace/toolbar/empty state, terminal statuses and
connection/profile forms to typed keys; then Files/editor/transfer, vault,
protocol/backup/tools/AI/MCP; measure actual untranslated review surfaces and
migrate parameterized typed errors independently from untrusted remote text.
Do not claim complete Chinese/English parity before those slices and real GUI
acceptance. No shortcut dispatch is added by this slice.
