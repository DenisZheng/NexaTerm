# Reviewed fresh MCP monitor groundwork (not an exposed tool)

Tauri 98fb921 `src-tauri/src/mcp.rs:1005–1020` invokes fixed remote
hostname, uptime, free and df commands for a fresh monitor sample.
The native metadata-only MCP service does **not** yet offer that tool.
This slice defines only the fixed probe and a local typed, bounded
disclosure review. It does not create or invoke a command, SSH session,
broker, tool schema, listener, credential access or data disclosure
automatically.

The new Linux scope is deliberately narrow: hostname, uptime, load
averages, selected memory/swap counters and local filesystem disk usage.
It uses the native constant-script quotation helper and strict existing
section, host/memory, and disk parsing. Empty OS/core sections are structural
only; no OS release/per-core counters are read. No process list, PID, NIC,
address, route, remote mount selection, GPU, arbitrary command or shell
argument from a client. `df -P -B1 -l` intentionally selects local
filesystems (a narrower scope than the former Tauri probe); no network
utility invocation. No claim about underlying OS filesystem activity
outside the control of the script. The source exit marker distinguishes
nonzero df exit from a successful full section; unavailable and partial
results are explicit, no synthetic zeros or fabricated successful sample.

The existing remote exec layer owns its independent exact authenticated
SSH generation, one pending channel, 10-second deadline, 256 KiB output
cap, cancellation and no automatic retry. The new parser further requires
a complete zero-exit outcome without unexpected stderr, at most 128 KiB
raw sample, exact ordered frames and input structure, checked numeric
values; up to 20 mount rows and 16 KiB exact normalized JSON. Extra valid
mount rows are explicitly truncated by count, malformed data anywhere
rejects the sample. Never disclose df filesystem source (can contain
account/network path material), raw stderr, raw stdout or the arbitrary
command. Hostname and mount-point strings are untrusted private data; the
trusted local user must review the exact normalized output before approving
it. Unicode/visible-field limits are conservative; no comprehensive secret
detector or guarantee that a compromised SSH host tells the truth.
A declined review or failed/incomplete result exposes no approved JSON;
incomplete result retains the existing may-have-run status without raw text.

Pure `ProbeReview::approve` provides the fixed `ReviewedCommand` and
move-only `PendingProbe`; the caller must separately establish explicit
recipient, exact live pane/generation, current catalog and service request
authority before any dispatch. The pending token consumes one actual
outcome; `DisclosureReview` previews exact JSON and a further explicit
local approval produces a move-only approved result; caller must recheck
owner/lease/cancellation and actual bounded MCP reply/write. No token here
can act on the network or substitute cached data for a fresh result.
The actual deferred Gateway/Workspace adapter and authorization lane are
separate subsequent slices; `server_monitor` remains unadvertised.
No shell invocation in these synthetic parser tests.
