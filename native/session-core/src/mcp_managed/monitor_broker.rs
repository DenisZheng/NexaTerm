//! Private synthetic one-shot MCP monitor broker experiment. Actual managed
//! policy permits and cancellation/rotation guards, fixed probe review, and
//! fake dispatch/write sinks only. No production path or tool schema calls
//! this module. Real local Workspace/cross-runtime deferred adapter remains
//! separate and must verify actual pane/catalog state and cancel actual jobs.
use super::{Control, Gateway, RequestPermit, Route};
use crate::{
    mcp_protocol::{RequestKey, request_key, valid_id},
    remote_exec::{Outcome, ReviewedCommand},
    remote_monitor::mcp_probe::{
        ApprovedSnapshot, DisclosureReview, PendingProbe, ProbeError, ProbeReview,
    },
};
use serde_json::Value;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const OPERATION_LIMIT: Duration = Duration::from_secs(45);

/// Model of local trusted observation, not RPC fields. The future real
/// adapter must retain a per-incarnation identity and exact SavedProfile /
/// catalog witness, then compare its current row/context before using
/// this observation; numbers, names or V5 revisions alone are not proof.
#[derive(Clone)]
struct Owner {
    pane_life: Arc<()>,
    row_witness: Arc<()>,
    window: u64,
    tab: u64,
    pane: u64,
    pane_generation: u64,
    files_context: u64,
    close_epoch: u64,
    selected_id: String,
    catalog_revision: Option<u64>,
    visible_connected: bool,
    active_window: bool,
    interaction_clear: bool,
}
impl Owner {
    fn matches(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.pane_life, &current.pane_life)
            && Arc::ptr_eq(&self.row_witness, &current.row_witness)
            && self.window == current.window
            && self.tab == current.tab
            && self.pane == current.pane
            && self.pane_generation == current.pane_generation
            && self.files_context == current.files_context
            && self.close_epoch == current.close_epoch
            && self.selected_id == current.selected_id
            && self.catalog_revision == current.catalog_revision
            && current.visible_connected
    }
    fn action_ready(&self) -> bool {
        self.visible_connected && self.active_window && self.interaction_clear
    }
}

#[derive(Clone)]
struct Ticket {
    broker: Arc<()>,
    service_generation: u64,
    permit_nonce: u64,
    session: String,
    key: Arc<RequestKey>,
}
impl Ticket {
    fn matches(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.broker, &current.broker)
            && self.service_generation == current.service_generation
            && self.permit_nonce == current.permit_nonce
            && self.session == current.session
            && Arc::ptr_eq(&self.key, &current.key)
            && self.key == current.key
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Error {
    Declined,
    InvalidRequest,
    WrongTicket,
    WrongPhase,
    Exhausted,
    NotAdmitted,
    Stale { possibly_run: bool },
    Probe(ProbeError),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum QueueReceipt {
    NotAdmitted,
    Admitted,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FakeWriteReceipt {
    Submitted,
    Indeterminate,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Retirement {
    possibly_run: bool,
}

/// The future async dispatch worker must select BOTH cancellations and
/// its deadline, including if it has already admitted the fixed command.
/// Pure model can only prove that it propagated the tokens to its sink.
#[derive(Clone)]
struct OperationGate {
    service_cancel: CancellationToken,
    local_cancel: CancellationToken,
    deadline: Instant,
}
impl OperationGate {
    fn live_at(&self, now: Instant) -> bool {
        !self.service_cancel.is_cancelled()
            && !self.local_cancel.is_cancelled()
            && now < self.deadline
    }
}

struct Operation {
    ticket: Ticket,
    permit: RequestPermit,
    rpc_id: Value,
    gate: OperationGate,
}
impl Operation {
    fn current(&self, gateway: &Gateway, now: Instant, check_body_deadline: bool) -> bool {
        if !self.gate.live_at(now) {
            return false;
        }
        let Ok(state) = gateway.control.lock() else {
            return false;
        };
        gateway
            .current(&state, &self.permit, now, check_body_deadline)
            .is_ok()
            && state
                .session
                .as_ref()
                .is_some_and(|s| s.id == self.ticket.session)
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.gate.local_cancel.cancel();
        // RequestPermit then releases only the original control's exact
        // pending nonce. Old rotation drops cannot release a new permit.
    }
}

enum State {
    Available,
    Waiting(Operation),
    Running(Operation, PendingProbe),
    Review(Operation, DisclosureReview),
    Loaned,
    Retired(Retirement),
}
impl State {
    fn op(&self) -> Option<&Operation> {
        match self {
            Self::Waiting(op) | Self::Running(op, _) | Self::Review(op, _) => Some(op),
            _ => None,
        }
    }
    fn possibly_run(&self) -> bool {
        match self {
            Self::Running(..) | Self::Review(..) | Self::Loaned => true,
            Self::Retired(r) => r.possibly_run,
            _ => false,
        }
    }
}

struct Broker {
    identity: Arc<()>,
    owner: Owner,
    service: Arc<Control>,
    service_generation: u64,
    cancel: CancellationToken,
    state: State,
}
impl Broker {
    /// This test-only constructor accepts a synthetic policy owner rather
    /// than a real bound transport. Production construction must require
    /// actual private bound-ready proof and an explicit local exact grant.
    fn approved(
        gateway: &Gateway,
        owner: Owner,
        reviewed_generation: u64,
        confirmed: bool,
        now: Instant,
    ) -> Result<Self, Error> {
        if !confirmed {
            return Err(Error::Declined);
        }
        if !owner.action_ready()
            || !valid_id(&owner.selected_id)
            || !gateway.control.live_at(now)
            || !gateway
                .control
                .grant
                .contains_connection(&owner.selected_id)
        {
            return Err(Error::InvalidRequest);
        }
        let state = gateway.control.lock().map_err(|_| Error::InvalidRequest)?;
        if state.generation != reviewed_generation
            || !gateway.control.live_at(now.max(Instant::now()))
        {
            return Err(Error::Stale {
                possibly_run: false,
            });
        }
        Ok(Self {
            identity: Arc::new(()),
            owner,
            service: gateway.control.clone(),
            service_generation: state.generation,
            cancel: CancellationToken::new(),
            state: State::Available,
        })
    }
    fn gateway(&self) -> Gateway {
        Gateway {
            control: self.service.clone(),
        }
    }

    /// Called only after the future bound adapter strictly parses one
    /// approved tools/call envelope and consumes its RPC id in Session.
    /// No second JSON parser, arbitrary command or credential args here.
    fn admit(
        &mut self,
        permit: RequestPermit,
        rpc_id: Value,
        connection_id: &str,
        current: &Owner,
        now: Instant,
    ) -> Result<Ticket, Error> {
        if !matches!(self.state, State::Available) {
            return Err(Error::Exhausted);
        }
        if self.cancel.is_cancelled()
            || !self.owner.matches(current)
            || !self.service.live_at(now)
            || !self
                .service
                .lock()
                .is_ok_and(|state| state.generation == self.service_generation)
        {
            return Err(Error::Stale {
                possibly_run: self.retire().possibly_run,
            });
        }
        if connection_id != self.owner.selected_id || !valid_id(connection_id) {
            return Err(Error::InvalidRequest);
        }
        let key = request_key(&rpc_id).ok_or(Error::InvalidRequest)?;
        let Route::Rpc(session) = &permit.route else {
            return Err(Error::InvalidRequest);
        };
        if !Arc::ptr_eq(&permit.control, &self.service)
            || permit.generation != self.service_generation
        {
            return Err(Error::InvalidRequest);
        }
        let ticket = Ticket {
            broker: self.identity.clone(),
            service_generation: permit.generation,
            permit_nonce: permit.nonce,
            session: session.clone(),
            key: Arc::new(key),
        };
        let deadline = now
            .checked_add(OPERATION_LIMIT)
            .ok_or(Error::InvalidRequest)?
            .min(self.service.grant.deadline());
        let gate = OperationGate {
            service_cancel: permit.cancellation(),
            local_cancel: self.cancel.child_token(),
            deadline,
        };
        let op = Operation {
            ticket: ticket.clone(),
            permit,
            rpc_id,
            gate,
        };
        if !op.current(&self.gateway(), now, true) {
            // The permit was never consumed as an operation; no side effect.
            return Err(Error::InvalidRequest);
        }
        self.state = State::Waiting(op);
        Ok(ticket)
    }

    fn retire(&mut self) -> Retirement {
        let receipt = Retirement {
            possibly_run: self.state.possibly_run(),
        };
        self.cancel.cancel();
        self.state = State::Retired(receipt);
        receipt
    }

    fn check(&mut self, ticket: &Ticket, current: &Owner, now: Instant) -> Result<(), Error> {
        let Some(op) = self.state.op() else {
            return Err(Error::WrongPhase);
        };
        if !op.ticket.matches(ticket) {
            // A stale callback belonging to a different request is inert.
            return Err(Error::WrongTicket);
        }
        if !self.owner.matches(current)
            || !current.action_ready()
            || !op.current(&self.gateway(), now.max(Instant::now()), false)
        {
            return Err(Error::Stale {
                possibly_run: self.retire().possibly_run,
            });
        }
        Ok(())
    }

    /// User approves one exact current inbound monitor request. Sink is
    /// synthetic only; real admission must not wait or hold policy mutex.
    /// Mark possibly-run conservatively for an admitted channel request,
    /// not as proof the server ran it. No second grant on any failure.
    fn approve_probe(
        &mut self,
        ticket: &Ticket,
        current: &Owner,
        now: Instant,
        confirmed: bool,
        sink: impl FnOnce(ReviewedCommand, &OperationGate) -> QueueReceipt,
    ) -> Result<(), Error> {
        self.check(ticket, current, now)?;
        if !matches!(self.state, State::Waiting(_)) {
            return Err(Error::WrongPhase);
        }
        if !confirmed {
            self.retire();
            return Err(Error::Declined);
        }
        let (command, pending) = ProbeReview::new().approve(true).map_err(Error::Probe)?;
        let State::Waiting(op) = std::mem::replace(
            &mut self.state,
            State::Retired(Retirement {
                possibly_run: false,
            }),
        ) else {
            unreachable!();
        };
        // Recheck immediately before the fake dispatch. A real worker
        // also has to enforce these cancellations during queue/channel IO.
        if !op.current(&self.gateway(), now.max(Instant::now()), false) {
            self.cancel.cancel();
            return Err(Error::Stale {
                possibly_run: false,
            });
        }
        match sink(command, &op.gate) {
            QueueReceipt::NotAdmitted => {
                self.cancel.cancel();
                Err(Error::NotAdmitted)
            }
            QueueReceipt::Admitted => {
                self.state = State::Running(op, pending);
                self.check(ticket, current, now)
            }
        }
    }

    /// Completes exactly the previously admitted work with an actual
    /// typed exec outcome; no cached or caller-constructed JSON.
    fn complete(
        &mut self,
        ticket: &Ticket,
        current: &Owner,
        now: Instant,
        outcome: Outcome,
    ) -> Result<(), Error> {
        self.check(ticket, current, now)?;
        if !matches!(self.state, State::Running(..)) {
            return Err(Error::WrongPhase);
        }
        let State::Running(op, pending) = std::mem::replace(
            &mut self.state,
            State::Retired(Retirement { possibly_run: true }),
        ) else {
            unreachable!();
        };
        match pending.finish(outcome) {
            Ok(review) => {
                self.state = State::Review(op, review);
                self.check(ticket, current, now)
            }
            Err(error) => {
                self.cancel.cancel();
                // This is a trusted actual ExecTask outcome in the future.
                // A precise no-run receipt can refine the conservative
                // admitted state; otherwise retain possibly-run.
                if matches!(
                    error,
                    ProbeError::Incomplete {
                        may_have_run: false,
                        ..
                    }
                ) {
                    self.state = State::Retired(Retirement {
                        possibly_run: false,
                    });
                }
                Err(Error::Probe(error))
            }
        }
    }

    fn preview(&mut self, ticket: &Ticket, current: &Owner, now: Instant) -> Result<&str, Error> {
        self.check(ticket, current, now)?;
        if let State::Review(_, review) = &self.state {
            Ok(review.preview())
        } else {
            Err(Error::WrongPhase)
        }
    }

    /// Second explicit local approval of exact returned data. Move permit
    /// to the future writer, retaining its ownership until actual write /
    /// disconnect. This does not claim that data was delivered.
    fn approve_disclosure(
        &mut self,
        ticket: &Ticket,
        current: &Owner,
        now: Instant,
        confirmed: bool,
    ) -> Result<ReplyLoan, Error> {
        self.check(ticket, current, now)?;
        if !matches!(self.state, State::Review(..)) {
            return Err(Error::WrongPhase);
        }
        if !confirmed {
            self.retire();
            return Err(Error::Declined);
        }
        let State::Review(op, review) = std::mem::replace(&mut self.state, State::Loaned) else {
            unreachable!()
        };
        let approved = review.approve(true).map_err(Error::Probe)?;
        Ok(ReplyLoan {
            op,
            approved,
            owner: self.owner.clone(),
        })
    }
}
impl Drop for Broker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct ReplyLoan {
    op: Operation,
    approved: ApprovedSnapshot,
    owner: Owner,
}
impl ReplyLoan {
    /// Single fake writer callback representing one bounded attempt, not a
    /// remote result or delivery guarantee. Permit stays owned throughout.
    /// Production must keep it through actual header/body write and close.
    fn write_with(
        self,
        gateway: &Gateway,
        current: &Owner,
        now: Instant,
        sink: impl FnOnce(&Value, &str, &OperationGate) -> FakeWriteReceipt,
    ) -> Result<FakeWriteReceipt, Error> {
        if !self.owner.matches(current)
            || !current.action_ready()
            || !self.op.current(gateway, now.max(Instant::now()), false)
        {
            return Err(Error::Stale { possibly_run: true });
        }
        // No state mutex across caller's fake sink; its output cannot
        // be recalled if retirement races an already submitted write.
        Ok(sink(&self.op.rpc_id, self.approved.json(), &self.op.gate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        mcp_managed::{ManagedReview, PolicyError, ServiceOwner},
        mcp_protocol::{ConnectionProjection, PROTOCOL_VERSION, SnapshotReview},
        remote_exec::IncompleteReason,
    };
    use hyper::{Method, Request, StatusCode};
    use serde_json::json;
    use std::{
        net::{Ipv4Addr, SocketAddr},
        num::NonZeroU16,
    };
    use zeroize::Zeroizing;

    const SYNTHETIC_SAMPLE: &[u8] = b"MXBEGIN\thost\nhostname\tsynthetic\nuptime\t123\nMXEND\thost\nMXBEGIN\tos_release\nMXEND\tos_release\nMXBEGIN\tcpu_stat\nMXEND\tcpu_stat\nMXBEGIN\tloadavg\nMXEND\tloadavg\nMXBEGIN\tmeminfo\nMXEND\tmeminfo\nMXBEGIN\tdf\nMXDFSTATUS\t1\nMXEND\tdf\n";
    fn local() -> Owner {
        Owner {
            pane_life: Arc::new(()),
            row_witness: Arc::new(()),
            window: 1,
            tab: 2,
            pane: 3,
            pane_generation: 4,
            files_context: 5,
            close_epoch: 6,
            selected_id: "synthetic-a".into(),
            catalog_revision: Some(7),
            visible_connected: true,
            active_window: true,
            interaction_clear: true,
        }
    }
    fn head(g: &Gateway, token: &str, session: Option<&str>, len: usize) -> Request<()> {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("host", g.control.host.as_str())
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .header("content-length", len.to_string());
        if let Some(session) = session {
            builder = builder.header("mcp-session-id", session);
        }
        builder.body(()).unwrap()
    }
    fn permit(
        g: &Gateway,
        t: &str,
        id: Option<&str>,
        len: usize,
    ) -> Result<RequestPermit, PolicyError> {
        let conn = g.capture_peer(SocketAddr::from((Ipv4Addr::LOCALHOST, 50000)))?;
        g.admit(conn, &head(g, t, id, len))
    }
    fn fixture() -> (ServiceOwner, Gateway, Zeroizing<String>, String, Owner) {
        let snapshot = SnapshotReview::new(vec![
            ConnectionProjection::new(
                "synthetic-a".into(),
                "Synthetic A".into(),
                "fixture.invalid".into(),
                22,
                "fixture".into(),
            )
            .unwrap(),
        ])
        .unwrap();
        let review = ManagedReview::new(
            NonZeroU16::new(18765).unwrap(),
            "synthetic client".into(),
            snapshot,
        )
        .unwrap();
        // Actual pure policy grant, no listener. Real bound-ready evidence
        // will be required before exposing the tool in production.
        let (owner, g, p) = review.approve(true).unwrap();
        let token = p
            .reveal(&owner)
            .unwrap()
            .disclose(|value| Zeroizing::new(value.to_owned()))
            .unwrap();
        let init=serde_json::to_vec(&json!({
            "jsonrpc":"2.0","id":0,"method":"initialize","params":{
                "protocolVersion":PROTOCOL_VERSION,"capabilities":{},"clientInfo":{"name":"fixture","version":"1"}
            }
        })).unwrap();
        let reply = g
            .finish(permit(&g, &token, None, init.len()).unwrap(), &init)
            .unwrap()
            .authorize_write(&g)
            .unwrap();
        let id = reply.session_id().unwrap().unwrap().to_owned();
        drop(reply);
        let notice = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let reply = g
            .finish(permit(&g, &token, Some(&id), notice.len()).unwrap(), notice)
            .unwrap()
            .authorize_write(&g)
            .unwrap();
        assert_eq!(reply.status(), StatusCode::ACCEPTED);
        drop(reply);
        (owner, g, token, id, local())
    }
    fn inbound(g: &Gateway, t: &str, id: &str) -> RequestPermit {
        // Header/permit exact actual Gateway; deferred parser is not yet
        // wired, hence do not feed a purported unavailable tool to finish.
        let body=br#"{"jsonrpc":"2.0","id":"request-7","method":"tools/call","params":{"name":"server_monitor","arguments":{"connection_id":"synthetic-a"}}}"#;
        permit(g, t, Some(id), body.len()).unwrap()
    }
    fn sample() -> Outcome {
        Outcome::Completed {
            stdout: SYNTHETIC_SAMPLE.to_vec(),
            stderr: vec![],
            exit_status: 0,
        }
    }
    fn admitted(
        b: &mut Broker,
        g: &Gateway,
        t: &str,
        id: &str,
        owner: &Owner,
        now: Instant,
    ) -> Ticket {
        b.admit(
            inbound(g, t, id),
            json!("request-7"),
            "synthetic-a",
            owner,
            now,
        )
        .unwrap()
    }
    fn queue(_: ReviewedCommand, gate: &OperationGate) -> QueueReceipt {
        assert!(gate.live_at(Instant::now()));
        QueueReceipt::Admitted
    }

    #[test]
    fn exact_review_then_one_fake_dispatch_then_exact_data_review_writer_holds_permit() {
        let (_service, g, token, session, owner) = fixture();
        let now = Instant::now();
        let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
        let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
        assert!(g.status().unwrap().busy);
        assert!(matches!(
            permit(&g, &token, Some(&session), 10),
            Err(PolicyError::Busy)
        ));
        assert!(matches!(
            b.preview(&ticket, &owner, now),
            Err(Error::WrongPhase)
        ));
        let mut count = 0;
        b.approve_probe(&ticket, &owner, now, true, |command, gate| {
            count += 1;
            queue(command, gate)
        })
        .unwrap();
        assert!(matches!(
            b.approve_probe(&ticket, &owner, now, true, |_, _| panic!(
                "duplicate dispatch"
            )),
            Err(Error::WrongPhase)
        ));
        assert_eq!(count, 1);
        b.complete(&ticket, &owner, now, sample()).unwrap();
        let shown = b.preview(&ticket, &owner, now).unwrap().to_owned();
        let parsed: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(parsed["hostname"], "synthetic");
        assert_eq!(parsed["complete"], false);
        let loan = b.approve_disclosure(&ticket, &owner, now, true).unwrap();
        assert!(matches!(
            b.approve_disclosure(&ticket, &owner, now, true),
            Err(Error::WrongPhase)
        ));
        assert!(g.status().unwrap().busy);
        let mut writes = 0;
        assert_eq!(
            loan.write_with(&g, &owner, now, |id, text, gate| {
                assert_eq!(id, &json!("request-7"));
                assert_eq!(text, shown);
                assert!(gate.live_at(Instant::now()));
                assert!(g.status().unwrap().busy);
                writes += 1;
                FakeWriteReceipt::Submitted
            })
            .unwrap(),
            FakeWriteReceipt::Submitted
        );
        assert_eq!(writes, 1);
        assert!(!g.status().unwrap().busy);
        assert!(matches!(
            b.admit(
                inbound(&g, &token, &session),
                json!("request-new"),
                "synthetic-a",
                &owner,
                now
            ),
            Err(Error::Exhausted)
        ));
        assert!(!g.status().unwrap().busy);
    }

    #[test]
    fn wrong_grant_row_service_session_id_and_stale_ticket_cannot_dispatch() {
        let (_service, g, token, session, owner) = fixture();
        let now = Instant::now();
        let mut hidden = owner.clone();
        hidden.selected_id = "synthetic-hidden".into();
        assert!(matches!(
            Broker::approved(&g, hidden, 1, true, now),
            Err(Error::InvalidRequest)
        ));
        assert!(matches!(
            Broker::approved(&g, owner.clone(), 1, false, now),
            Err(Error::Declined)
        ));
        assert!(matches!(
            Broker::approved(&g, owner.clone(), 2, true, now),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
        let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
        assert!(matches!(
            b.admit(
                inbound(&g, &token, &session),
                json!("id"),
                "hidden",
                &owner,
                now
            ),
            Err(Error::InvalidRequest)
        ));
        assert!(matches!(
            b.admit(
                inbound(&g, &token, &session),
                json!([]),
                "synthetic-a",
                &owner,
                now
            ),
            Err(Error::InvalidRequest)
        ));
        let (_other, other_g, other_token, other_session, _) = fixture();
        assert!(matches!(
            b.admit(
                inbound(&other_g, &other_token, &other_session),
                json!("id"),
                "synthetic-a",
                &owner,
                now
            ),
            Err(Error::InvalidRequest)
        ));
        assert!(!other_g.status().unwrap().busy);
        let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
        let mut wrong = ticket.clone();
        wrong.session = "wrong".into();
        assert!(matches!(
            b.approve_probe(&wrong, &owner, now, true, |_, _| panic!("wrong session")),
            Err(Error::WrongTicket)
        ));
        let mut wrong = ticket.clone();
        wrong.key = Arc::new(request_key(&json!(7)).unwrap());
        assert!(matches!(
            b.approve_probe(&wrong, &owner, now, true, |_, _| panic!("wrong typed id")),
            Err(Error::WrongTicket)
        ));
        let mut wrong = ticket.clone();
        wrong.permit_nonce += 1;
        assert!(matches!(
            b.approve_probe(&wrong, &owner, now, true, |_, _| panic!("wrong nonce")),
            Err(Error::WrongTicket)
        ));
        let mut wrong = ticket.clone();
        wrong.broker = Arc::new(());
        assert!(matches!(
            b.approve_probe(&wrong, &owner, now, true, |_, _| panic!("wrong owner")),
            Err(Error::WrongTicket)
        ));
        assert!(g.status().unwrap().busy);
        let mut changed = owner.clone();
        changed.row_witness = Arc::new(()); // same visible ID/revision, different exact witness
        assert!(matches!(
            b.approve_probe(&ticket, &changed, now, true, |_, _| panic!("stale row")),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
        assert!(!g.status().unwrap().busy);
    }

    #[test]
    fn every_local_owner_field_and_lease_change_fails_closed() {
        for field in 0..12 {
            let (_service, g, token, session, owner) = fixture();
            let now = Instant::now();
            let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
            let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
            let mut changed = owner.clone();
            match field {
                0 => changed.pane_life = Arc::new(()),
                1 => changed.window += 1,
                2 => changed.tab += 1,
                3 => changed.pane += 1,
                4 => changed.pane_generation += 1,
                5 => changed.files_context += 1,
                6 => changed.close_epoch += 1,
                7 => changed.catalog_revision = Some(100),
                8 => changed.selected_id = "other".into(),
                9 => changed.visible_connected = false,
                10 => changed.active_window = false,
                _ => changed.interaction_clear = false,
            }
            assert!(matches!(
                b.approve_probe(&ticket, &changed, now, true, |_, _| panic!("changed owner")),
                Err(Error::Stale {
                    possibly_run: false
                })
            ));
        }
        let (_service, g, token, session, owner) = fixture();
        let now = Instant::now();
        let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
        let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
        assert!(matches!(
            b.approve_probe(&ticket, &owner, now + OPERATION_LIMIT, true, |_, _| panic!(
                "expired"
            )),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
        assert!(!g.status().unwrap().busy);
    }

    #[test]
    fn decline_not_admitted_and_exec_failure_consume_one_shot_without_retry() {
        for mode in 0..3 {
            let (_service, g, token, session, owner) = fixture();
            let now = Instant::now();
            let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
            let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
            match mode {
                0 => assert!(matches!(
                    b.approve_probe(&ticket, &owner, now, false, |_, _| panic!("declined")),
                    Err(Error::Declined)
                )),
                1 => assert!(matches!(
                    b.approve_probe(&ticket, &owner, now, true, |_, _| QueueReceipt::NotAdmitted),
                    Err(Error::NotAdmitted)
                )),
                _ => {
                    b.approve_probe(&ticket, &owner, now, true, queue).unwrap();
                    assert!(matches!(
                        b.complete(
                            &ticket,
                            &owner,
                            now,
                            Outcome::Incomplete {
                                reason: IncompleteReason::Cancelled,
                                may_have_run: false
                            }
                        ),
                        Err(Error::Probe(ProbeError::Incomplete {
                            may_have_run: false,
                            ..
                        }))
                    ));
                }
            }
            assert_eq!(
                b.retire(),
                Retirement {
                    possibly_run: false
                }
            );
            assert!(!g.status().unwrap().busy);
            assert!(matches!(
                b.admit(
                    inbound(&g, &token, &session),
                    json!("retry"),
                    "synthetic-a",
                    &owner,
                    now
                ),
                Err(Error::Exhausted)
            ));
        }
    }

    #[test]
    fn cancel_stop_rotate_during_or_after_dispatch_never_disclose_late_data() {
        for phase in 0..4 {
            let (service, g, token, session, owner) = fixture();
            let now = Instant::now();
            let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
            let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
            if phase == 0 {
                service.stop();
                assert!(matches!(
                    b.approve_probe(&ticket, &owner, now, true, |_, _| panic!("stopped")),
                    Err(Error::Stale {
                        possibly_run: false
                    })
                ));
                continue;
            }
            let mut seen_gate = None;
            if phase == 1 {
                assert!(matches!(
                    b.approve_probe(&ticket, &owner, now, true, |_, gate| {
                        seen_gate = Some(gate.clone());
                        service.rotate(1, true).unwrap();
                        QueueReceipt::Admitted
                    }),
                    Err(Error::Stale { possibly_run: true })
                ));
                assert!(seen_gate.unwrap().service_cancel.is_cancelled());
                continue;
            }
            b.approve_probe(&ticket, &owner, now, true, |command, gate| {
                seen_gate = Some(gate.clone());
                queue(command, gate)
            })
            .unwrap();
            if phase == 2 {
                assert_eq!(b.retire(), Retirement { possibly_run: true });
                assert!(seen_gate.unwrap().local_cancel.is_cancelled());
                assert!(matches!(
                    b.complete(&ticket, &owner, now, sample()),
                    Err(Error::WrongPhase)
                ));
                continue;
            }
            b.complete(&ticket, &owner, now, sample()).unwrap();
            let loan = b.approve_disclosure(&ticket, &owner, now, true).unwrap();
            // The loan holds the exact permit despite transfer out of
            // broker; local cancellation still invalidates it.
            assert!(g.status().unwrap().busy);
            assert_eq!(b.retire(), Retirement { possibly_run: true });
            assert!(matches!(
                loan.write_with(&g, &owner, now, |_, _, _| panic!("late write")),
                Err(Error::Stale { possibly_run: true })
            ));
            assert!(!g.status().unwrap().busy);
        }
    }

    #[test]
    fn waiting_may_arrive_inactive_but_cannot_execute_without_actual_active_review() {
        let (_service, g, token, session, owner) = fixture();
        let now = Instant::now();
        let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
        let mut inactive = owner.clone();
        inactive.active_window = false;
        let ticket = admitted(&mut b, &g, &token, &session, &inactive, now);
        assert!(g.status().unwrap().busy);
        // The original local owner must deliberately return and approve.
        assert!(matches!(
            b.approve_probe(&ticket, &inactive, now, true, |_, _| panic!("inactive")),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
        assert!(!g.status().unwrap().busy);
    }

    #[test]
    fn client_cancellation_and_exact_service_lease_cap() {
        let (_service, g, token, session, owner) = fixture();
        let now = Instant::now();
        let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
        let p = inbound(&g, &token, &session);
        let client = p.cancellation();
        let ticket = b
            .admit(p, json!("request"), "synthetic-a", &owner, now)
            .unwrap();
        client.cancel();
        assert!(matches!(
            b.approve_probe(&ticket, &owner, now, true, |_, _| panic!("client canceled")),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
        let (_service, g, token, session, owner) = fixture();
        let near = g.deadline() - Duration::from_secs(1);
        let mut b = Broker::approved(&g, owner.clone(), 1, true, near).unwrap();
        let epoch = g
            .capture_peer(SocketAddr::from((Ipv4Addr::LOCALHOST, 50001)))
            .unwrap();
        let p = g
            .admit_at(epoch, &head(&g, &token, Some(&session), 100), near)
            .unwrap();
        let ticket = b
            .admit(p, json!("near lease"), "synthetic-a", &owner, near)
            .unwrap();
        assert_eq!(b.state.op().unwrap().gate.deadline, g.deadline());
        assert!(matches!(
            b.approve_probe(&ticket, &owner, g.deadline(), true, |_, _| panic!(
                "expired lease"
            )),
            Err(Error::Stale {
                possibly_run: false
            })
        ));
    }

    #[test]
    fn actual_rotation_before_dispatch_or_after_loan_never_releases_new_permit() {
        for after_loan in [false, true] {
            let (service, g, token, session, owner) = fixture();
            let now = Instant::now();
            let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
            let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
            let loan = if after_loan {
                b.approve_probe(&ticket, &owner, now, true, queue).unwrap();
                b.complete(&ticket, &owner, now, sample()).unwrap();
                Some(b.approve_disclosure(&ticket, &owner, now, true).unwrap())
            } else {
                None
            };
            let newest = service
                .rotate(1, true)
                .unwrap()
                .reveal(&service)
                .unwrap()
                .disclose(|value| Zeroizing::new(value.to_owned()))
                .unwrap();
            let next = permit(&g, &newest, None, 100).unwrap();
            assert!(g.status().unwrap().busy);
            if let Some(loan) = loan {
                assert!(matches!(
                    loan.write_with(&g, &owner, now, |_, _, _| panic!("old loan")),
                    Err(Error::Stale { possibly_run: true })
                ));
            } else {
                assert!(matches!(
                    b.approve_probe(&ticket, &owner, now, true, |_, _| panic!("old request")),
                    Err(Error::Stale {
                        possibly_run: false
                    })
                ));
            }
            assert!(g.status().unwrap().busy);
            drop(next);
            assert!(!g.status().unwrap().busy);
        }
    }

    #[test]
    fn final_decline_expiry_wrong_writer_and_indeterminate_write_no_retry() {
        for mode in 0..4 {
            let (_service, g, token, session, owner) = fixture();
            let now = Instant::now();
            let mut b = Broker::approved(&g, owner.clone(), 1, true, now).unwrap();
            let ticket = admitted(&mut b, &g, &token, &session, &owner, now);
            b.approve_probe(&ticket, &owner, now, true, queue).unwrap();
            b.complete(&ticket, &owner, now, sample()).unwrap();
            match mode {
                0 => assert!(matches!(
                    b.approve_disclosure(&ticket, &owner, now, false),
                    Err(Error::Declined)
                )),
                1 => assert!(matches!(
                    b.approve_disclosure(&ticket, &owner, now + OPERATION_LIMIT, true),
                    Err(Error::Stale { possibly_run: true })
                )),
                2 => {
                    let loan = b.approve_disclosure(&ticket, &owner, now, true).unwrap();
                    let (_other, other, _, _, _) = fixture();
                    assert!(matches!(
                        loan.write_with(&other, &owner, now, |_, _, _| panic!("wrong writer")),
                        Err(Error::Stale { possibly_run: true })
                    ));
                }
                _ => {
                    let loan = b.approve_disclosure(&ticket, &owner, now, true).unwrap();
                    assert_eq!(
                        loan.write_with(&g, &owner, now, |_, _, _| FakeWriteReceipt::Indeterminate)
                            .unwrap(),
                        FakeWriteReceipt::Indeterminate
                    );
                }
            }
            assert_eq!(b.retire(), Retirement { possibly_run: true });
            assert!(!g.status().unwrap().busy);
            assert!(matches!(
                b.admit(
                    inbound(&g, &token, &session),
                    json!("retry"),
                    "synthetic-a",
                    &owner,
                    now
                ),
                Err(Error::Exhausted)
            ));
        }
    }
}
