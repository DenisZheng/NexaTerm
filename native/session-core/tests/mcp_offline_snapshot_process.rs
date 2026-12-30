//! Explicitly run only the compiled offline reader with synthetic artifact
//! and temporary fake home. No real user profile, service or network.
use serde_json::{Value, json};
use session_core::mcp_protocol::{
    ConnectionProjection, SnapshotReview,
    offline_snapshot::{ApprovedOfflineSnapshot, OfflineSnapshotReview},
};
use std::{
    io::Write,
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
const BINARY: &str = env!("CARGO_BIN_EXE_nexaterm-native-mcp-snapshot");
fn checked_doc(seconds: u16) -> ApprovedOfflineSnapshot {
    let row = ConnectionProjection::new(
        "fixture-a".into(),
        "Synthetic A 雪".into(),
        "fixture.invalid".into(),
        22,
        "fixture-user".into(),
    )
    .unwrap();
    OfflineSnapshotReview::new(
        SnapshotReview::new(vec![row]).unwrap(),
        "synthetic recipient".into(),
        seconds,
    )
    .unwrap()
    .approve(true)
    .unwrap()
}
fn command(home: &Path, path: &Path, hash: &str) -> Command {
    let mut c = Command::new(BINARY);
    c.env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home)
        .env("APPDATA", home)
        .env("LOCALAPPDATA", home)
        .current_dir(home)
        .args(["--snapshot-file"])
        .arg(path)
        .args(["--sha256", hash])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    if let Some(v) = std::env::var_os("SystemRoot") {
        c.env("SystemRoot", v);
    }
    c
}
fn collect(mut child: Child, timeout: Duration) -> Output {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("synthetic child did not exit within bound");
        }
        thread::sleep(Duration::from_millis(10));
    }
}
fn rpc(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}
fn init() -> Value {
    rpc(
        1,
        "initialize",
        json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}),
    )
}
fn call(id: u64, name: &str, args: Value) -> Value {
    rpc(id, "tools/call", json!({"name":name,"arguments":args}))
}
#[test]
fn actual_explicit_reader_only_returns_exact_reviewed_offline_rows_and_no_fake_catalog() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let home = dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let home = dir.path().to_path_buf();
    let home = home.as_path();
    let fake = home.join("NexaTermNativePreview");
    std::fs::create_dir(&fake).unwrap();
    let catalog = fake.join("profiles.json");
    let fake_content = b"PRIVATE_SYNTHETIC_CATALOG_B_MARKER";
    std::fs::write(&catalog, fake_content).unwrap();
    let doc = checked_doc(30);
    let file = home.join("explicit.nxpmcp");
    std::fs::write(&file, doc.as_bytes()).unwrap();
    let msgs = [
        init(),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        rpc(2, "tools/list", json!({})),
        call(3, "get_nexaterm_mcp_status", json!({})),
        call(4, "list_connections", json!({})),
        call(
            5,
            "get_connection",
            json!({"connection_id":"fixture-hidden"}),
        ),
        call(6, "get_connection", json!({"connection_id":"unknown"})),
        call(
            7,
            "execute_command",
            json!({"command":"SYNTHETIC_DO_NOT_ECHO"}),
        ),
    ];
    let input = msgs
        .iter()
        .map(|v| v.to_string() + "\n")
        .collect::<String>();
    let mut child = command(home, &file, doc.sha256()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = collect(child, Duration::from_secs(5));
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let wire = String::from_utf8(output.stdout).unwrap();
    assert!(
        !wire.contains("PRIVATE_SYNTHETIC_CATALOG_B_MARKER")
            && !wire.contains("SYNTHETIC_DO_NOT_ECHO")
    );
    assert_eq!(std::fs::read(&catalog).unwrap(), fake_content);
    assert_eq!(std::fs::read(&file).unwrap(), doc.as_bytes()); // no consume/delete
    let out = wire
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(out.len(), 7);
    assert_eq!(
        out[0]["result"]["serverInfo"]["name"],
        "nexaterm-native-mcp-offline-snapshot"
    );
    assert_eq!(out[1]["result"]["tools"].as_array().unwrap().len(), 5);
    let status: Value =
        serde_json::from_str(out[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["status"]["offline_snapshot"], true);
    assert_eq!(status["status"]["fixture_scope"], false);
    assert_eq!(status["status"]["remote_enabled"], false);
    let metadata: Value =
        serde_json::from_str(out[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["connections"].as_array().unwrap().len(), 1);
    assert_eq!(metadata["connections"][0]["id"], "fixture-a");
    assert_eq!(out[4]["result"], out[5]["result"]);
    assert_eq!(out[6]["result"]["isError"], true);
}
#[test]
fn wrong_hash_and_unreviewed_cli_fail_before_stdout_and_idle_expiry_closes_owned_process() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    let home = dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let home = dir.path().to_path_buf();
    let home = home.as_path();
    let doc = checked_doc(20);
    let file = home.join("snapshot.nxpmcp");
    std::fs::write(&file, doc.as_bytes()).unwrap();
    let mut child = command(home, &file, &"0".repeat(64)).spawn().unwrap();
    drop(child.stdin.take());
    let out = collect(child, Duration::from_secs(3));
    assert!(!out.status.success() && out.stdout.is_empty());
    let child = Command::new(BINARY)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = collect(child, Duration::from_secs(3));
    assert!(!out.status.success() && out.stdout.is_empty());
    let short = checked_doc(4);
    let p = home.join("short.nxpmcp");
    std::fs::write(&p, short.as_bytes()).unwrap();
    let child = command(home, &p, short.sha256()).spawn().unwrap();
    // Keep the child's stdin open and idle. Its own deadline watchdog must
    // close exactly this synthetic reader, not another process.
    let started = Instant::now();
    let mut child = child;
    let stdin = child.stdin.take().unwrap();
    let out = collect(child, Duration::from_secs(7));
    drop(stdin);
    assert!(started.elapsed() < Duration::from_secs(7));
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
}
