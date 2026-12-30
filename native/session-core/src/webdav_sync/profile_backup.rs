//! Typed encrypted native profile metadata publication. Private wrappers around
//! the exact immutable-object/CAS sync state machine. The opaque namespace and
//! raw bytes API cannot be used to construct these plans.
use super::{
    Domain, Manifest, Observation, Problem, PublishCredentials, PublishOutcome, PublishPlan,
    ScopedCredential, SyncScope,
};
use crate::{
    profiles::portable::encrypted::{SealedPortableMetadata, UntrustedPortableEnvelope},
    webdav::{BasicCredential, Operation, StrongEtag, WebDavEndpoint},
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

pub mod worker;

/// User-reviewed account, endpoint, collection in the independent encrypted
/// profile backup namespace. Never exposes its internal opaque API scope.
#[derive(Clone)]
pub struct BackupScope(SyncScope);
impl BackupScope {
    pub fn anonymous(endpoint: WebDavEndpoint, collection: &str) -> Result<Self, Problem> {
        SyncScope::new_for(Domain::EncryptedProfileBackup, endpoint, collection, None).map(Self)
    }
    pub fn basic(
        endpoint: WebDavEndpoint,
        collection: &str,
        username: String,
    ) -> Result<Self, Problem> {
        SyncScope::basic_for(
            Domain::EncryptedProfileBackup,
            endpoint,
            collection,
            username,
        )
        .map(Self)
    }
    pub fn authorize(
        &self,
        credential: Option<BasicCredential>,
    ) -> Result<BackupCredential, Problem> {
        self.0.authorize(credential).map(BackupCredential)
    }
    pub fn endpoint(&self) -> &str {
        self.0.endpoint()
    }
    pub fn collection(&self) -> &str {
        self.0.collection()
    }
    /// Exact reviewed GET destination, computed without a socket.
    pub fn manifest_target(&self) -> Result<String, Problem> {
        Ok(self
            .0
            .manifest_request(Operation::Get {
                max_bytes: super::MANIFEST_LIMIT,
            })?
            .target()
            .to_owned())
    }
}
/// One request, exact scope owner. No Clone/Debug or plaintext credential getter.
pub struct BackupCredential(ScopedCredential);
pub struct BackupObservation(Observation);
impl BackupObservation {
    pub fn manifest(&self) -> Option<&Manifest> {
        self.0.manifest()
    }
    pub fn etag(&self) -> Option<&StrongEtag> {
        self.0.etag()
    }
    pub fn is_missing(&self) -> bool {
        self.0.is_missing()
    }
    /// Immutable GET target derived solely from this validated manifest.
    pub fn download_target(&self) -> Result<Option<String>, Problem> {
        self.manifest()
            .map(|m| {
                self.0
                    .scope
                    .object_request(
                        &m.snapshot_id(),
                        Operation::Get {
                            max_bytes: m.bytes(),
                        },
                    )
                    .map(|request| request.target().to_owned())
            })
            .transpose()
    }
}
/// This request observes *only* the encrypted backup namespace. Missing and
/// strong ETag observations carry the same exact scope binding as opaque sync.
pub async fn observe(
    scope: &BackupScope,
    auth: BackupCredential,
    cancel: &CancellationToken,
) -> Result<BackupObservation, Problem> {
    super::observe(&scope.0, auth.0, cancel)
        .await
        .map(BackupObservation)
}

/// Full bounded object SHA/size validation precedes a structural envelope
/// check. Structurally valid ciphertext is not authenticated until the user's
/// independent backup password unlocks it. No plaintext, secret or local
/// profile mutation is performed by this transport.
pub async fn download(
    observed: BackupObservation,
    auth: BackupCredential,
    cancel: &CancellationToken,
) -> Result<UntrustedPortableEnvelope, Problem> {
    let snapshot = super::download(observed.0, auth.0, cancel).await?;
    UntrustedPortableEnvelope::from_untrusted_bytes(snapshot.bytes())
        .map_err(|_| Problem::InvalidEncryptedEnvelope)
}

/// A user-reviewed, one-shot publish plan accepts only ciphertext freshly
/// sealed by the portable DTO encryption module, not arbitrary bytes or
/// downloaded envelopes (even structurally valid ones).
///
/// Raw/opaque payloads cannot be offered to this constructor:
/// ```compile_fail
/// use session_core::webdav_sync::{NonSecretPayload, profile_backup::{BackupObservation, BackupPublishPlan}};
/// fn invalid(observed: BackupObservation, raw: NonSecretPayload) {
///     let _ = BackupPublishPlan::prepare(observed, raw);
/// }
/// ```
/// Downloaded envelopes cannot be republished by this API:
/// ```compile_fail
/// use session_core::{profiles::portable::encrypted::UntrustedPortableEnvelope, webdav_sync::profile_backup::{BackupObservation, BackupPublishPlan}};
/// fn invalid(observed: BackupObservation, downloaded: UntrustedPortableEnvelope) {
///     let _ = BackupPublishPlan::prepare(observed, downloaded);
/// }
/// ```
pub struct BackupPublishPlan(PublishPlan);
impl BackupPublishPlan {
    pub fn prepare(
        observation: BackupObservation,
        payload: SealedPortableMetadata,
    ) -> Result<Self, Problem> {
        if observation.0.scope.0.domain != Domain::EncryptedProfileBackup {
            return Err(Problem::InvalidScope);
        }
        // The sealed bytes are bounded by the encryption API. Copy only the
        // ciphertext, not plaintext or password; the common engine owns it.
        let mut bytes = Zeroizing::new(Vec::new());
        bytes
            .try_reserve_exact(payload.as_bytes().len())
            .map_err(|_| Problem::Limit)?;
        bytes.extend_from_slice(payload.as_bytes());
        PublishPlan::prepare_bytes(observation.0, bytes).map(Self)
    }
    pub fn manifest(&self) -> &Manifest {
        self.0.manifest()
    }
    pub fn prior_etag(&self) -> Option<&StrongEtag> {
        self.0.prior_etag()
    }
    pub fn object_target(&self) -> &str {
        self.0.object_target()
    }
    pub fn manifest_target(&self) -> &str {
        self.0.manifest_target()
    }
}
pub struct BackupPublishCredentials {
    pub create_object: BackupCredential,
    pub read_object: BackupCredential,
    pub commit_manifest: BackupCredential,
}
/// Shared create-only object/readback/conditioned manifest transaction. Every
/// auth is checked against the exact reviewed scope before the first socket;
/// no blind retry, delete, or fallback into the opaque namespace.
pub async fn publish(
    plan: BackupPublishPlan,
    auth: BackupPublishCredentials,
    cancel: &CancellationToken,
) -> PublishOutcome {
    super::publish(
        plan.0,
        PublishCredentials {
            create_object: auth.create_object.0,
            read_object: auth.read_object.0,
            commit_manifest: auth.commit_manifest.0,
        },
        cancel,
    )
    .await
}
