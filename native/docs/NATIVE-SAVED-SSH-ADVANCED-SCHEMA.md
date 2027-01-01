# Saved advanced direct SSH options (schema and fail-closed entry points)

This change persists an explicit validated nonsecret policy, without migrating
existing saved connections or enabling a new GUI connection path. An absent
`advanced` field continues to use the original native policy (UTF-8, existing
combined startup deadline and keepalive). It does not silently adopt Tauri
defaults.

V5/V6 saved SSH row optional field, for example:

```json
"advanced": {
  "connect_timeout_ms": 30000,
  "auth_timeout_ms": 45000,
  "keepalive_interval_ms": 20000,
  "terminal_encoding": "gbk"
}
```

The DTO has exactly four required fields; canonical encoding labels only:
utf-8, gbk, gb18030, big5, euc-jp, shift-jis, euc-kr. ISO-2022-JP remains
unsupported. All values go through the existing AdvancedOptions constructor;
connect/auth 1000..300000 ms, keepalive 5000..600000 ms. Explicit null,
unknown fields, noncanonical labels and out-of-range values fail closed.
Legacy versions 1–4 reject any advanced field, even null. Older native builds
reject a nonempty new optional field via their strict row schema.

The reviewed single direct saved route freezes the exact row, rechecks it
under the catalog lock at admission, and supplies the validated target and
options together. The dedicated core PaneSession route now consumes this ticket; no GUI entry yet. Ordinary target()
rejects any explicit advanced policy, including UTF-8 advanced; no default
fallback. Proxy/jump (including a parent), vault, ordinary pin-only diagnostics, group
and split admission, forwarding, X11, temporary launch and existing workspace
snapshot routes cannot use it. Old snapshot bindings reject a changed
advanced row; new capture excludes the whole unsupported tab. Ordinary
editor and duplication preserve options; ordinary save/duplicate reject
accidental stripping. The explicit save_with_advanced_options API provides
CAS-bound future change/reset.

Portable metadata v2 now represents these four values for selected advanced
rows; explicit portable v1 compatibility export refuses the entire selection.
Advanced existing same-user/endpoint rows with differing policies are blocked
conflicts, not ExistingExact against legacy portable documents. Legacy local
migration remains strict; unsupported Tauri advanced rows remain skipped by
the existing migration exporter. Migration v2 is not implemented here.

Dedicated reviewed GUI admission/reconnect, profile advanced settings editor,
and typed key/IME integration are described in their own slices. Portable V2
has an explicit preview; see NATIVE-PORTABLE-METADATA.md. See
NATIVE-SAVED-SSH-ADVANCED-PANE.md for the actual core route and raw-log fixture;
NATIVE-SAVED-SSH-ADVANCED-DIAGNOSTICS.md describes the explicit diagnostic route. No actual
remote service, user profile, secret or hardware is used by the schema tests.
