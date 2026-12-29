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
    mut permit: PasswordPermit,
    mut hooks: Hooks,
) -> VaultPasswordOutcome {
    use VaultPasswordOutcome::*;
    if review.reference() != permit.reference() {
        return InvalidReference;
    }
    if !permit.current() {
        return CancelledBeforeAuth;
    }
    let target = match review.guarded_target() {
        Ok((target, _guard)) => target,
        Err(_) => return ProfileChanged,
    };
    let token = permit.revoked();
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected: target.host_key,
        rejected: rejected.clone(),
        remote_forward: None,
    };
    let config = Arc::new(client::Config {
        nodelay: true,
        ..Default::default()
    });
    let result = tokio::select! {
        biased;
        _ = token.cancelled() => return CancelledBeforeAuth,
        result = timeout(CONNECT_LIMIT, client::connect(config, target.address.as_str(), pin)) => result,
    };
    let mut connection = match result {
        Ok(Ok(connection)) => connection,
        _ => {
            return rejected
                .lock()
                .ok()
                .and_then(|p| *p)
                .map_or(HandshakeFailed, PinMismatch);
        }
    };
    let outcome = async {
        hooks.before_read();
        if !permit.current() {
            return CancelledBeforeAuth;
        }
        // Hold fresh exact profile CAS for the authentication attempt. No
        // cooperating writer can substitute endpoint, pin, user, or route.
        let (fresh, _profile_guard) = match review.guarded_target() {
            Ok(pair) => pair,
            Err(_) => return ProfileChanged,
        };
        // The only read path is reached after the trusted host pin passed.
        let material = tokio::select! {
            biased;
            _ = token.cancelled() => return CancelledBeforeAuth,
            result = timeout(AUTH_LIMIT, permit.after_pin()) => match result {
                Ok(Ok(material)) => material,
                _ if !permit.current() => return CancelledBeforeAuth,
                _ => return InvalidReference,
            },
        };
        hooks.before_poll();
        let crate::vault_worker::AuthMaterial {
            password,
            _guard: _vault_writer_guard,
        } = material;
        // Delay conversion into russh's non-zeroizing String until the first
        // admitted poll. Before that, dropping this future zeroizes password.
        let mut future = Box::pin(async {
            connection
                .authenticate_password(fresh.user, password.into_protocol_secret())
                .await
        });
        let mut polled = false;
        let result = timeout(AUTH_LIMIT, async {
            tokio::select! {
                biased;
                _ = token.cancelled() => None,
                r = poll_fn(|cx| {
                    let result = permit.while_current(|| {polled = true; future.as_mut().poll(cx)});
                    if polled { hooks.after_poll(); }
                    match result {
                        Some(poll) => poll.map(Some),
                        None => Poll::Ready(None),
                    }
                }) => r,
            }
        })
        .await;
        drop(future);
        // Even a raced successful reply is not published as a current result.
        if !permit.current() || !matches!(result, Ok(Some(Ok(_)))) {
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
    // Even lock after first poll only stops subsequent work; a queued request
    // may already be on the wire. No PTY/SFTP/retry is started in any outcome.
    let _ = timeout(
        CLOSE_LIMIT,
        connection.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    if matches!(outcome, Authenticated | Rejected) && !permit.current() {
        AuthPossiblySubmitted
    } else {
        outcome
    }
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
        MethodKind, MethodSet,
        keys::{Algorithm, HashAlg, PrivateKey},
        server::{self, Auth},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{net::TcpListener, task::JoinHandle};
    const PASSWORD: &str = "  synthetic vault password 雪  ";

    struct Peer {
        tries: Arc<AtomicUsize>,
        others: Arc<AtomicUsize>,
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
    }
    struct Fixture {
        _tmp: tempfile::TempDir,
        worker: Arc<VaultWorker>,
        store: ProfileStore,
        reference: SecretRef,
        tries: Arc<AtomicUsize>,
        others: Arc<AtomicUsize>,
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
                    initial_dir: None,
                })
                .unwrap();
            let tries = Arc::new(AtomicUsize::new(0));
            let others = Arc::new(AtomicUsize::new(0));
            let peer = Peer {
                tries: tries.clone(),
                others: others.clone(),
            };
            let cfg = Arc::new(server::Config {
                keys: vec![key],
                methods: MethodSet::from(&[MethodKind::Password][..]),
                auth_rejection_time: Duration::ZERO,
                ..Default::default()
            });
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
                server,
            }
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
}
