//! Explicit offline stdio reader only. Not started automatically or yet
//! bundled by the native installer. No default data directory or live access.
use session_core::mcp_protocol::{offline_snapshot::SelectedOfflineSnapshot, serve};
use std::{
    io::{self, BufReader},
    path::PathBuf,
    process::ExitCode,
    thread,
};

fn run() -> Result<(), ()> {
    let mut args = std::env::args_os().skip(1);
    let (Some(file_flag), Some(path), Some(digest_flag), Some(digest)) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err(());
    };
    if file_flag != "--snapshot-file" || digest_flag != "--sha256" || args.next().is_some() {
        return Err(());
    }
    let digest = digest.to_str().ok_or(())?;
    let selected = SelectedOfflineSnapshot::read(&PathBuf::from(path), digest).map_err(|_| ())?;
    let (mut session, _owner, deadline) = selected.into_stdio().map_err(|_| ())?;
    // The reader is an immutable offline process (no writes/remote actions).
    // An idle or backpressured blocking stdio pipe must not outlive the lease.
    // The watchdog closes this exact process at expiry; output may be partial
    // if a peer stopped draining, never retried. No other process is killed.
    thread::Builder::new()
        .name("offline-snapshot-expiry".into())
        .spawn(move || {
            thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
            std::process::exit(0);
        })
        .map_err(|_| ())?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(
        &mut session,
        &mut BufReader::new(stdin.lock()),
        &mut stdout.lock(),
    )
    .map_err(|_| ())?;
    Ok(())
}
fn main() -> ExitCode {
    if run().is_ok() {
        ExitCode::SUCCESS
    } else {
        eprintln!("offline MCP snapshot unavailable or invalid");
        ExitCode::FAILURE
    }
}
