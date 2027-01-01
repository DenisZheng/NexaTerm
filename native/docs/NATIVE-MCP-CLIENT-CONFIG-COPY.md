# Explicit Streamable HTTP client configuration copy

Fixed Tauri 98fb921 SettingsView.tsx:990–1078,1587–1644 provides copyable
client configuration snippets. Native manual metadata-only MCP now gives
the exact currently ready numeric loopback server's JSON configuration with
an inert bearer placeholder preview:

```json
{
  "mcpServers": {
    "nexaterm": {
      "type": "streamable-http",
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {
        "Authorization": "Bearer <ONE-SHOT-BEARER>"
      }
    }
  }
}
```

Port in the actual preview/copy is the exact user-reviewed ready socket
(nonzero numeric 127.0.0.1 only). The user explicitly chooses **raw bearer**
or **client JSON with bearer**; this consumes the same one-shot worker
presentation and local claim per generation. No second disclosure with the
other format, and no automatic rotation/retry. Existing profile context,
window activation and pending request identity/generation/endpoint/lease
checks are still required for the actual token receipt; an overlay or drag
also denies disclosure. The exact move-only secret rechecks live authority
once more before delivering formatted bytes to the single deliberate
clipboard sink. A stale receipt is discarded and the service is stopped per
the existing fail-closed flow.

No raw bearer in preview, retained UI state, persisted files, logs or process
arguments. The payload explicitly includes a secret: the system clipboard
and its copies cannot be recalled or promised private; rotate/stop/expiry
invalidates future access, not already disclosed metadata. No client install,
configuration-file write, process launch, SSE, stdio packaging or LAN listener
claim. The user may manually configure a compatible client; this format is
not an assertion of compatibility with every external Agent. The older
stdio disclosure supports only an independently selected offline snapshot
reader. Tests use fake sinks and a synthetic pure policy bearer, without
actual clipboard, service launch or external tools.
