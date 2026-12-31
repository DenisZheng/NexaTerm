# Mature local formatter worker (native candidate)

This slice reuses the project's earlier native formatter prototype (tree
`c126051164903c97be2ebe35879657f01e273702`, based on `17f7863`) rather than
introducing a new parser or formatter. It adds the worker entry, locked
dependencies, source modules, and tests to the current native source. It does
**not** yet change the editor's buttons, draft-ticket routing, or remote save.

- Strict `.json` retains `session_core::editor_format::format_json` and the
  existing GUI path. The worker rejects the JSON mode, and the optional future
  language client delegates strict JSON to that same core with its existing
  typed-error mapping; no alternative JSON formatter is substituted.
- `.jsonc`: dprint JSON 0.21.1 and jsonc-parser 0.28.0; require preserved
  raw token order/lexemes, precise comment line anchors and trailing commas.
- JS/TS family: dprint TypeScript 0.100.0, its locked SWC parser/tokens and
  existing AST/token/comment verification; explicit JS, MJS, CJS, JSX, TS,
  TSX extensions. No guessing dialect from file contents.
- CSS, SCSS, Less: Malva 0.16.1 and Raffia 0.13.0; compare parsed structure and
  protected raw selectors, values, comments. No running a Sass/Less compiler.
- HTML/HTM: markup_fmt 0.28.0, quick-xml lexical guard and html5ever DOM
  verification; preserve text and raw attribute lexemes; reject unsupported
  or ambiguous markup and Angular-style `.component.html`. When full
  formatting cannot be verified, conservative opening-tag formatting may be
  used only if it passes the same verification.
- The client `editor_format_worker::Language::{for_path,input_limit,button,format}`
  is prepared for a separate GUI integration. Call on the bounded background
  path, never block the GUI event thread; bind exact captured draft, file
  identity, pane/generation, presentation and conflict state; revalidate the
  original physical BOM/line-ending/size format before accepting a result.
  Format changes must be editor undoable, must not change the saved baseline,
  and must never trigger a remote write or auto-save.
- Internal argument `--internal-format-worker-v1 <mode>` is recognized before
  GUI initialization, profile/config reads or localization startup, accepts
  only whitelisted mode, with no extra argument. Child process is the running
  application, gets bounded normalized UTF-8 over stdin, and returns exactly
  one status byte (0 unchanged, 1 bounded normalized UTF-8 payload, 2 refusal),
  no source in args, parser diagnostics or stderr forwarded. Existing bounded
  concurrent pipe exchange uses 128 KiB cap, three-second deadline, explicit
  kill/reap on failure; it clears the environment except Windows SystemRoot.
  No project config, external formatter process, extension execution or
  dependency loading is requested.
- Conservatively refuses invalid input, unsupported/dubious syntax, unsafe
  token changes, over-cap, or timeout. This is not arbitrary-language semantic
  equivalence proof. Preserve the current draft and show a refusal when a
  result cannot be justified. Actual UI integration and target-platform
  acceptance remain separate from this worker-only source slice.

The old warm prototype's actual worker tests passed 7/7 when rerun by the
root agent. The new rebased candidate has its own tests and validation.
Offline Cargo lock resolution adds exactly 44 existing-prototype package
identities (no removal or unrelated version change). See
`native/licenses/README.md` for exact cached license checks and the explicit
remaining SWC source-notice review before formal distribution. No network
fetch or real project documents are required.
