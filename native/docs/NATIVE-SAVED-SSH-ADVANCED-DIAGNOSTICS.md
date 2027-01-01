# Explicit advanced direct SSH diagnostics

Tauri's saved and transient SSH tests use resolved connect/auth/keepalive
options and authenticate without a PTY (pinned baseline 98fb921:
commands.rs connection_test / connection_test_profile and terminal/session.rs
ReusableExecSession). The native advanced direct diagnostic lane now reuses
the existing singleton background test worker, TestGate cancellation and
pinned SSH authentication, with the exact applied typed options.

Discovery observes the key and rejects it (unverified fingerprint only).
Pin verification uses the trusted SHA256 and performs no auth. Login uses
the selected credential type; host pin succeeds before key read or password
submission. Connect deadline covers TCP plus SSH handshake. Auth deadline
starts after the pin and covers key loading/decryption plus request; the
monotonic budget is checked immediately before submission, including after
the diagnostic receipt gate. Connect-timeout, auth-timeout before request
or possibly submitted, and cancellation before auth or possibly submitted
are distinct typed receipts. A generic timeout is unchanged for the ordinary
test route. No automatic replay or alternate auth. No SSH session channel,
PTY, shell, exec, SFTP, output-log capture or encoding probe is opened.

The profile form explicitly tests the current applied draft (possibly unsaved)
including frozen options. An open/invalid advanced subdraft cannot test.
Review displays exact connect/auth/keepalive and encoding, with explicit
no-terminal/encoding-probe scope. Existing source saved row is rechecked
before worker start, before one-shot credential submission and before applying
a result/prompt. Scope, token, current draft, composing IME, secret reset and
worker cancellation use the existing reviewed form protections. Explicit
advanced cancellation retains the actual worker receipt without a new
credential prompt or replay; context loss cancels and drops stale results.
Proxy, jump and vault advanced combinations remain unsupported, not ordinary
fallback.

Synthetic loopback fixtures exercise observation/verify without auth, wrong
pin before missing key read, exact key/password auth without channels,
stalled connect deadline/cancel, delayed password timeout/cancel with exactly
one attempt, and ordinary/proxy regression in the same serialized worker
fixture. Pure gate tests distinguish no submission from possible submission.
No actual server, user credentials, identity paths, clipboard or files used.
