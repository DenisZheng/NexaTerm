//! Explicit output-only session log. Adapted from NexaTerm Tauri
//! terminal/session_log.rs and session_log_runtime.rs: bounded exclusive
//! sink, strict UTF-8 streaming, acknowledged prefix draining, real receipt.
mod path;
pub(crate) mod router;
pub use path::{PathError, PreparedDestination, ReviewedDestination};

use std::{
    io::{self, Write},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
    thread,
};

pub const MAX_LOG_BYTES: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_LOG_BYTES: u64 = 100 * 1024 * 1024;
const CHUNK_BYTES: usize = 16 * 1024;
const QUEUE_CHUNKS: usize = 32;
const MAX_BATCH: usize = 64 * 1024;
const MAX_WORKERS: usize = 16;
const MAX_INTERRUPTED: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogState {
    Recording,
    Stopped,
    LimitReached,
    Failed(Fault),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LogStatus {
    state: LogState,
    bytes_written: u64,
}
// A generic short-write-aware sink. No Debug for file or text.
struct SessionLog<W: Write> {
    sink: Option<W>,
    limit: u64,
    status: LogStatus,
}
impl<W: Write> SessionLog<W> {
    fn new(sink: W, limit: u64) -> Self {
        Self {
            sink: Some(sink),
            limit,
            status: LogStatus {
                state: LogState::Recording,
                bytes_written: 0,
            },
        }
    }
    fn append(&mut self, output: &str) -> LogStatus {
        if self.status.state != LogState::Recording {
            return self.status;
        }
        let remaining = (self.limit - self.status.bytes_written) as usize;
        let mut end = output.len().min(remaining);
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        self.append_prefix(output.as_bytes(), end)
    }
    fn append_raw(&mut self, output: &[u8]) -> LogStatus {
        if self.status.state != LogState::Recording {
            return self.status;
        }
        let remaining = (self.limit - self.status.bytes_written) as usize;
        self.append_prefix(output, output.len().min(remaining))
    }
    fn append_prefix(&mut self, output: &[u8], end: usize) -> LogStatus {
        let mut offset = 0;
        let mut interruptions = 0;
        while offset < end {
            match self
                .sink
                .as_mut()
                .expect("recording sink")
                .write(&output[offset..end])
            {
                Ok(0) => return self.fail(Fault::Io(io::ErrorKind::WriteZero)),
                Ok(written) if written <= end - offset => {
                    offset += written;
                    self.status.bytes_written += written as u64;
                    interruptions = 0;
                }
                Ok(_) => return self.fail(Fault::Io(io::ErrorKind::InvalidData)),
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        && interruptions < MAX_INTERRUPTED =>
                {
                    interruptions += 1
                }
                Err(e) => return self.fail(write_fault(&e)),
            }
        }
        if end < output.len() || self.status.bytes_written == self.limit {
            return self.finish(LogState::LimitReached);
        }
        self.status
    }
    fn stop(&mut self) -> LogStatus {
        if self.status.state == LogState::Recording {
            self.finish(LogState::Stopped)
        } else {
            self.status
        }
    }
    fn fail(&mut self, kind: Fault) -> LogStatus {
        self.status.state = LogState::Failed(kind);
        drop(self.sink.take());
        self.status
    }
    fn finish(&mut self, state: LogState) -> LogStatus {
        if let Some(mut sink) = self.sink.take()
            && let Err(e) = sink.flush()
        {
            self.status.state = LogState::Failed(write_fault(&e));
            return self.status;
        }
        // Flush is not fsync or power-loss durability.
        self.status.state = state;
        self.status
    }
}
fn write_fault(e: &io::Error) -> Fault {
    path::write_path_error(e).map_or_else(|| Fault::Io(e.kind()), Fault::Destination)
}
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}
impl Utf8Chunks {
    fn push(&mut self, bytes: &[u8]) -> Result<String, ()> {
        self.pending.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(text) => text.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return Err(()),
        };
        let text = std::str::from_utf8(&self.pending[..valid])
            .map_err(|_| ())?
            .to_owned();
        self.pending.drain(..valid);
        Ok(text)
    }
}

/// Explicit capture format. RawBytes preserves the received byte stream,
/// including ANSI and incomplete/malformed encoded fragments at byte limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Utf8,
    RawBytes,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Owner {
    pub pane: u64,
    pub generation: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket {
    pub owner: Owner,
    pub capture_id: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Creation {
    NotCreated,
    Created,
    MayHaveCreated,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Destination(PathError),
    Io(io::ErrorKind),
    WorkerStopped,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Starting,
    Recording,
    Stopping,
    Stopped,
    LimitReached,
    Overflow,
    InvalidEncoding,
    Failed(Fault),
}
impl State {
    pub fn active(self) -> bool {
        matches!(self, Self::Starting | Self::Recording | Self::Stopping)
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub ticket: Ticket,
    pub state: State,
    pub bytes_written: u64,
    pub creation: Creation,
    pub overflowed: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Stale,
    Busy,
    Capacity,
    Exhausted,
    WorkerUnavailable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputAdmission {
    Queued { bytes: usize },
    Overflow { queued: usize },
    Retired,
    Stale,
}
struct Control {
    status: Status,
    sender: Option<SyncSender<Vec<u8>>>,
}
struct Entry {
    state: Mutex<Control>,
}
impl Entry {
    fn lock(&self) -> MutexGuard<'_, Control> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn stop(&self) {
        let mut c = self.lock();
        if c.status.state.active() {
            c.status.state = State::Stopping;
        }
        c.sender.take();
    }
    fn finish(&self, state: State, bytes: u64, creation: Creation) {
        let mut c = self.lock();
        c.status.state = state;
        c.status.bytes_written = bytes;
        c.status.creation = creation;
        c.sender.take();
    }
}
/// Exact capture-scoped output capability, never usable as a terminal input
/// or generic session lookup. Future Connection attaches it only at the
/// receive-output lane; retired taps cannot address a new capture.
#[derive(Clone)]
pub struct OutputTap {
    entry: Arc<Entry>,
    ticket: Ticket,
}
impl OutputTap {
    pub fn ticket(&self) -> Ticket {
        self.ticket
    }
    pub fn output(&self, owner: Owner, bytes: &[u8]) -> OutputAdmission {
        if owner != self.ticket.owner {
            return OutputAdmission::Stale;
        }
        let mut c = self.entry.lock();
        if !c.status.state.active() || c.sender.is_none() {
            return OutputAdmission::Retired;
        }
        let mut queued = 0;
        // A public producer cannot occupy the terminal thread for arbitrary
        // input length. Actual transport reads are already small/bounded.
        for chunk in bytes[..bytes.len().min(MAX_BATCH)].chunks(CHUNK_BYTES) {
            let Some(sender) = c.sender.as_ref() else {
                break;
            };
            match sender.try_send(chunk.to_vec()) {
                Ok(()) => queued += chunk.len(),
                Err(TrySendError::Full(_)) => {
                    c.status.overflowed = true;
                    c.status.state = State::Stopping;
                    c.sender.take();
                    return OutputAdmission::Overflow { queued };
                }
                Err(TrySendError::Disconnected(_)) => {
                    c.sender.take();
                    return OutputAdmission::Retired;
                }
            }
        }
        if queued < bytes.len() {
            c.status.overflowed = true;
            c.status.state = State::Stopping;
            c.sender.take();
            OutputAdmission::Overflow { queued }
        } else {
            OutputAdmission::Queued { bytes: queued }
        }
    }
}

static WORKERS: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
fn claim_worker_count(count: &AtomicUsize) -> Result<(), Admission> {
    count
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_WORKERS).then_some(n + 1)
        })
        .map(|_| ())
        .map_err(|_| Admission::Capacity)
}
struct WorkerLease;
impl WorkerLease {
    fn claim() -> Result<Self, Admission> {
        claim_worker_count(&WORKERS)?;
        Ok(Self)
    }
}
impl Drop for WorkerLease {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}
struct WorkerGuard(Arc<Entry>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut c = self.0.lock();
        if c.status.state.active() {
            c.status.state = State::Failed(Fault::WorkerStopped);
            c.sender.take();
            // Last observed successful count remains a known prefix only.
            if c.status.creation == Creation::NotCreated {
                c.status.creation = Creation::MayHaveCreated;
            }
        }
    }
}
/// Unique runtime owner for one pane generation. Single active or not-yet-
/// cleared receipt; Drop stops/drains without joining or disk IO on the UI.
pub struct CaptureSlot {
    owner: Owner,
    active: Option<Arc<Entry>>,
}
impl CaptureSlot {
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            active: None,
        }
    }
    pub fn start(
        &mut self,
        owner: Owner,
        reviewed: ReviewedDestination,
    ) -> Result<OutputTap, Admission> {
        if owner != self.owner || reviewed.owner != owner {
            return Err(Admission::Stale);
        }
        if self.active.is_some() {
            return Err(Admission::Busy);
        }
        let lease = WorkerLease::claim()?;
        let previous = NEXT_ID
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_add(1))
            .map_err(|_| Admission::Exhausted)?;
        let ticket = Ticket {
            owner,
            capture_id: previous + 1,
        };
        let (sender, receiver) = sync_channel(QUEUE_CHUNKS);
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
        let worker = entry.clone();
        thread::Builder::new()
            .name("nexaterm-session-log".into())
            .spawn(move || {
                let _lease = lease;
                let _guard = WorkerGuard(worker.clone());
                let limit = reviewed.limit;
                let format = reviewed.format;
                let file = match reviewed.create() {
                    Ok(f) => f,
                    Err(e) => {
                        worker.finish(State::Failed(Fault::Destination(e.error)), 0, e.creation);
                        return;
                    }
                };
                run_writer(&worker, receiver, file, limit, format);
            })
            .map_err(|_| Admission::WorkerUnavailable)?;
        self.active = Some(entry.clone());
        Ok(OutputTap { entry, ticket })
    }
    pub fn status(&self, ticket: Ticket) -> Option<Status> {
        let entry = self.active.as_ref()?;
        let status = entry.lock().status;
        (status.ticket == ticket).then_some(status)
    }
    pub fn active_status(&self) -> Option<Status> {
        self.active.as_ref().map(|e| e.lock().status)
    }
    pub fn stop(&self, ticket: Ticket) -> Result<Status, Admission> {
        if self.status(ticket).is_none() {
            return Err(Admission::Stale);
        }
        let entry = self.active.as_ref().ok_or(Admission::Stale)?;
        entry.stop();
        Ok(entry.lock().status)
    }
    pub fn clear(&mut self, ticket: Ticket) -> Result<(), Admission> {
        let status = self.status(ticket).ok_or(Admission::Stale)?;
        if status.state.active() {
            return Err(Admission::Busy);
        }
        self.active = None;
        Ok(())
    }
}
impl Drop for CaptureSlot {
    fn drop(&mut self) {
        if let Some(entry) = &self.active {
            entry.stop();
        }
    }
}

fn run_writer<W: Write>(
    entry: &Entry,
    receiver: Receiver<Vec<u8>>,
    sink: W,
    limit: u64,
    format: Format,
) {
    {
        let mut c = entry.lock();
        c.status.creation = Creation::Created;
        if c.status.state == State::Starting {
            c.status.state = State::Recording;
        }
    }
    let mut log = SessionLog::new(sink, limit);
    let mut decoder = Utf8Chunks::default();
    let mut outcome = State::Stopped;
    for bytes in receiver {
        let written = match format {
            Format::Utf8 => match decoder.push(&bytes) {
                Ok(text) => log.append(&text),
                Err(()) => {
                    outcome = State::InvalidEncoding;
                    break;
                }
            },
            Format::RawBytes => log.append_raw(&bytes),
        };
        entry.lock().status.bytes_written = written.bytes_written;
        match written.state {
            LogState::Recording => {}
            LogState::LimitReached => {
                outcome = State::LimitReached;
                break;
            }
            LogState::Failed(e) => {
                outcome = State::Failed(e);
                break;
            }
            LogState::Stopped => break,
        }
    }
    if outcome == State::Stopped {
        outcome = if entry.lock().status.overflowed {
            State::Overflow
        } else if !decoder.pending.is_empty() {
            State::InvalidEncoding
        } else {
            State::Stopped
        };
    }
    let terminal = log.stop();
    if let LogState::Failed(e) = terminal.state {
        outcome = State::Failed(e);
    }
    entry.finish(outcome, terminal.bytes_written, Creation::Created);
}
#[cfg(test)]
mod tests;
