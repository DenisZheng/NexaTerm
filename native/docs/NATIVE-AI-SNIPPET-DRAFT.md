# Reviewed AI suggestion → local command-library draft

A distinct explicit review action hands the exact eligible single-line
candidate from the completed AI response to a **new** local command-library
editor. The source task/revision/span/root owner and the same one-shot review
nonce used by Copy and sender drafts are checked before opening. The action
label and explanation include clearing the completed AI receipt **only**
after the inert editor has actually opened. The previous receipt survives
failed admission, unavailable store, an existing library draft, text
normalization, or immediate modal dismissal; defensive clear failure rolls
back only the new editor. Conversation persistence is a separate action.

The fresh draft has only command text, no title, description, group, tags,
favorite, usage, selected terminal or history. The user must enter metadata,
review current text and explicitly Save. AI-origin command eligibility checks
run again at Save, including inside the core creation boundary. These are
bounded lexical/privacy heuristics, not safe-execution or comprehensive secret
detection. Do not insert sensitive data. The existing whole-catalog CAS,
unique new ID and validation apply: stale catalog writes fail, no overwrite
or automatic retry/reload. Ordinary user-authored snippet behavior is
unchanged. Hidden/resumed seeded panels remain without a send target and
without command-history access. After saving, the ordinary library can be
closed and reopened deliberately as a separate action to select targets.

No automatic snippet persistence, command dispatch, API call, history,
clipboard or usage change. No Tauri conversation-model prose/multi-line
command extraction beyond the existing explicitly fenced eligible subset.
Tests use temporary synthetic catalogs, not user data. Actual visual/native
desktop validation is separate.
