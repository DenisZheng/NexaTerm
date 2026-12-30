//! One workspace-owned, one-shot AI task. Bounded cumulative progress rather
//! than an unbounded delta queue; no UI thread network/KDF/clipboard/terminal.
use crate::{
    ai_http::{ApiKey, StreamOutcome, stream_reviewed},
    ai_protocol::PreparedRequest,
};
use std::{
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskId {
    pub epoch: u64,
    pub id: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Busy,
    Unavailable,
    Exhausted,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Stream(StreamOutcome),
    RuntimeUnavailableBeforeDispatch,
    WorkerStoppedPotentiallySent,
    OutputLimitPotentiallySent,
}
/// No Debug/Serialize: output may contain user or provider-private text.
pub struct Snapshot {
    pub task: TaskId,
    pub revision: u64,
    pub output: String,
    pub outcome: Option<Outcome>,
    pub elapsed_ms: u128,
}
#[derive(Default)]
struct Progress {
    revision: u64,
    output: String,
    outcome: Option<Outcome>,
}
impl Progress {
    fn append(&mut self, value: &str) -> bool {
        if self.outcome.is_some() || value.len() > MAX_OUTPUT.saturating_sub(self.output.len()) {
            return false;
        }
        if !value.is_empty() {
            self.output.push_str(value);
            self.revision += 1;
        }
        true
    }
    fn finish(&mut self, outcome: Outcome) {
        if self.outcome.is_none() {
            self.outcome = Some(outcome);
            self.revision += 1;
        }
    }
}
struct Active {
    task: TaskId,
    started: Instant,
    cancellation: CancellationToken,
    progress: Arc<Mutex<Progress>>,
    thread: JoinHandle<()>,
}
impl Active {
    fn lock(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn repair_worker_stop(&self) {
        if self.thread.is_finished() {
            self.lock().finish(Outcome::WorkerStoppedPotentiallySent);
        }
    }
}
/// Unique workspace owner. One admitted request occupies the slot until
/// explicit terminal receipt clearing, including when the UI loses focus.
#[derive(Default)]
pub struct AiWorker {
    active: Option<Active>,
    next_id: u64,
}
impl AiWorker {
    pub fn task(&self) -> Option<TaskId> {
        self.active.as_ref().map(|a| a.task)
    }
    pub fn start(
        &mut self,
        epoch: u64,
        request: PreparedRequest,
        key: Option<ApiKey>,
    ) -> Result<TaskId, Admission> {
        if self.active.is_some() {
            return Err(Admission::Busy);
        }
        let id = self.next_id.checked_add(1).ok_or(Admission::Exhausted)?;
        let task = TaskId { epoch, id };
        let progress = Arc::new(Mutex::new(Progress::default()));
        let worker_progress = progress.clone();
        let cancellation = CancellationToken::new();
        let worker_cancel = cancellation.clone();
        let started = Instant::now();
        let thread = thread::Builder::new()
            .name("nexaterm-ai-request".into())
            .spawn(move || {
                let outcome = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let mut limited = false;
                        let result = runtime.block_on(stream_reviewed(
                            request,
                            key,
                            &worker_cancel,
                            |value| {
                                if !worker_progress
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .append(value)
                                {
                                    limited = true;
                                    worker_cancel.cancel();
                                }
                            },
                        ));
                        // Wait on this dedicated worker, never the UI. A canceled
                        // native-root loader must finish before the slot is freed;
                        // otherwise repeated clearing could accumulate OS tasks.
                        drop(runtime);
                        if limited {
                            Outcome::OutputLimitPotentiallySent
                        } else {
                            Outcome::Stream(result)
                        }
                    }
                    Err(_) => Outcome::RuntimeUnavailableBeforeDispatch,
                };
                worker_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finish(outcome);
            })
            .map_err(|_| Admission::Unavailable)?;
        self.next_id = id;
        self.active = Some(Active {
            task,
            started,
            cancellation,
            progress,
            thread,
        });
        Ok(task)
    }
    pub fn cancel(&self, task: TaskId) -> bool {
        let Some(active) = self.active.as_ref().filter(|a| a.task == task) else {
            return false;
        };
        active.cancellation.cancel();
        true
    }
    /// No progress revision lost while UI is inactive. Poll returns latest
    /// cumulative snapshot only when revision differs, including revision 0.
    pub fn poll(&self, task: TaskId, last: Option<u64>) -> Option<Snapshot> {
        let active = self.active.as_ref().filter(|a| a.task == task)?;
        active.repair_worker_stop();
        let p = active.lock();
        if last == Some(p.revision) {
            return None;
        }
        Some(Snapshot {
            task,
            revision: p.revision,
            output: p.output.clone(),
            outcome: p.outcome,
            elapsed_ms: active.started.elapsed().as_millis(),
        })
    }
    /// Terminal only, exact task. Never silently discards an active request.
    pub fn clear(&mut self, task: TaskId) -> bool {
        let Some(active) = self.active.as_ref().filter(|a| a.task == task) else {
            return false;
        };
        active.repair_worker_stop();
        if active.lock().outcome.is_none() {
            return false;
        }
        self.active = None;
        true
    }
}
impl Drop for AiWorker {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancellation.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_protocol::{ApiFormat, Provider};
    use std::time::{Duration, Instant};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    fn prepared(port: u16) -> PreparedRequest {
        PreparedRequest::prepare(
            Provider::new(
                ApiFormat::OpenaiCompatible,
                &format!("http://127.0.0.1:{port}/v1"),
                "fixture",
            )
            .unwrap(),
            vec![],
            "synthetic".into(),
            vec![],
            true,
        )
        .unwrap()
    }
    async fn wait_snapshot(
        w: &AiWorker,
        task: TaskId,
        check: impl Fn(&Snapshot) -> bool,
    ) -> Snapshot {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            let s = w.poll(task, None).unwrap();
            if check(&s) {
                return s;
            }
            assert!(Instant::now() < until, "bounded fixture polling");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    #[test]
    fn bounded_progress_and_terminal_is_immutable() {
        let mut p = Progress::default();
        assert!(p.append(&"a".repeat(MAX_OUTPUT - 3)));
        assert!(p.append("雪"));
        assert!(!p.append("x"));
        p.finish(Outcome::Stream(StreamOutcome::Completed));
        let revision = p.revision;
        p.finish(Outcome::WorkerStoppedPotentiallySent);
        assert!(!p.append(""));
        assert_eq!(p.revision, revision);
        assert_eq!(p.output.len(), MAX_OUTPUT);
    }
    #[tokio::test]
    async fn stream_progress_cancel_and_terminal_hold_exact_identity() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port=listener.local_addr().unwrap().port();
            let mut worker=AiWorker::default();
            let id=worker.start(9,prepared(port),None).unwrap();
            let stale=TaskId {epoch:8,id:id.id};
            assert!(!worker.cancel(stale));
            assert!(!worker.clear(stale));
            assert!(worker.poll(stale,None).is_none());
            assert!(!worker.clear(id));
            assert_eq!(worker.start(10,prepared(port),None),Err(Admission::Busy));
            let (mut socket,_)=listener.accept().await.unwrap();
            let mut wire=[0u8;1024];
            assert!(socket.read(&mut wire).await.unwrap()>0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
            let delta="data: {\"choices\":[{\"delta\":{\"content\":\"snow\"}}]}\n\n";
            socket.write_all(format!("{:X}\r\n{delta}\r\n",delta.len()).as_bytes()).await.unwrap();
            let partial=wait_snapshot(&worker,id,|s|s.output=="snow").await;
            assert!(partial.outcome.is_none());
            assert!(worker.poll(id,Some(partial.revision)).is_none());
            assert!(worker.cancel(id));
            let end=wait_snapshot(&worker,id,|s|s.outcome.is_some()).await;
            assert_eq!(end.outcome,Some(Outcome::Stream(StreamOutcome::CancelledPotentiallySent)));
            assert_eq!(end.output,"snow");
            assert_eq!(worker.start(10,prepared(port),None),Err(Admission::Busy));
            assert!(worker.clear(id));
            assert!(!worker.clear(id));
            assert!(worker.task().is_none());
        }).await.expect("bounded local worker fixture");
    }
    #[tokio::test]
    async fn completed_result_requires_explicit_clear_and_next_id_is_fresh() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port=listener.local_addr().unwrap().port();
            let mut worker=AiWorker::default();
            let id=worker.start(12,prepared(port),None).unwrap();
            let (mut socket,_)=listener.accept().await.unwrap();
            let mut wire=Vec::new();
            let header_end=loop{
                let mut buf=[0u8;1024];
                let n=socket.read(&mut buf).await.unwrap();
                assert!(n>0);
                wire.extend_from_slice(&buf[..n]);
                if let Some(i)=wire.windows(4).position(|b|b==b"\r\n\r\n"){break i+4;}
                assert!(wire.len()<32768);
            };
            let headers=std::str::from_utf8(&wire[..header_end]).unwrap().to_ascii_lowercase();
            assert!(!headers.contains("authorization:") && !headers.contains("x-api-key:"));
            let length=headers.lines().find_map(|l|l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
            while wire.len()<header_end+length {
                let mut buf=[0u8;1024];
                let n=socket.read(&mut buf).await.unwrap();
                assert!(n>0);
                wire.extend_from_slice(&buf[..n]);
            }
            assert!(std::str::from_utf8(&wire[header_end..]).unwrap().contains("synthetic"));
            let body="data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n";
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            let end=wait_snapshot(&worker,id,|s|s.outcome.is_some()).await;
            assert_eq!(end.outcome,Some(Outcome::Stream(StreamOutcome::Completed)));
            assert_eq!(end.output,"done");
            assert_eq!(worker.start(13,prepared(port),None),Err(Admission::Busy));
            assert!(worker.clear(id));
            let next=worker.start(13,prepared(port),None).unwrap();
            assert_eq!(next.id,id.id+1);
            assert_ne!(next.epoch,id.epoch);
            assert!(!worker.cancel(id));
            assert!(worker.cancel(next));
            let _=wait_snapshot(&worker,next,|s|s.outcome.is_some()).await;
            assert!(worker.clear(next));
        }).await.expect("bounded synthetic completion fixture");
    }
}
