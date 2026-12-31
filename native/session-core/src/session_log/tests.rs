use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

fn owner() -> Owner {
    Owner {
        pane: 81,
        generation: 6,
    }
}
fn temp() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    // macOS's conventional temp-dir ancestor /var can be a symlink: use
    // the fixture's actual resolved ordinary directory as selected path.
    #[cfg(unix)]
    let path = dir.path().canonicalize().unwrap();
    #[cfg(not(unix))]
    let path = dir.path().to_path_buf();
    (dir, path)
}
fn reviewed(path: &Path, limit: u64) -> ReviewedDestination {
    PreparedDestination::prepare(path.to_owned())
        .unwrap()
        .review(owner(), true, limit)
        .unwrap()
}
fn wait(slot: &CaptureSlot, ticket: Ticket) -> Status {
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        let s = slot.status(ticket).unwrap();
        if !s.state.active() {
            return s;
        }
        assert!(Instant::now() < limit, "bounded fixture");
        thread::sleep(Duration::from_millis(2));
    }
}
#[derive(Default)]
struct Probe {
    bytes: Vec<u8>,
    flushes: usize,
    drops: usize,
}
struct Sink {
    probe: Arc<Mutex<Probe>>,
    max: usize,
    fail_after: Option<usize>,
    interrupted: bool,
    fail_flush: bool,
}
impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.interrupted {
            self.interrupted = false;
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut p = self.probe.lock().unwrap();
        let remaining = self
            .fail_after
            .map_or(usize::MAX, |n| n.saturating_sub(p.bytes.len()));
        if remaining == 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let n = self.max.min(b.len()).min(remaining);
        p.bytes.extend_from_slice(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.probe.lock().unwrap().flushes += 1;
        if self.fail_flush {
            Err(io::ErrorKind::Other.into())
        } else {
            Ok(())
        }
    }
}
impl Drop for Sink {
    fn drop(&mut self) {
        self.probe.lock().unwrap().drops += 1;
    }
}
fn sink() -> (Sink, Arc<Mutex<Probe>>) {
    let probe = Arc::new(Mutex::new(Probe::default()));
    (
        Sink {
            probe: probe.clone(),
            max: usize::MAX,
            fail_after: None,
            interrupted: false,
            fail_flush: false,
        },
        probe,
    )
}
#[test]
fn short_interrupt_partial_fault_and_flush_are_known_bytes() {
    let (mut sink, p) = sink();
    sink.max = 1;
    sink.interrupted = true;
    sink.fail_after = Some(2);
    let mut log = SessionLog::new(sink, 100);
    let result = log.append("中tail");
    assert_eq!(
        result.state,
        LogState::Failed(Fault::Io(io::ErrorKind::PermissionDenied))
    );
    assert_eq!(result.bytes_written, 2);
    assert_eq!(log.append("retry"), result);
    assert_eq!(log.stop(), result);
    assert_eq!(p.lock().unwrap().bytes, &"中".as_bytes()[..2]);
    assert_eq!(p.lock().unwrap().drops, 1);
}
#[test]
fn limit_boundary_zero_write_and_flush_failure_never_resume() {
    let (mut probe, p) = sink();
    probe.fail_flush = true;
    let mut log = SessionLog::new(probe, 5);
    let s = log.append("a中🙂");
    assert_eq!(s.bytes_written, 4);
    assert_eq!(s.state, LogState::Failed(Fault::Io(io::ErrorKind::Other)));
    assert_eq!(log.append("next"), s);
    assert_eq!(p.lock().unwrap().bytes, "a中".as_bytes());
    assert_eq!(p.lock().unwrap().flushes, 1);
    let (mut zero, _) = sink();
    zero.max = 0;
    assert_eq!(
        SessionLog::new(zero, 10).append("x").state,
        LogState::Failed(Fault::Io(io::ErrorKind::WriteZero))
    );
}
#[test]
fn strict_utf8_fragmentation_and_invalid_input() {
    let text = "a中文🙂\r\n\x1b[31m";
    for split in 0..=text.len() {
        let mut decoder = Utf8Chunks::default();
        let mut actual = decoder.push(&text.as_bytes()[..split]).unwrap();
        actual.push_str(&decoder.push(&text.as_bytes()[split..]).unwrap());
        assert_eq!(actual, text);
        assert!(decoder.pending.is_empty());
    }
    let mut decoder = Utf8Chunks::default();
    for byte in text.as_bytes() {
        decoder.push(&[*byte]).unwrap();
        assert!(decoder.pending.len() <= 3);
    }
    assert!(decoder.push(&[0xff]).is_err());
}
#[test]
fn explicit_owner_and_receipt_actual_file_and_fresh_capture() {
    let (_dir, base) = temp();
    let first = base.join("one.log");
    let second = base.join("two.log");
    let proof = PreparedDestination::prepare(first.clone()).unwrap();
    assert!(!first.exists());
    assert!(matches!(
        proof.review(owner(), false, DEFAULT_LOG_BYTES),
        Err(PathError::ConsentRequired)
    ));
    assert!(!first.exists());
    let mut slot = CaptureSlot::new(owner());
    let other = Owner {
        generation: 7,
        ..owner()
    };
    assert!(matches!(
        slot.start(other, reviewed(&first, 100)),
        Err(Admission::Stale)
    ));
    let wrong_review = PreparedDestination::prepare(first.clone())
        .unwrap()
        .review(other, true, 100)
        .unwrap();
    assert!(matches!(
        slot.start(owner(), wrong_review),
        Err(Admission::Stale)
    ));
    assert!(!first.exists());
    let tap = slot.start(owner(), reviewed(&first, 100)).unwrap();
    let ticket = tap.ticket();
    assert!(matches!(
        slot.start(owner(), reviewed(&second, 100)),
        Err(Admission::Busy)
    ));
    assert_eq!(slot.clear(ticket), Err(Admission::Busy));
    assert_eq!(tap.output(other, b"wrong"), OutputAdmission::Stale);
    for b in "中文🙂".as_bytes() {
        assert_eq!(
            tap.output(owner(), &[*b]),
            OutputAdmission::Queued { bytes: 1 }
        );
    }
    let stale = Ticket {
        capture_id: ticket.capture_id + 1,
        ..ticket
    };
    assert_eq!(slot.stop(stale), Err(Admission::Stale));
    slot.stop(ticket).unwrap();
    assert_eq!(tap.output(owner(), b"late"), OutputAdmission::Retired);
    let status = wait(&slot, ticket);
    assert_eq!(status.state, State::Stopped);
    assert_eq!(status.creation, Creation::Created);
    assert_eq!(status.bytes_written, 10);
    assert_eq!(fs::read(&first).unwrap(), "中文🙂".as_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    slot.clear(ticket).unwrap();
    assert!(slot.status(ticket).is_none());
    let new = slot.start(owner(), reviewed(&second, 100)).unwrap();
    assert_ne!(new.ticket(), ticket);
    assert_eq!(tap.output(owner(), b"old"), OutputAdmission::Retired);
    assert_eq!(slot.stop(ticket), Err(Admission::Stale));
    assert_eq!(
        new.output(owner(), b"new"),
        OutputAdmission::Queued { bytes: 3 }
    );
    slot.stop(new.ticket()).unwrap();
    assert_eq!(wait(&slot, new.ticket()).state, State::Stopped);
    assert_eq!(fs::read(&second).unwrap(), b"new");
}
#[test]
fn actual_limit_and_strict_utf8_terminal_receipts() {
    let (_dir, base) = temp();
    for (i, data, expected, state, limit) in [
        (
            0,
            "a中🙂tail".as_bytes(),
            "a中".as_bytes(),
            State::LimitReached,
            5,
        ),
        (1, &[b'x', 0xff][..], &[][..], State::InvalidEncoding, 100),
        (2, &[0xe4, 0xb8][..], &[][..], State::InvalidEncoding, 100),
    ] {
        let path = base.join(format!("{i}.log"));
        let mut slot = CaptureSlot::new(owner());
        let tap = slot.start(owner(), reviewed(&path, limit)).unwrap();
        assert!(matches!(
            tap.output(owner(), data),
            OutputAdmission::Queued { .. }
        ));
        slot.stop(tap.ticket()).unwrap();
        let result = wait(&slot, tap.ticket());
        assert_eq!(result.state, state);
        assert_eq!(result.bytes_written, expected.len() as u64);
        assert_eq!(fs::read(path).unwrap(), expected);
    }
}
fn fixture_entry(cap: usize) -> (Arc<Entry>, Receiver<Vec<u8>>, OutputTap) {
    let ticket = Ticket {
        owner: owner(),
        capture_id: 1,
    };
    let (sender, receiver) = sync_channel(cap);
    let entry = Arc::new(Entry {
        state: Mutex::new(Control {
            status: Status {
                ticket,
                state: State::Starting,
                bytes_written: 0,
                creation: Creation::NotCreated,
                overflowed: false,
            },
            sender: Some(sender),
        }),
    });
    let tap = OutputTap {
        entry: entry.clone(),
        ticket,
    };
    (entry, receiver, tap)
}
#[test]
fn deterministic_overflow_drains_only_accepted_prefix() {
    let (entry, receiver, tap) = fixture_entry(1);
    let bytes = vec![b'a'; CHUNK_BYTES * 3];
    assert_eq!(
        tap.output(owner(), &bytes),
        OutputAdmission::Overflow {
            queued: CHUNK_BYTES
        }
    );
    assert_eq!(entry.lock().status.state, State::Stopping);
    assert_eq!(tap.output(owner(), b"late"), OutputAdmission::Retired);
    let (sink, p) = sink();
    run_writer(&entry, receiver, sink, DEFAULT_LOG_BYTES, Format::Utf8);
    let s = entry.lock().status;
    assert_eq!(s.state, State::Overflow);
    assert!(s.overflowed);
    assert_eq!(s.bytes_written, CHUNK_BYTES as u64);
    assert_eq!(p.lock().unwrap().bytes, &bytes[..CHUNK_BYTES]);
}
#[test]
fn capacity_claim_is_bounded() {
    let count = AtomicUsize::new(0);
    for _ in 0..MAX_WORKERS {
        claim_worker_count(&count).unwrap();
    }
    assert_eq!(claim_worker_count(&count), Err(Admission::Capacity));
    assert_eq!(count.load(Ordering::Acquire), MAX_WORKERS);
}
#[test]
fn stop_and_drop_never_wait_for_blocked_disk_sink() {
    struct GateSink {
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }
    impl Write for GateSink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.started.send(()).unwrap();
            self.release.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let (entry, receiver, tap) = fixture_entry(1);
    let (started, started_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let worker_entry = entry.clone();
    let worker = thread::spawn(move || {
        run_writer(
            &worker_entry,
            receiver,
            GateSink {
                started,
                release: release_rx,
            },
            DEFAULT_LOG_BYTES,
            Format::Utf8,
        )
    });
    assert_eq!(
        tap.output(owner(), b"x"),
        OutputAdmission::Queued { bytes: 1 }
    );
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let slot = CaptureSlot {
        owner: owner(),
        active: Some(entry.clone()),
    };
    let (done, done_rx) = mpsc::channel();
    let dropper = thread::spawn(move || {
        drop(slot);
        done.send(()).unwrap();
    });
    let completed = done_rx.recv_timeout(Duration::from_millis(500)).is_ok();
    release.send(()).unwrap();
    worker.join().unwrap();
    dropper.join().unwrap();
    assert!(completed, "drop waited for disk");
    assert_eq!(entry.lock().status.state, State::Stopped);
    assert_eq!(tap.output(owner(), b"late"), OutputAdmission::Retired);
}
#[test]
fn invalid_paths_limits_and_existing_leaf_race_never_overwrite() {
    let (_dir, base) = temp();
    assert!(matches!(
        PreparedDestination::prepare(PathBuf::from("relative.log")),
        Err(PathError::Invalid)
    ));
    assert!(matches!(
        PreparedDestination::prepare(base.join("../ab.log")),
        Err(PathError::Invalid)
    ));
    let path = base.join("event.log");
    for limit in [0, MAX_LOG_BYTES + 1] {
        assert!(matches!(
            PreparedDestination::prepare(path.clone())
                .unwrap()
                .review(owner(), true, limit),
            Err(PathError::InvalidLimit)
        ));
        assert!(!path.exists());
    }
    let proof = reviewed(&path, 100);
    fs::write(&path, b"keep").unwrap();
    let mut slot = CaptureSlot::new(owner());
    let tap = slot.start(owner(), proof).unwrap();
    let s = wait(&slot, tap.ticket());
    assert_eq!(
        s.state,
        State::Failed(Fault::Destination(PathError::Exists))
    );
    assert_eq!(s.creation, Creation::NotCreated);
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    assert!(matches!(
        PreparedDestination::prepare(path),
        Err(PathError::Exists)
    ));
}
#[cfg(unix)]
#[test]
fn symlinks_and_parent_replacement_rejected_before_create() {
    use std::os::unix::fs::symlink;
    let (_dir, base) = temp();
    let dir = base.join("selected");
    let moved = base.join("moved");
    let target = base.join("target");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&target).unwrap();
    let link_parent = base.join("link_parent");
    symlink(&target, &link_parent).unwrap();
    assert!(matches!(
        PreparedDestination::prepare(link_parent.join("never.log")),
        Err(PathError::Unsafe)
    ));
    let link_leaf = dir.join("link.log");
    symlink(target.join("missing.log"), &link_leaf).unwrap();
    assert!(matches!(
        PreparedDestination::prepare(link_leaf),
        Err(PathError::Exists)
    ));
    assert!(!target.join("missing.log").exists());
    let path = dir.join("capture.log");
    let proof = reviewed(&path, 100);
    fs::rename(&dir, &moved).unwrap();
    fs::create_dir(&dir).unwrap();
    let mut slot = CaptureSlot::new(owner());
    let tap = slot.start(owner(), proof).unwrap();
    let s = wait(&slot, tap.ticket());
    assert_eq!(
        s.state,
        State::Failed(Fault::Destination(PathError::Changed))
    );
    assert_eq!(s.creation, Creation::NotCreated);
    assert!(!path.exists() && !moved.join("capture.log").exists());
}

#[cfg(unix)]
#[test]
fn moved_parent_during_capture_stops_before_writing_new_output() {
    let (_dir, base) = temp();
    let selected = base.join("selected");
    let moved = base.join("moved");
    fs::create_dir(&selected).unwrap();
    let path = selected.join("capture.log");
    let mut slot = CaptureSlot::new(owner());
    let tap = slot.start(owner(), reviewed(&path, 100)).unwrap();
    assert_eq!(
        tap.output(owner(), b"first"),
        OutputAdmission::Queued { bytes: 5 }
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = slot.status(tap.ticket()).unwrap();
        assert!(status.state.active());
        if status.bytes_written == 5 {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }
    fs::rename(&selected, &moved).unwrap();
    fs::create_dir(&selected).unwrap();
    assert_eq!(
        tap.output(owner(), b"must not write"),
        OutputAdmission::Queued { bytes: 14 }
    );
    slot.stop(tap.ticket()).unwrap();
    let status = wait(&slot, tap.ticket());
    assert_eq!(
        status.state,
        State::Failed(Fault::Destination(PathError::Changed))
    );
    assert_eq!(status.creation, Creation::Created);
    assert_eq!(status.bytes_written, 5);
    assert!(!path.exists());
    assert_eq!(fs::read(moved.join("capture.log")).unwrap(), b"first");
}

#[test]
fn explicitly_reviewed_raw_bytes_preserve_invalid_utf8_and_exact_byte_limit() {
    let (_dir, root) = temp();
    let path = root.join("raw-wire.log");
    let review = PreparedDestination::prepare(path.clone())
        .unwrap()
        .review_with_format(owner(), true, 5, Format::RawBytes)
        .unwrap();
    assert_eq!(review.format(), Format::RawBytes);
    let mut slot = CaptureSlot::new(owner());
    let tap = slot.start(owner(), review).unwrap();
    assert_eq!(
        tap.output(owner(), b"\x1b[\xd6"),
        OutputAdmission::Queued { bytes: 3 }
    );
    assert_eq!(
        tap.output(owner(), b"\xd0\xff\x81"),
        OutputAdmission::Queued { bytes: 3 }
    );
    let receipt = wait(&slot, tap.ticket());
    assert_eq!(receipt.state, State::LimitReached);
    assert_eq!(receipt.bytes_written, 5);
    assert_eq!(fs::read(path).unwrap(), b"\x1b[\xd6\xd0\xff");
}
