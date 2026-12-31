# Native AI HTTP transport (standalone boundary)

Source base: native AI protocol tree 8629e13f1d1e6c4303bc08a14b4e2bf0ac70f484. The HTTP transport consumes only that module's move-only PreparedRequest and an optional explicit new ApiKey; no UI entry, history capture, credentials persistence, configuration writes or terminal command execution is introduced.

- Direct locked Hyper HTTP/1 POST to precisely the canonical reviewed endpoint. Native OS root trust + Rustls hostname/IP verification for HTTPS, standard TLS 1.2/1.3 with ring (no post-quantum suite), no custom verifier, root insertion or key logging. Native-cert loader honors OS trust configuration; it is not independent of the workstation trust policy. Numeric loopback HTTP only (local provider use, plaintext); no external plaintext endpoint. Caller must explicitly review the exact endpoint, model, context/questions and one request. No inference that an endpoint is operated by a particular vendor.
- No system proxy, redirect service, canceled-request retries, pooled idle connections, alternate credentials or fallback. Connection: close. Explicit bearer or x-api-key, Anthropic protocol version; absent credentials means the caller consciously chose a no-auth request. All temporary ApiKey String storage zeroized; Hyper HeaderValue internally copies bytes and is marked sensitive (does not guarantee all allocator or TLS memory copies zeroized). No request/response Debug, body errors or secrets logged by this boundary; no provider error text is surfaced. UI must avoid logging raw inputs, rendered deltas, provider endpoint or request objects.
- The finite 120s overall deadline covers trust loading, connection, response and stream processing; 30s per-body-frame idle deadline; HTTP/1 receive-header buffer max 32KiB, max 64 header fields. Status code alone for non-2xx; accept exactly one text/event-stream content type (optional parameters), absent or identity encoding, no decompression/redirect/HTML body. Existing protocol limits wire/event/output sizes and requires protocol completion marker. Callback must be nonblocking and generation-bound; response deltas treated as plain data, not commands.
- Pre-canceled request returns CancelledBeforeDispatch, no connection attempt. Once processing begins, cancellation/timeout/transport failure conservatively PotentiallySent; no provider processing/billing rollback implied. Trust loading may finish in detached blocking task after cancellation; that task has no key/body/socket. No auto resend.
- Tests exclusively synthetic numerical-loopback, including OpenAI and Anthropic exact wire markers, headers, UTF-8 response splits, no redirect to second listener, no provider error body, distinct incomplete/non-SSE/cancel cases, transport idle and rejected encoding/duplicate content type, local socket closure after cancel, self-signed TLS rejection without any trust modifications. Fresh ephemeral test-only TLS identities are generated in memory using rcgen; no private key fixture, OS trust modification or production trust override. Standard-verifier controls cover the correct IP SAN, wrong SAN and wrong root. No live provider, actual API key or remote network use.
- Current remaining integration: owner/generation-bound request review and cancellation UI, exact provider settings, output presentation, local/real host opt-in acceptance; three-platform real native trust and GUI acceptance remain separate.

## Completed-response local command candidate review

An independent native local suggestion module and completed-result UI now
expose a deliberately restricted subset of Tauri's command cards
(98fb921 AiAssistantPanel.tsx:914–979,1362–1565; ai_assistant.rs:1719–1957).
Tauri also guessed plain lines, merged script lines, and sometimes interpreted
unfinished fences, which does not fit the native single-line command
boundary. This implementation extracts only strictly closed, explicitly
labelled sh/shell/bash/zsh/fish single-line code fences from a **protocol
completed** response, not streaming/canceled/error output. Other Markdown
fences (including cmd/PowerShell, unlabelled, nested, unfinished or multiline
scripts), prompt/prose/output guesses, heredocs/continuations and invalid
controls are not turned into actionable candidates. The original untrusted
reply remains visible. Bounds: 1 MiB input, 16 suggestions, 32 KiB total and
native strict 4096-byte single-line command validation; source byte spans and
digests bind exact original text, with no flattening or prompt stripping.
Duplicates/omissions are counted without reprinting sensitive candidates.

Reuses native macro privacy regex and Tauri-derived secret indicators;
interactive authentication/possible credentials are conservatively omitted.
This does not prove the absence of unknown secrets, and is not automatic
redaction of the original response. Typed local risk flags cover deletion,
disk writes, download-and-execute, shutdown, network/service, permissions,
composition and apparent mutation, not full shell interpretation or approval
to execute. Unflagged is explicitly not “safe.” The result stores no
duplicate command strings, only bounded spans/digests/flags.

A candidate card opens a read-only exact-text local review. A distinct
deliberate Copy action consumes a one-shot nonce and requires the original
AI panel/task/completed revision/source tab/pane generation/files and close
context, current active focus/no composition, and unchanged candidate span.
Focus/owner change invalidates the pending review; late or wrong card/nonce
cannot copy another candidate. The only side effect is the user's explicit
system clipboard copy; no terminal input, command sender dispatch, model
request, command library write, secret persistence or execution is performed.
The clipboard may expose its contents; risk warnings are not authority to
run a command. The original response remains available until the normal
explicit result-clear action. No real provider or user clipboard is used
in automated tests; the desktop copy gate uses a fake sink.

Tauri's broader prose command extraction, script/multiline operations,
command sender handoff, snippet-save and deliberate send are not implemented
by this slice. No distinct “terminal optimizer” UI exists in the fixed Tauri
source; the existing reviewed question/context request remains available
for troubleshooting/generation and no optimization request is auto-sent.

## Explicit AI candidate → original-pane command sender draft

A distinct destination action is now available in the same exact local
candidate review. The user is warned that a **successful** fresh sender
opening clears only the completed AI result and closes its panel; saving
the conversation is a separate normal action. The same one-shot review
nonce is consumed for either Copy or sender handoff, not both, and requires
unchanged completed task/revision/candidate span/digest/original owner and
current active AI scope. Preflight and failed/retired modal opening retain
the old AI result; no automatic fallback or result clear on failed open.
The current AI panel is parked only during this synchronous, explicitly
reviewed action so the existing ordinary modal admission checks remain
authoritative. The completed exact worker receipt is then cleared only
after the new inert sender exists; a defensive clear failure closes that
new inert modal and restores the old AI panel, never queues anything.

The seed is the exact unmodified single-line candidate (widget roundtrip
checked), and the new sender roster contains only the original currently
connected SSH pane with its exact generation. Empty target selection,
zero revision and no review/queue/CR decision are initialized; the user
must independently select that pane, edit/review if needed, and use the
normal fresh confirmation. No target preselected or broadened, no
terminal bytes on handoff. Current edited AI-origin text is checked
against the same bounded single-line/known-command/possible-credential
heuristic at draft preparation and again at the actual admission boundary;
it is not proven safe. The provenance stays AI-origin even after editing.
The history button is disabled and backend rejects the record=true route
for this draft, preserving ordinary sender/history behavior. No command
history or snippet write on handoff, no automatic send, API request,
clipboard copy or connection. Original exact target/roster/generation
preflight and actual queue receipt semantics remain unchanged. This is
the Tauri insert-to-command-sender equivalent with conservative
single-line/one-origin restrictions; broader script/multiline and new
snippet-save handoff are still separate work.

Tests use only synthetic strings, fake local review sinks and target
records; no actual endpoint/terminal/clipboard/API/user data is accessed
by the new fixtures.
