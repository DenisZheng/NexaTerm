//! Login-only experimental bridge from reviewed native metadata to the pinned
//! SSH transport. No persistent profile field, UI plaintext, PTY or reconnect.
use super::{CLOSE_LIMIT, Pin};
use crate::{Fingerprint, profiles::ReviewedVaultPassword, vault_worker::PasswordPermit};
use russh::{Disconnect, client};
use std::{
    future::{Future, poll_fn},
    sync::{Arc, Mutex},
    task::Poll,
    time::Duration,
};
use tokio::time::timeout;

const CONNECT_LIMIT: Duration = Duration::from_secs(10);
const AUTH_LIMIT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VaultPasswordOutcome {
    Authenticated,
    Rejected,
    ProfileChanged,
    InvalidReference,
    PinMismatch(Fingerprint),
    HandshakeFailed,
    CancelledBeforeAuth,
    /// An auth future was polled: its private russh queue may have accepted
    /// the message. Cancellation cannot retract bytes or a queued request.
    AuthPossiblySubmitted,
}

#[derive(Default)]
struct Hooks {
    #[cfg(test)]
    before_read: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_poll: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    after_poll: Option<Box<dyn FnOnce() + Send>>,
}
impl Hooks {
    fn before_read(&mut self) {
        #[cfg(test)]
        if let Some(f) = self.before_read.take() {
            f();
        }
    }
    fn before_poll(&mut self) {
        #[cfg(test)]
        if let Some(f) = self.before_poll.take() {
            f();
        }
    }
    fn after_poll(&mut self) {
        #[cfg(test)]
        if let Some(f) = self.after_poll.take() {
            f();
        }
    }
}

/// Explicit one-shot login test only. Call on a background runtime; no GUI
/// plumbing yet. A review and reservation are consumed, never replayed.
pub async fn test_saved_vault_password(
    attempt: crate::vault_worker::ReviewedPasswordAttempt,
) -> VaultPasswordOutcome {
    let (review, permit) = attempt.into_parts();
    run(review, permit, Hooks::default()).await
}

async fn run(
    review: ReviewedVaultPassword,
    permit: PasswordPermit,
    hooks: Hooks,
) -> VaultPasswordOutcome {
    use VaultPasswordOutcome::*;
    let cancel = tokio_util::sync::CancellationToken::new();
    match connect_inner(review, permit, hooks, &cancel).await {
        Ok((connection, permit)) => {
            let _ = timeout(
                CLOSE_LIMIT,
                connection.disconnect(Disconnect::ByApplication, "", ""),
            )
            .await;
            if permit.finish(|| {}) {
                Authenticated
            } else {
                AuthPossiblySubmitted
            }
        }
        Err(outcome) => outcome,
    }
}

pub(super) async fn connect_reviewed_vault(
    attempt: crate::vault_worker::ReviewedPasswordAttempt,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(super::SshClient, PasswordPermit), VaultPasswordOutcome> {
    let (review, permit) = attempt.into_parts();
    connect_inner(review, permit, Hooks::default(), cancel).await
}

async fn connect_inner(
    review: ReviewedVaultPassword,
    mut permit: PasswordPermit,
    mut hooks: Hooks,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(super::SshClient, PasswordPermit), VaultPasswordOutcome> {
    use VaultPasswordOutcome::*;
    if review.reference() != permit.reference() {
        return Err(InvalidReference);
    }
    if !permit.current() || cancel.is_cancelled() {
        return Err(CancelledBeforeAuth);
    }
    let target = match review.guarded_target() {
        Ok((target, _guard)) => target,
        Err(_) => return Err(ProfileChanged),
    };
    let token = permit.revoked();
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected: target.host_key,
        rejected: rejected.clone(),
        remote_forward: None,
        x11: None,
    };
    let mut config = client::Config::default();
    config.nodelay = true;
    let config = Arc::new(config);
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(CancelledBeforeAuth),
        _ = token.cancelled() => return Err(CancelledBeforeAuth),
        result = timeout(CONNECT_LIMIT, client::connect(config, target.address.as_str(), pin)) => result,
    };
    let mut connection = match result {
        Ok(Ok(connection)) => connection,
        _ => {
            return Err(rejected
                .lock()
                .ok()
                .and_then(|p| *p)
                .map_or(HandshakeFailed, PinMismatch));
        }
    };
    let outcome = async {
        hooks.before_read();
        if !permit.current() || cancel.is_cancelled() {
            return CancelledBeforeAuth;
        }
        let (fresh, _profile_guard) = match review.guarded_target() {
            Ok(pair) => pair,
            Err(_) => return ProfileChanged,
        };
        let material = tokio::select! {
            biased;
            _ = cancel.cancelled() => return CancelledBeforeAuth,
            _ = token.cancelled() => return CancelledBeforeAuth,
            result = timeout(AUTH_LIMIT, permit.after_pin()) => match result {
                Ok(Ok(material)) => material,
                _ if !permit.current() || cancel.is_cancelled() => return CancelledBeforeAuth,
                _ => return InvalidReference,
            },
        };
        hooks.before_poll();
        let crate::vault_worker::AuthMaterial {
            password,
            _guard: _vault_writer_guard,
        } = material;
        let mut future = Box::pin(async {
            connection
                .authenticate_password(fresh.user, password.into_protocol_secret())
                .await
        });
        let mut polled = false;
        let result = timeout(AUTH_LIMIT, async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                _ = token.cancelled() => None,
                r = poll_fn(|cx| {
                    if cancel.is_cancelled() { return Poll::Ready(None); }
                    let result = permit.while_current(|| {polled = true; future.as_mut().poll(cx)});
                    if polled {hooks.after_poll();}
                    match result {Some(poll) => poll.map(Some), None => Poll::Ready(None)}
                }) => r,
            }
        })
        .await;
        drop(future);
        if !permit.current() || cancel.is_cancelled() || !matches!(result, Ok(Some(Ok(_)))) {
            return if polled {
                AuthPossiblySubmitted
            } else {
                CancelledBeforeAuth
            };
        }
        match result {
            Ok(Some(Ok(answer))) if answer.success() => Authenticated,
            Ok(Some(Ok(_))) => Rejected,
            _ => AuthPossiblySubmitted,
        }
    }
    .await;
    if outcome == Authenticated {
        // The exact already-authenticated client is transferred, never reconnected.
        return Ok((connection, permit));
    }
    let _ = timeout(
        CLOSE_LIMIT,
        connection.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    let outcome = if outcome == Rejected && !permit.current() {
        AuthPossiblySubmitted
    } else {
        outcome
    };
    Err(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        profiles::{Profile, ProfileAuth, ProfileStore},
        vault::{MasterPassword, SecretKind, SecretRef, SecretValue},
        vault_worker::{Applied, Operation, Outcome, Status, Task, VaultWorker},
    };
    use russh::{
        Channel, ChannelId, MethodKind, MethodSet, Pty,
        keys::{Algorithm, HashAlg, PrivateKey},
        server::{self, Auth},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{net::TcpListener, task::JoinHandle};
    const PASSWORD: &str = "  synthetic vault password 雪  ";

    struct Peer {
        tries: Arc<AtomicUsize>,
        others: Arc<AtomicUsize>,
        pty: Arc<Mutex<Option<(u32, u32)>>>,
        shell: Arc<AtomicUsize>,
        bytes: Arc<Mutex<Vec<u8>>>,
        gate: Option<Arc<tokio::sync::Notify>>,
        channel: Option<Channel<server::Msg>>,
    }
    impl server::Handler for Peer {
        type Error = russh::Error;
        async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
            self.tries.fetch_add(1, Ordering::SeqCst);
            Ok(if user == "fixture" && password == PASSWORD {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }
        async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
            self.others.fetch_add(1, Ordering::SeqCst);
            Ok(Auth::reject())
        }
        async fn channel_open_session(
            &mut self,
            channel: Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.channel = Some(channel);
            reply.accept().await;
            Ok(())
        }
        async fn pty_request(
            &mut self,
            id: ChannelId,
            _: &str,
            cols: u32,
            rows: u32,
            _: u32,
            _: u32,
            _: &[(Pty, u32)],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            *self.pty.lock().unwrap() = Some((cols, rows));
            session.channel_success(id)
        }
        async fn shell_request(
            &mut self,
            id: ChannelId,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.shell.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            session.channel_success(id)?;
            session.data(id, b"synthetic shell ready".as_slice())
        }
        async fn data(
            &mut self,
            _: ChannelId,
            data: &[u8],
            _: &mut server::Session,
        ) -> Result<(), Self::Error> {
            self.bytes.lock().unwrap().extend_from_slice(data);
            Ok(())
        }
    }
    struct Fixture {
        _tmp: tempfile::TempDir,
        worker: Arc<VaultWorker>,
        store: ProfileStore,
        reference: SecretRef,
        tries: Arc<AtomicUsize>,
        others: Arc<AtomicUsize>,
        pty: Arc<Mutex<Option<(u32, u32)>>>,
        shell: Arc<AtomicUsize>,
        bytes: Arc<Mutex<Vec<u8>>>,
        server: JoinHandle<()>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }
    async fn receipt(task: &mut Task) -> Outcome {
        timeout(Duration::from_secs(30), async {
            loop {
                if let Some(r) = task.poll() {
                    return r.outcome;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap()
    }
    impl Fixture {
        async fn new(wrong_pin: bool) -> Self {
            Self::with_gate(wrong_pin, None).await
        }
        async fn with_gate(wrong_pin: bool, gate: Option<Arc<tokio::sync::Notify>>) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let worker = Arc::new(VaultWorker::start(tmp.path().to_owned()).unwrap());
            timeout(Duration::from_secs(10), async {
                while worker.snapshot().status != Status::Locked {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
            let epoch = worker.snapshot().epoch;
            let mut task = worker
                .submit(
                    epoch,
                    Operation::Create(
                        MasterPassword::from_string("synthetic master".into()).unwrap(),
                    ),
                )
                .ok()
                .unwrap();
            assert!(matches!(
                receipt(&mut task).await,
                Outcome::Completed(Applied::Created)
            ));
            let mut task = worker
                .submit(
                    epoch,
                    Operation::Insert {
                        kind: SecretKind::SshPassword,
                        label: "fixture".into(),
                        value: SecretValue::from_string(PASSWORD.into()).unwrap(),
                    },
                )
                .ok()
                .unwrap();
            let Outcome::Completed(Applied::Inserted(reference)) = receipt(&mut task).await else {
                panic!("fixture insert")
            };
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let fingerprint = if wrong_pin {
                PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
                    .unwrap()
                    .public_key()
                    .fingerprint(HashAlg::Sha256)
            } else {
                key.public_key().fingerprint(HashAlg::Sha256)
            };
            let mut store = ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
            store
                .insert(Profile {
                    label: "fixture".into(),
                    address: listener.local_addr().unwrap().to_string(),
                    user: "fixture".into(),
                    auth: ProfileAuth::Password,
                    identity: None,
                    host_key: fingerprint.to_string(),
                    proxy: None,
                    jump_profile_id: None,
                    vault_password_ref: None,
                    advanced: None,
                    initial_dir: None,
                })
                .unwrap();
            let tries = Arc::new(AtomicUsize::new(0));
            let others = Arc::new(AtomicUsize::new(0));
            let pty = Arc::new(Mutex::new(None));
            let shell = Arc::new(AtomicUsize::new(0));
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let peer = Peer {
                tries: tries.clone(),
                others: others.clone(),
                pty: pty.clone(),
                shell: shell.clone(),
                bytes: bytes.clone(),
                gate,
                channel: None,
            };
            let mut cfg = server::Config::default();
            cfg.keys = vec![key];
            cfg.methods = MethodSet::from(&[MethodKind::Password][..]);
            cfg.auth_rejection_time = Duration::ZERO;
            let cfg = Arc::new(cfg);
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                if let Ok(session) = server::run_stream(cfg, stream, peer).await {
                    let _ = session.await;
                }
            });
            Self {
                _tmp: tmp,
                worker,
                store,
                reference,
                tries,
                others,
                pty,
                shell,
                bytes,
                server,
            }
        }
        async fn bind_fixture(&mut self) {
            assert_eq!(self.store.enable_vault_bindings().unwrap(), 1);
            let saved = self.store.get_record("fixture").unwrap().clone();
            let review = self
                .worker
                .review_profile_binding(
                    &self.store,
                    &saved,
                    self.worker.snapshot().epoch,
                    crate::vault::SecretMetadata {
                        reference: self.reference,
                        label: "fixture".into(),
                    },
                )
                .unwrap();
            let mut task = self
                .worker
                .submit(
                    self.worker.snapshot().epoch,
                    Operation::BindProfile(Box::new(review)),
                )
                .ok()
                .unwrap();
            let Outcome::Completed(Applied::ProfileBound(bound)) = receipt(&mut task).await else {
                panic!("fixture bind")
            };
            self.store.reload_verified_vault_binding(&bound).unwrap();
            assert!(
                self.store
                    .get_record("fixture")
                    .unwrap()
                    .profile
                    .target()
                    .is_err()
            );
            assert_eq!(self.worker.auth_read_count(), 0);
        }
        fn review(&self) -> ReviewedVaultPassword {
            self.store
                .review_saved_vault_password(
                    self.store.get_record("fixture").unwrap(),
                    self.reference,
                )
                .unwrap()
        }
        fn attempt(&self) -> crate::vault_worker::ReviewedPasswordAttempt {
            self.worker
                .review_saved_password(
                    &self.store,
                    self.store.get_record("fixture").unwrap(),
                    self.worker.snapshot().epoch,
                    self.reference,
                )
                .unwrap()
        }
        fn permit(&self) -> PasswordPermit {
            self.worker
                .review_password(self.worker.snapshot().epoch, self.reference)
                .unwrap()
        }
        async fn closed(&mut self) {
            timeout(Duration::from_secs(5), &mut self.server)
                .await
                .unwrap()
                .unwrap();
        }
        fn check(&self, reads: usize, requests: usize) {
            assert_eq!(self.worker.auth_read_count(), reads);
            assert_eq!(self.tries.load(Ordering::SeqCst), requests);
            assert_eq!(self.others.load(Ordering::SeqCst), 0);
        }
    }
    #[tokio::test]
    async fn correct_pin_one_password_exact_utf8() {
        let mut fixture = Fixture::new(false).await;
        let attempt = fixture.attempt();
        assert_eq!(fixture.worker.auth_read_count(), 0);
        assert_eq!(
            test_saved_vault_password(attempt).await,
            VaultPasswordOutcome::Authenticated
        );
        fixture.closed().await;
        fixture.check(1, 1);
    }
    #[tokio::test]
    async fn wrong_pin_zero_secret_and_zero_auth() {
        let mut fixture = Fixture::new(true).await;
        assert!(matches!(
            test_saved_vault_password(fixture.attempt()).await,
            VaultPasswordOutcome::PinMismatch(_)
        ));
        fixture.closed().await;
        fixture.check(0, 0);
    }
    #[tokio::test]
    async fn lock_after_pin_before_retrieval_zero_secret_and_zero_auth() {
        let mut fixture = Fixture::new(false).await;
        let worker = fixture.worker.clone();
        let outcome = run(
            fixture.review(),
            fixture.permit(),
            Hooks {
                before_read: Some(Box::new(move || worker.request_lock())),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(outcome, VaultPasswordOutcome::CancelledBeforeAuth);
        fixture.closed().await;
        fixture.check(0, 0);
    }
    #[tokio::test]
    async fn lock_after_retrieval_before_first_poll_zero_auth() {
        let mut fixture = Fixture::new(false).await;
        let worker = fixture.worker.clone();
        let outcome = run(
            fixture.review(),
            fixture.permit(),
            Hooks {
                before_poll: Some(Box::new(move || worker.request_lock())),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(outcome, VaultPasswordOutcome::CancelledBeforeAuth);
        fixture.closed().await;
        fixture.check(1, 0);
    }
    #[tokio::test]
    async fn lock_after_poll_unknown_not_false_zero() {
        let mut fixture = Fixture::new(false).await;
        let worker = fixture.worker.clone();
        let outcome = run(
            fixture.review(),
            fixture.permit(),
            Hooks {
                after_poll: Some(Box::new(move || worker.request_lock())),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(outcome, VaultPasswordOutcome::AuthPossiblySubmitted);
        fixture.closed().await;
        assert_eq!(fixture.worker.auth_read_count(), 1);
        assert!(fixture.tries.load(Ordering::SeqCst) <= 1);
        assert_eq!(fixture.others.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn profile_edit_after_pin_prevents_retrieval_and_auth() {
        let mut fixture = Fixture::new(false).await;
        let path = fixture._tmp.path().join("profiles.json");
        let outcome = run(
            fixture.review(),
            fixture.permit(),
            Hooks {
                before_read: Some(Box::new(move || {
                    let mut other = ProfileStore::at(path).unwrap();
                    let expected = other.get_record("fixture").unwrap().clone();
                    let mut changed = expected.profile.clone();
                    changed.user = "different-fixture".into();
                    other.save(&expected, changed).unwrap();
                })),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(outcome, VaultPasswordOutcome::ProfileChanged);
        fixture.closed().await;
        fixture.check(0, 0);
    }
    #[tokio::test]
    async fn retired_ticket_before_connect_refuses_and_mutation_is_exclusive() {
        let fixture = Fixture::new(false).await;
        let attempt = fixture.attempt();
        let epoch = fixture.worker.snapshot().epoch;
        assert!(matches!(
            fixture
                .worker
                .submit(epoch, Operation::Remove(fixture.reference)),
            Err(crate::vault_worker::Admission::Busy)
        ));
        fixture.worker.request_lock();
        assert_eq!(
            test_saved_vault_password(attempt).await,
            VaultPasswordOutcome::CancelledBeforeAuth
        );
        fixture.check(0, 0);
    }
    #[tokio::test]
    async fn replaced_reference_is_never_read_or_used() {
        let mut fixture = Fixture::new(false).await;
        let review = fixture.review();
        let mut task = fixture
            .worker
            .submit(
                fixture.worker.snapshot().epoch,
                Operation::Replace {
                    reference: fixture.reference,
                    label: "replacement".into(),
                    value: SecretValue::from_string("new value".into()).unwrap(),
                },
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut task).await,
            Outcome::Completed(Applied::Replaced(_))
        ));
        let outcome = run(review, fixture.permit(), Hooks::default()).await;
        assert!(matches!(
            outcome,
            VaultPasswordOutcome::InvalidReference | VaultPasswordOutcome::CancelledBeforeAuth
        ));
        fixture.closed().await;
        fixture.check(0, 0);
    }
    async fn pane_until(
        pane: &mut crate::PaneSession,
        expected: impl Fn(&crate::PaneStatus) -> bool,
    ) {
        timeout(Duration::from_secs(8), async {
            loop {
                pane.poll(Some(terminal_runtime::Viewport::new(83, 27)));
                if expected(pane.status()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn parked_vault_same_auth_shell_and_bytes_lock_after_ack_preserves_session() {
        let mut fixture = Fixture::new(false).await;
        let mut pane = crate::PaneSession::new_parked_saved_vault(fixture.attempt());
        assert!(!pane.poll(Some(terminal_runtime::Viewport::new(83, 27))));
        fixture.check(0, 0);
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |state| state == &crate::PaneStatus::Connected).await;
        fixture.check(1, 1);
        assert_eq!(*fixture.pty.lock().unwrap(), Some((83, 27)));
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 1);
        fixture.worker.request_lock();
        assert!(pane.input(crate::Input::Bytes(b"fixture-pty-bytes".to_vec())));
        timeout(Duration::from_secs(3), async {
            while fixture.bytes.lock().unwrap().as_slice() != b"fixture-pty-bytes" {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(pane.disconnect());
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Closed(_))).await;
        assert!(!pane.reconnect());
        fixture.closed().await;
        fixture.check(1, 1);
    }
    #[tokio::test]
    async fn parked_vault_requires_measured_admission_and_current_lock() {
        let fixture = Fixture::new(false).await;
        let mut pane = crate::PaneSession::new_parked_saved_vault(fixture.attempt());
        assert!(!pane.admit_saved_vault(0, None));
        assert!(!pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        fixture.check(0, 0);
        let mut pane = crate::PaneSession::new_parked_saved_vault(fixture.attempt());
        fixture.worker.request_lock();
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Failed(_))).await;
        fixture.check(0, 0);
        assert!(!pane.reconnect());
    }
    #[tokio::test]
    async fn lock_before_shell_ack_never_publishes_connected() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut fixture = Fixture::with_gate(false, Some(gate.clone())).await;
        let mut pane = crate::PaneSession::new_parked_saved_vault(fixture.attempt());
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        timeout(Duration::from_secs(5), async {
            while fixture.shell.load(Ordering::SeqCst) == 0 {
                pane.poll(Some(terminal_runtime::Viewport::new(83, 27)));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(pane.status(), &crate::PaneStatus::Connecting);
        fixture.worker.request_lock();
        gate.notify_one();
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Failed(_))).await;
        assert!(!pane.vault_shell_admitted());
        assert!(!pane.reconnect());
        fixture.closed().await;
        fixture.check(1, 1);
    }
    #[tokio::test]
    async fn v6_exact_bound_reference_uses_same_actual_parked_terminal() {
        let mut fixture = Fixture::new(false).await;
        fixture.bind_fixture().await;
        let mut pane = crate::PaneSession::new_parked_saved_vault(fixture.attempt());
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |s| s == &crate::PaneStatus::Connected).await;
        fixture.check(1, 1);
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 1);
        assert!(pane.disconnect());
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Closed(_))).await;
        assert!(!pane.reconnect());
        fixture.closed().await;
    }
    async fn wait_vault_quiescent(worker: &VaultWorker, status: Status) {
        timeout(Duration::from_secs(10), async {
            loop {
                let snapshot = worker.snapshot();
                if snapshot.status == status && !snapshot.busy {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
    }

    // Test-only cold restoration of the two immutable files after the source
    // worker is locked and idle. No live snapshot or portable export claim.
    async fn restore_fixture_pair(
        fixture: &Fixture,
    ) -> (tempfile::TempDir, Arc<VaultWorker>, ProfileStore) {
        fixture.worker.request_lock();
        wait_vault_quiescent(&fixture.worker, Status::Locked).await;
        let restored = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let directory = restored.path().canonicalize().unwrap();
        #[cfg(not(unix))]
        let directory = restored.path().to_owned();
        assert_ne!(directory, fixture._tmp.path());
        for file in ["profiles.json", "nexaterm-native-vault-v1.enc"] {
            let original = fixture._tmp.path().join(file);
            let destination = directory.join(file);
            assert!(!destination.exists());
            std::fs::copy(&original, &destination).unwrap();
            assert!(std::fs::read(destination).unwrap() == std::fs::read(original).unwrap());
        }
        let store = ProfileStore::at(directory.join("profiles.json")).unwrap();
        let worker = Arc::new(VaultWorker::start(directory).unwrap());
        wait_vault_quiescent(&worker, Status::Locked).await;
        let mut unlock = worker
            .submit(
                worker.snapshot().epoch,
                Operation::Unlock(MasterPassword::from_string("synthetic master".into()).unwrap()),
            )
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut unlock).await,
            Outcome::Completed(Applied::Unlocked)
        ));
        wait_vault_quiescent(&worker, Status::Unlocked).await;
        assert_eq!(fixture.worker.auth_read_count(), 0);
        assert_eq!(worker.auth_read_count(), 0);
        (restored, worker, store)
    }

    #[tokio::test]
    async fn v6_matching_quiescent_pair_restores_actual_parked_terminal() {
        let mut fixture = Fixture::new(false).await;
        fixture.bind_fixture().await;
        let (_restored, worker, store) = restore_fixture_pair(&fixture).await;
        let saved = store.get_record("fixture").unwrap();
        let source_saved = fixture.store.get_record("fixture").unwrap();
        assert_eq!(saved.id, source_saved.id);
        assert_eq!(
            saved.profile.vault_password_ref.as_deref().copied(),
            Some(fixture.reference)
        );
        assert!(saved.profile.target().is_err());
        let attempt = worker
            .review_saved_password(&store, saved, worker.snapshot().epoch, fixture.reference)
            .unwrap();
        let mut pane = crate::PaneSession::new_parked_saved_vault(attempt);
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |s| s == &crate::PaneStatus::Connected).await;
        assert_eq!(worker.auth_read_count(), 1);
        assert_eq!(fixture.tries.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.others.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 1);
        assert_eq!(*fixture.pty.lock().unwrap(), Some((83, 27)));
        assert!(pane.disconnect());
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Closed(_))).await;
        assert!(!pane.reconnect());
        fixture.closed().await;
        assert_eq!(worker.auth_read_count(), 1);
        assert_eq!(fixture.tries.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.others.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.worker.auth_read_count(), 0);
        worker.request_lock();
        wait_vault_quiescent(&worker, Status::Locked).await;
    }

    #[tokio::test]
    async fn v6_mismatched_quiescent_pair_denies_replaced_revision_without_fallback() {
        let mut fixture = Fixture::new(false).await;
        fixture.bind_fixture().await;
        let old = fixture.reference;
        let catalog_path = fixture._tmp.path().join("profiles.json");
        let catalog = std::fs::read(&catalog_path).unwrap();
        let mut replace = fixture
            .worker
            .submit(
                fixture.worker.snapshot().epoch,
                Operation::Replace {
                    reference: old,
                    label: "replacement".into(),
                    // Same synthetic password: a fallback would succeed and
                    // therefore cannot hide behind incorrect credentials.
                    value: SecretValue::from_string(PASSWORD.into()).unwrap(),
                },
            )
            .ok()
            .unwrap();
        let Outcome::Completed(Applied::Replaced(new)) = receipt(&mut replace).await else {
            panic!("fixture replace")
        };
        assert_eq!(new.id_hex(), old.id_hex());
        assert_eq!(new.revision(), old.revision() + 1);
        assert!(std::fs::read(&catalog_path).unwrap() == catalog);

        let (_restored, worker, store) = restore_fixture_pair(&fixture).await;
        let saved = store.get_record("fixture").unwrap();
        assert_eq!(
            saved.profile.vault_password_ref.as_deref().copied(),
            Some(old)
        );
        assert!(saved.profile.target().is_err());
        let epoch = worker.snapshot().epoch;
        assert!(
            worker
                .review_saved_password(&store, saved, epoch, new)
                .is_err()
        );
        let attempt = worker
            .review_saved_password(&store, saved, epoch, old)
            .unwrap();
        let mut pane = crate::PaneSession::new_parked_saved_vault(attempt);
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Failed(_))).await;
        assert!(!pane.reconnect());
        fixture.closed().await;
        assert_eq!(worker.auth_read_count(), 0);
        fixture.check(0, 0);
        assert_eq!(fixture.shell.load(Ordering::SeqCst), 0);
        assert_eq!(*fixture.pty.lock().unwrap(), None);
        worker.request_lock();
        wait_vault_quiescent(&worker, Status::Locked).await;
    }

    #[tokio::test]
    async fn v6_deleted_recreated_credential_never_falls_back_or_reads_stale() {
        let mut fixture = Fixture::new(false).await;
        fixture.bind_fixture().await;
        let old = fixture.reference;
        let epoch = fixture.worker.snapshot().epoch;
        let mut remove = fixture
            .worker
            .submit(epoch, Operation::Remove(old))
            .ok()
            .unwrap();
        assert!(matches!(
            receipt(&mut remove).await,
            Outcome::Completed(Applied::Removed)
        ));
        let mut insert = fixture
            .worker
            .submit(
                epoch,
                Operation::Insert {
                    kind: SecretKind::SshPassword,
                    label: "fixture".into(),
                    value: SecretValue::from_string(PASSWORD.into()).unwrap(),
                },
            )
            .ok()
            .unwrap();
        let Outcome::Completed(Applied::Inserted(new)) = receipt(&mut insert).await else {
            panic!("recreate")
        };
        assert_ne!(old, new);
        let saved = fixture.store.get_record("fixture").unwrap();
        assert!(saved.profile.target().is_err());
        assert!(
            fixture
                .worker
                .review_saved_password(&fixture.store, saved, epoch, new)
                .is_err()
        );
        let attempt = fixture
            .worker
            .review_saved_password(&fixture.store, saved, epoch, old)
            .unwrap();
        let mut pane = crate::PaneSession::new_parked_saved_vault(attempt);
        assert!(pane.admit_saved_vault(0, Some(terminal_runtime::Viewport::new(83, 27))));
        pane_until(&mut pane, |s| matches!(s, crate::PaneStatus::Failed(_))).await;
        assert!(!pane.reconnect());
        fixture.closed().await;
        fixture.check(0, 0);
    }
}
