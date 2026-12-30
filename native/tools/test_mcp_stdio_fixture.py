"""Run the synthetic-only native MCP example as an actual local subprocess.

Usage: python3 tools/test_mcp_stdio_fixture.py target/debug/examples/native_mcp_stdio_fixture
The program is explicitly given only synthetic requests and a temporary cwd/home,
no production catalog or remote service. No third-party dependencies.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

MAX_FRAME = 64 * 1024


def message(method, identifier=None, params=None):
    result = {"jsonrpc": "2.0", "method": method}
    if identifier is not None:
        result["id"] = identifier
    if params is not None:
        result["params"] = params
    return result


def call(identifier, name, arguments=None):
    return message("tools/call", identifier, {"name": name, "arguments": arguments or {}})


def encode(messages):
    return "".join(json.dumps(m, ensure_ascii=False) + "\n" for m in messages).encode("utf-8")


def reply_content(response):
    return json.loads(response["result"]["content"][0]["text"])


def run(binary, data, approved):
    with tempfile.TemporaryDirectory(prefix="nexa-mcp-fixture-") as tmp:
        # Minimal process environment; do not forward auth/API variables.
        env = {key: os.environ[key] for key in ("PATH", "SystemRoot", "WINDIR") if key in os.environ}
        env.update({key: tmp for key in ("HOME", "USERPROFILE", "XDG_DATA_HOME", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TEMP", "TMP")})
        proc = subprocess.run(
            [str(binary)] + (["--approved-synthetic"] if approved else []),
            input=data, capture_output=True, cwd=tmp, env=env, timeout=8, check=True,
        )
        assert not proc.stderr, "fixture must not print diagnostics during valid runs"
        assert not list(Path(tmp).iterdir()), "fixture unexpectedly wrote local data"
        lines = proc.stdout.splitlines()
        assert all(len(line) <= 128 * 1024 for line in lines)
        assert all(line for line in lines)
        return [json.loads(line) for line in lines], proc.stdout


def main(binary):
    initialize = message("initialize", "hello", {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "synthetic-probe", "version": "1"}})
    initialized = message("notifications/initialized")
    base = [
        initialize, initialized,
        message("tools/list", 1, {}),
        call(2, "list_connections"),
        call(3, "get_connection", {"connection_id": "fixture-a"}),
        call(4, "get_connection", {"connection_id": "fixture-hidden"}),
        call(5, "get_connection", {"connection_id": "fixture-unknown"}),
        call(6, "execute_command", {"command": "SYNTHETIC_DO_NOT_ECHO"}),
        message("ping", 7, {}),
    ]
    denied, wire = run(binary, encode(base), False)
    assert len(denied) == 8 and denied[0]["id"] == "hello"
    assert len(denied[1]["result"]["tools"]) == 2
    assert all(r["result"]["isError"] for r in denied[2:7])
    assert b"fixture-a" not in wire and b"SYNTHETIC_DO_NOT_ECHO" not in wire
    approved, wire = run(binary, encode(base), True)
    assert len(approved) == 8 and approved[0]["result"]["protocolVersion"] == "2024-11-05"
    assert len(approved[1]["result"]["tools"]) == 5
    rows = reply_content(approved[2])["connections"]
    assert len(rows) == 1 and rows[0]["id"] == "fixture-a" and rows[0]["name"] == "Synthetic A 雪"
    assert reply_content(approved[3])["connection"] == rows[0]
    assert approved[4]["result"] == approved[5]["result"]
    assert approved[6]["result"]["isError"] and approved[7]["result"] == {}
    assert b"fixture-hidden" not in wire and b"SYNTHETIC_DO_NOT_ECHO" not in wire
    oversized, wire = run(binary, b"x" * (MAX_FRAME + 1) + b"\n" + encode(base), True)
    assert len(oversized) == 1 and oversized[0]["error"]["message"] == "frame limit"
    assert b"fixture-a" not in wire
    partial, _ = run(binary, encode([initialize])[:-1], True)
    assert len(partial) == 1 and partial[0]["error"]["message"] == "partial frame"
    duplicate, wire = run(binary, b'{"jsonrpc":"2.0","id":1,"method":"ping","method":"SYNTHETIC_DO_NOT_ECHO"}\n', True)
    assert len(duplicate) == 1 and duplicate[0]["error"]["code"] == -32600
    assert b"SYNTHETIC_DO_NOT_ECHO" not in wire
    ids, _ = run(binary, encode([initialize, initialized, message("ping", 8, {}),
        call(8, "list_connections"), call("8", "list_connections")]), True)
    assert len(ids) == 4 and ids[1]["id"] == 8 and ids[1]["result"] == {}
    assert ids[2]["error"]["code"] == -32600
    assert ids[3]["id"] == "8" and reply_content(ids[3])["connections"][0]["id"] == "fixture-a"
    print("PASS: six actual fixture subprocess cases; status-only, explicit grant, hidden-id/forbidden tool, bounded/partial/duplicate frames and typed request-id reuse; isolated cwd/home unchanged")


class McpStdioFixtureTest(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("NEXATERM_MCP_FIXTURE_BINARY"),
                         "opt in with an explicitly built synthetic fixture binary")
    def test_actual_fixture(self):
        main(Path(os.environ["NEXATERM_MCP_FIXTURE_BINARY"]).resolve(strict=True))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit("provide the compiled synthetic fixture executable path")
    main(Path(sys.argv[1]).resolve(strict=True))
