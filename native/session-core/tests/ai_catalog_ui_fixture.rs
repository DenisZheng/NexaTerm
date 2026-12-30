// Exercises the actual UI's GPUI-independent selection helper with two real
// synthetic loopback HTTP recipients, without opening a user catalog or GUI.
#[path = "../../desktop/src/workspace/ai_catalog_ui.rs"]
mod selection;
use selection::Selection;
use session_core::{
    ai_http::StreamOutcome,
    ai_protocol::{ApiFormat, ContextBlock, PreparedRequest, Provider},
    ai_worker::{AiWorker, Outcome, Snapshot},
    profiles::ai_catalog::{AiCatalog, AuthMode, ProviderInput, ProviderRow},
};
use std::{
    io::{ErrorKind, Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

fn cfg(name: &str, l: &TcpListener) -> ProviderInput {
    ProviderInput {
        name: name.into(),
        format: ApiFormat::OpenaiCompatible,
        endpoint: format!("http://{}", l.local_addr().unwrap()),
        model: "fixture".into(),
        auth: AuthMode::Anonymous,
    }
}
fn prepare(
    s: &Selection,
    store: &AiCatalog,
    p: &ProviderRow,
    q: &str,
    ctx: Vec<ContextBlock>,
) -> PreparedRequest {
    let c = p.config();
    s.prepare(
        Some(store),
        Provider::new(c.format, &c.endpoint, &c.model).unwrap(),
        q.into(),
        ctx,
    )
    .unwrap()
}
fn no_request(l: &TcpListener) {
    assert!(matches!(l.accept(), Err(e) if e.kind()==ErrorKind::WouldBlock));
}
fn receive(
    l: TcpListener,
    marker: &'static str,
    finish_reason: Option<&'static str>,
) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut socket, _) = loop {
            match l.accept() {
                Ok(s) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10))
                }
                _ => panic!("fixture did not receive request"),
            }
        };
        // BSD/macOS and Windows accepted sockets can inherit nonblocking.
        // Keep only the listener nonblocking; fixture I/O uses bounded blocking reads.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 2048];
        let head = loop {
            let n = socket.read(&mut buf).unwrap();
            assert!(n > 0 && raw.len() < 300_000);
            raw.extend_from_slice(&buf[..n]);
            if let Some(i) = raw.windows(4).position(|b| b == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let header = std::str::from_utf8(&raw[..head]).unwrap();
        assert!(header.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        let len = header
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(key, value)| {
                    key.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
            })
            .unwrap();
        assert!(len <= 262144);
        while raw.len() < head + len {
            let n = socket.read(&mut buf).unwrap();
            assert!(n > 0);
            raw.extend_from_slice(&buf[..n]);
        }
        let body = String::from_utf8(raw[head..head + len].to_vec()).unwrap();
        let trailer = finish_reason.map_or_else(String::new, |reason| {
            format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\n")
        });
        let response = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{marker}\"}}}}]}}\n\n{trailer}data: [DONE]\n\n"
        );
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",response.len()).as_bytes()).unwrap();
        socket.write_all(response.as_bytes()).unwrap();
        body
    })
}
fn request_with_reason(
    l: &TcpListener,
    req: PreparedRequest,
    marker: &'static str,
    finish_reason: Option<&'static str>,
) -> (String, Snapshot) {
    let server = receive(l.try_clone().unwrap(), marker, finish_reason);
    let mut worker = AiWorker::default();
    let task = worker.start(1, req, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let result = loop {
        if let Some(s) = worker.poll(task, None)
            && s.outcome.is_some()
        {
            break s;
        }
        assert!(Instant::now() < deadline, "fixture worker timed out");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(result.output, marker);
    assert!(worker.clear(task));
    (server.join().unwrap(), result)
}
fn request(l: &TcpListener, req: PreparedRequest, marker: &'static str) -> (String, Snapshot) {
    let (wire, result) = request_with_reason(l, req, marker, None);
    assert_eq!(
        result.outcome,
        Some(Outcome::Stream(StreamOutcome::Completed))
    );
    (wire, result)
}

#[test]
fn explicit_truncation_or_filter_cannot_save_complete_turn() {
    use session_core::ai_protocol::AiError;
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("native-ai-catalog.json");
    let mut store = AiCatalog::at(path.clone()).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let p = store.save_provider(None, cfg("A", &l)).unwrap();
    let before = std::fs::read(&path).unwrap();
    let mut s = Selection::default();
    s.select_provider(Some(p.clone()));
    for reason in ["length", "content_filter"] {
        let req = prepare(&s, &store, &p, "question", vec![]);
        let origin = s.save_origin(&req).unwrap();
        let (_, partial) = request_with_reason(&l, req, "PARTIAL", Some(reason));
        assert_eq!(
            partial.outcome,
            Some(Outcome::Stream(StreamOutcome::Protocol(
                AiError::IncompleteStream
            )))
        );
        assert!(
            origin
                .save(&mut store, "partial".into(), &partial)
                .unwrap()
                .is_none()
        );
        assert_eq!(before, std::fs::read(&path).unwrap());
        assert!(store.conversations().is_empty());
        no_request(&l);
    }
    let req = prepare(&s, &store, &p, "question", vec![]);
    let origin = s.save_origin(&req).unwrap();
    let (_, complete) = request_with_reason(&l, req, "COMPLETE", Some("stop"));
    assert_eq!(
        complete.outcome,
        Some(Outcome::Stream(StreamOutcome::Completed))
    );
    assert!(
        origin
            .save(&mut store, "complete".into(), &complete)
            .unwrap()
            .is_some()
    );
    assert_eq!(store.conversations().len(), 1);
    no_request(&l);
}

#[test]
fn selection_makes_no_requests_and_cross_recipient_needs_explicit_review() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("native-ai-catalog.json");
    let mut store = AiCatalog::at(path.clone()).unwrap();
    let la = TcpListener::bind("127.0.0.1:0").unwrap();
    la.set_nonblocking(true).unwrap();
    let lb = TcpListener::bind("127.0.0.1:0").unwrap();
    lb.set_nonblocking(true).unwrap();
    let a = store.save_provider(None, cfg("A", &la)).unwrap();
    let b = store.save_provider(None, cfg("B", &lb)).unwrap();
    let before = std::fs::read(&path).unwrap();
    let mut s = Selection::default();
    s.select_provider(Some(a.clone()));
    no_request(&la);
    no_request(&lb);
    assert_eq!(before, std::fs::read(&path).unwrap());
    let req = prepare(
        &s,
        &store,
        &a,
        "A-QUESTION",
        vec![ContextBlock::new("manual".into(), "A-CONTEXT".into()).unwrap()],
    );
    let origin = s.save_origin(&req).unwrap();
    assert!(origin.user.contains("A-CONTEXT") && origin.user.contains("A-QUESTION"));
    let (wire, completed) = request(&la, req, "A-ANSWER");
    assert!(wire.contains("A-CONTEXT") && wire.contains("A-QUESTION"));
    no_request(&lb);
    let incomplete = Snapshot {
        task: completed.task,
        revision: completed.revision,
        output: "partial synthetic".into(),
        outcome: Some(Outcome::Stream(StreamOutcome::CancelledPotentiallySent)),
        elapsed_ms: 0,
    };
    assert!(
        origin
            .save(&mut store, "incomplete".into(), &incomplete)
            .unwrap()
            .is_none()
    );
    assert_eq!(before, std::fs::read(&path).unwrap());
    let c = origin
        .save(&mut store, "A original".into(), &completed)
        .unwrap()
        .unwrap();
    assert_eq!(c.turns()[0].user, origin.user);
    assert_eq!(c.turns()[0].assistant, "A-ANSWER");
    let saved_before = std::fs::read(&path).unwrap();
    s.select_provider(Some(b.clone()));
    assert!(s.conversation.is_none() && s.included.is_none());
    s.select_conversation(Some(c.clone()));
    no_request(&la);
    no_request(&lb);
    assert_eq!(saved_before, std::fs::read(&path).unwrap());
    assert!(s.include(&store, &c, &b, false).is_err());
    assert!(s.included.is_none());
    let req = prepare(&s, &store, &b, "B-QUESTION", vec![]);
    let (wire, _) = request(&lb, req, "B-ANSWER");
    assert!(
        wire.contains("B-QUESTION")
            && !wire.contains("A-QUESTION")
            && !wire.contains("A-CONTEXT")
            && !wire.contains("A-ANSWER")
    );
    no_request(&la);
    s.include(&store, &c, &b, true).unwrap();
    let req = prepare(&s, &store, &b, "B-TRANSFER-QUESTION", vec![]);
    assert!(s.save_origin(&req).unwrap().existing.is_none());
    let frozen = req.body().to_vec();
    assert_eq!(
        prepare(&s, &store, &b, "B-TRANSFER-QUESTION", vec![]).body(),
        frozen
    );
    let origin = s.save_origin(&req).unwrap();
    let (wire, result) = request(&lb, req, "B-TRANSFER-ANSWER");
    assert!(
        wire.contains("A-QUESTION")
            && wire.contains("A-CONTEXT")
            && wire.contains("A-ANSWER")
            && wire.contains("B-TRANSFER-QUESTION")
    );
    no_request(&la);
    let separate = origin
        .save(&mut store, "B separate".into(), &result)
        .unwrap()
        .unwrap();
    assert_eq!(separate.turns().len(), 1);
    assert_eq!(separate.turns()[0].user, "B-TRANSFER-QUESTION");
    assert_eq!(
        store
            .conversations()
            .iter()
            .find(|row| row.id() == c.id())
            .unwrap()
            .turns()
            .len(),
        1
    );
    // Re-select old version and explicitly include same recipient; only exact
    // old conversation may be chosen as append origin.
    s.select_provider(Some(a.clone()));
    assert!(s.included.is_none());
    s.select_conversation(Some(c.clone()));
    s.include(&store, &c, &a, false).unwrap();
    let req = prepare(&s, &store, &a, "A followup", vec![]);
    assert!(s.save_origin(&req).unwrap().existing.as_ref() == Some(&c));
    // External writer after review invalidates both history and selected
    // metadata before any worker is started.
    let mut other = AiCatalog::at(path.clone()).unwrap();
    let mut changed = a.config().clone();
    changed.model = "changed".into();
    other.save_provider(Some(&a), changed).unwrap();
    let cfg = a.config();
    let provider = Provider::new(cfg.format, &cfg.endpoint, &cfg.model).unwrap();
    assert!(
        s.prepare(Some(&store), provider.clone(), "A followup".into(), vec![])
            .is_err()
    );
    s.select_provider(Some(a));
    assert!(
        s.prepare(Some(&store), provider, "A followup".into(), vec![])
            .is_err()
    );
    no_request(&la);
    no_request(&lb);
}
