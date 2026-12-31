# Native localization slice: connection organizer and quick search

Source baseline: cumulative native tree f0c1f7f9f87e0664fded0606571f2bf6e9136c41.
Tauri reference 98fb921538c98163c545f67cdf0bb770ae5327be:
`src/shared/i18n/locales/{en,zh-CN}.json` paired equivalents, e.g.
`common.cancel`, `connectionHome.searchAria`, `connectionHome.favorites`,
`connectionSearch.recent`, `connectionDialog.field.username`,
`connectionDialog.auth.privateKey`, `connectionPane.save`,
`connectionPane.delete`; native-specific trust/route/safety copy is translated
directly from its actual Chinese source. No new dependency or translation engine.

The actual UI in these files now consumes the typed paired catalog:
- `workspace_profiles.rs`: initial search placeholder, new/temporary/duplicate/
  save/edit/import and migration preview, split picker, profile field captions,
  route/jump/proxy/auth review and vault-binding restriction labels; common
  action feedback. Existing search entity observes language updates to change
  presentation placeholder only, without altering value, focus or selection.
- `workspace_profiles/organizer_ui.rs`, `organizer_ui/drag.rs`: Favorites/
  recent/groups/ungrouped and empty states, row actions, group edit/assign/delete
  confirmation including exact counts, drop success and stale notices.
- `workspace/global_search.rs`: dialog title, search placeholder, key hint,
  no-password warning, temporary row, ungrouped display and typed stale notice.
- `workspace_profiles/connection_test.rs`: discover/verify/test controls,
  most typed outcomes, dynamic unverified/mismatch pin and proxy review,
  literal credential labels/placeholders and plaintext/re-entry/cancellation
  warnings.
- `localization.rs`: static typed pair keys plus typed parameterized
  `ConnectionText` variants; data arguments inserted exactly once as strings,
  never evaluated as format templates. Existing paired-catalog completeness
  test covers new keys; additional test verifies arbitrary supplied data and
  count preservation in both variants.

No changes to profile IDs, persisted labels/group names/generated duplicate suffix,
address parsing, trusted fingerprint handling, auth bytes or route, secret
handling, reviewed action guards, shortcuts, terminal behavior or transport.
Language switch does not modify elapsed status, connection attempts or user text.
The old public route-suffix helper retains Chinese for other consumers not migrated;
internal organizer call sites choose actual locale. Plain protocol tokens and
raw user values/errors are not translated. Already stored one-off status strings
may stay in their original language until the next event. Pure I/O and worker
error messages, migration operation result text, external store/credential errors,
MobaXterm/portable backup/batch/external tools and other workspaces remain separate
migration tasks.

Verification: parent warm compile/strict tests pending. Independent fmt and
exact diff checks only; no physical GUI, SSH, user data or credentials. GUI
acceptance should check immediate visible language change without losing search
value, current sessions or modifying keyboard focus, with selected user labels
unchanged; include group-delete count, pin mismatch/observed text, credential
prompts and forbidden-password/stale messages in each language.
