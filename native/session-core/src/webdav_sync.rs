//! 原生独立 WebDAV 快照协议：先建立不可变对象、读回校验，再条件发布 manifest。
//! 原 opaque API 保留非秘密业务字节；独立 profile_backup namespace 仅允许已加密
//! portable DTO。共享条件发布事务，不接入 Tauri、ProfileStore、Vault、密钥或自动同步。
use crate::webdav::{
    BasicCredential, EntityTag, Operation, Outcome, PreparedRequest, PutCondition, PutType,
    StrongEtag, WebDavEndpoint, WebDavResponse, send_reviewed,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, sync::Arc};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const FORMAT: &str = "nexaterm-native-sync";
const FORMAT_VERSION: u16 = 1;
const PAYLOAD_KIND: &str = "opaque-nonsecret";
const PAYLOAD_VERSION: u16 = 1;
const BACKUP_FORMAT_VERSION: u16 = 1;
const BACKUP_PAYLOAD_VERSION: u16 = 1;
const MANIFEST_LIMIT: usize = 16 * 1024;
pub const SNAPSHOT_LIMIT: usize = 4 * 1024 * 1024;

pub mod profile_backup;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Domain {
    #[default]
    Opaque,
    EncryptedProfileBackup,
}
impl Domain {
    const fn format(self) -> &'static str {
        match self {
            Self::Opaque => FORMAT,
            Self::EncryptedProfileBackup => "nexaterm-native-profile-backup",
        }
    }
    const fn payload_kind(self) -> &'static str {
        match self {
            Self::Opaque => PAYLOAD_KIND,
            Self::EncryptedProfileBackup => "encrypted-portable-metadata",
        }
    }
    const fn protocol_version(self) -> u16 {
        match self {
            Self::Opaque => FORMAT_VERSION,
            Self::EncryptedProfileBackup => BACKUP_FORMAT_VERSION,
        }
    }
    const fn payload_version(self) -> u16 {
        match self {
            Self::Opaque => PAYLOAD_VERSION,
            Self::EncryptedProfileBackup => BACKUP_PAYLOAD_VERSION,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    InvalidScope,
    CredentialOwner,
    Limit,
    InvalidManifest,
    UnsupportedManifest,
    InvalidEncryptedEnvelope,
    ManifestMissing,
    StrongEtagRequired,
    SizeMismatch,
    HashMismatch,
    MissingBody,
    Conflict,
    HttpStatus(u16),
    UnexpectedReceipt(u16),
    CancelledBeforeDispatch,
    CancelledPotentiallySent,
    TimedOutPotentiallySent,
    TransportFailurePotentiallySent,
    TlsSetupFailed,
    InvalidRequest,
    ResponseTooLarge(u16),
    InvalidResponse(u16),
}
impl Problem {
    fn definitely_before_dispatch(self) -> bool {
        matches!(
            self,
            Self::CancelledBeforeDispatch
                | Self::TlsSetupFailed
                | Self::InvalidRequest
                | Self::CredentialOwner
        )
    }
}

/// Scope 独立于 Tauri：用户先明确指定服务、collection 和认证账号。
/// 这里仅暂存账号名（不持有密码）；每一步必须另提供本次的一次性认证。
#[derive(Clone)]
pub struct SyncScope(Arc<Scope>);
struct Scope {
    domain: Domain,
    endpoint: WebDavEndpoint,
    collection: String,
    username: Option<Zeroizing<String>>,
}
impl SyncScope {
    pub fn anonymous(endpoint: WebDavEndpoint, collection: &str) -> Result<Self, Problem> {
        Self::new_for(Domain::Opaque, endpoint, collection, None)
    }
    pub fn basic(
        endpoint: WebDavEndpoint,
        collection: &str,
        username: String,
    ) -> Result<Self, Problem> {
        Self::basic_for(Domain::Opaque, endpoint, collection, username)
    }
    fn basic_for(
        domain: Domain,
        endpoint: WebDavEndpoint,
        collection: &str,
        username: String,
    ) -> Result<Self, Problem> {
        let username = Zeroizing::new(username);
        if !BasicCredential::valid_username(&username) {
            return Err(Problem::CredentialOwner);
        }
        Self::new_for(domain, endpoint, collection, Some(username))
    }
    fn new_for(
        domain: Domain,
        endpoint: WebDavEndpoint,
        collection: &str,
        username: Option<Zeroizing<String>>,
    ) -> Result<Self, Problem> {
        if collection.is_empty()
            || collection.len() > 64
            || !collection
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err(Problem::InvalidScope);
        }
        let scope = Self(Arc::new(Scope {
            domain,
            endpoint,
            collection: collection.to_owned(),
            username,
        }));
        // 初始化时确认两个路径都在传输层预算内；避免完成对象写入后才发现 manifest 路径无效。
        scope.manifest_request(Operation::Get {
            max_bytes: MANIFEST_LIMIT,
        })?;
        scope.object_request(&SnapshotId([0; 16]), Operation::Get { max_bytes: 1 })?;
        Ok(scope)
    }
    pub fn authorize(
        &self,
        credential: Option<BasicCredential>,
    ) -> Result<ScopedCredential, Problem> {
        let valid = match (&self.0.username, &credential) {
            (None, None) => true,
            (Some(username), Some(c)) => c.matches_username(username),
            _ => false,
        };
        if !valid {
            return Err(Problem::CredentialOwner);
        }
        Ok(ScopedCredential {
            scope: self.clone(),
            credential,
        })
    }
    fn owns(&self, credential: &ScopedCredential) -> bool {
        Arc::ptr_eq(&self.0, &credential.scope.0)
    }
    fn root(&self) -> Vec<String> {
        vec![
            self.0.domain.format().into(),
            format!("v{}", self.0.domain.protocol_version()),
            self.0.collection.clone(),
        ]
    }
    fn manifest_request(&self, op: Operation) -> Result<PreparedRequest, Problem> {
        let mut path = self.root();
        path.push("manifest.json".into());
        self.0
            .endpoint
            .prepare(&path, op)
            .map_err(|_| Problem::InvalidScope)
    }
    fn object_request(&self, id: &SnapshotId, op: Operation) -> Result<PreparedRequest, Problem> {
        let mut path = self.root();
        path.push("objects".into());
        path.push(format!("{}.blob", id.hex()));
        self.0
            .endpoint
            .prepare(&path, op)
            .map_err(|_| Problem::InvalidScope)
    }
    pub fn endpoint(&self) -> &str {
        self.0.endpoint.canonical()
    }
    pub fn collection(&self) -> &str {
        &self.0.collection
    }
}
/// 与创建它的准确 scope/认证账号绑定，只能消费一次；不能 clone/Debug。
pub struct ScopedCredential {
    scope: SyncScope,
    credential: Option<BasicCredential>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct SnapshotId([u8; 16]);
impl SnapshotId {
    fn random() -> Self {
        Self(rand::random::<[u8; 16]>())
    }
    fn parse(value: &str) -> Result<Self, Problem> {
        decode_hex(value).map(Self)
    }
    pub fn hex(&self) -> String {
        hex(&self.0)
    }
}
impl fmt::Debug for SnapshotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn decode_hex<const N: usize>(value: &str) -> Result<[u8; N], Problem> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    if value.len() != N * 2 {
        return Err(Problem::InvalidManifest);
    }
    let mut result = [0u8; N];
    for (i, pair) in value.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        result[i] = nibble(pair[0]).ok_or(Problem::InvalidManifest)? * 16
            + nibble(pair[1]).ok_or(Problem::InvalidManifest)?;
    }
    Ok(result)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireManifest {
    format: String,
    protocol_version: u16,
    snapshot_id: String,
    payload: WirePayload,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePayload {
    kind: String,
    version: u16,
    bytes: u64,
    sha256: String,
}

/// 已严格校验的 manifest 元数据；对象路径完全由受限 snapshot_id 派生。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    domain: Domain,
    snapshot_id: SnapshotId,
    bytes: usize,
    sha256: [u8; 32],
}
impl Manifest {
    #[cfg(test)]
    fn create(id: SnapshotId, bytes: &[u8]) -> Result<Self, Problem> {
        Self::create_for(Domain::Opaque, id, bytes)
    }
    fn create_for(domain: Domain, id: SnapshotId, bytes: &[u8]) -> Result<Self, Problem> {
        if !(1..=SNAPSHOT_LIMIT).contains(&bytes.len()) {
            return Err(Problem::Limit);
        }
        Ok(Self {
            domain,
            snapshot_id: id,
            bytes: bytes.len(),
            sha256: Sha256::digest(bytes).into(),
        })
    }
    #[cfg(test)]
    fn parse(bytes: &[u8]) -> Result<Self, Problem> {
        Self::parse_for(Domain::Opaque, bytes)
    }
    fn parse_for(domain: Domain, bytes: &[u8]) -> Result<Self, Problem> {
        if bytes.is_empty() || bytes.len() > MANIFEST_LIMIT {
            return Err(Problem::Limit);
        }
        let wire: WireManifest =
            serde_json::from_slice(bytes).map_err(|_| Problem::InvalidManifest)?;
        if wire.format != domain.format()
            || wire.protocol_version != domain.protocol_version()
            || wire.payload.kind != domain.payload_kind()
            || wire.payload.version != domain.payload_version()
        {
            return Err(Problem::UnsupportedManifest);
        }
        let len = usize::try_from(wire.payload.bytes).map_err(|_| Problem::Limit)?;
        if !(1..=SNAPSHOT_LIMIT).contains(&len) {
            return Err(Problem::Limit);
        }
        Ok(Self {
            domain,
            snapshot_id: SnapshotId::parse(&wire.snapshot_id)?,
            bytes: len,
            sha256: decode_hex(&wire.payload.sha256)?,
        })
    }
    fn wire(&self) -> Result<Vec<u8>, Problem> {
        let wire = WireManifest {
            format: self.domain.format().into(),
            protocol_version: self.domain.protocol_version(),
            snapshot_id: self.snapshot_id.hex(),
            payload: WirePayload {
                kind: self.domain.payload_kind().into(),
                version: self.domain.payload_version(),
                bytes: self.bytes as u64,
                sha256: hex(&self.sha256),
            },
        };
        let bytes = serde_json::to_vec(&wire).map_err(|_| Problem::InvalidManifest)?;
        if bytes.len() > MANIFEST_LIMIT {
            return Err(Problem::Limit);
        }
        Ok(bytes)
    }
    pub fn snapshot_id(&self) -> SnapshotId {
        self.snapshot_id
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn sha256_hex(&self) -> String {
        hex(&self.sha256)
    }
    fn validate_bytes(&self, bytes: &[u8]) -> Result<(), Problem> {
        if bytes.len() != self.bytes {
            return Err(Problem::SizeMismatch);
        }
        if self.sha256 != <[u8; 32]>::from(Sha256::digest(bytes)) {
            return Err(Problem::HashMismatch);
        }
        Ok(())
    }
}

/// 调用者应明确确认这只是无秘密 opaque 内容；不接受空快照，亦不提供数据采集接口。
/// 传输层无法判断字节中是否藏有秘密，真实配置或凭据绝不能传入此接口。
pub struct NonSecretPayload(Zeroizing<Vec<u8>>);
impl NonSecretPayload {
    pub fn reviewed(bytes: Vec<u8>) -> Result<Self, Problem> {
        let bytes = Zeroizing::new(bytes);
        if !(1..=SNAPSHOT_LIMIT).contains(&bytes.len()) {
            return Err(Problem::Limit);
        }
        Ok(Self(bytes))
    }
}

/// 同一 scope 的明确 manifest GET 结果；只可从有效 HTTP 响应产生。
/// 缺失状态必须来自 404；已存在状态必须有强 ETag 及已校验 manifest。
pub struct Observation {
    scope: SyncScope,
    state: Observed,
}
enum Observed {
    Missing,
    Present {
        manifest: Manifest,
        etag: StrongEtag,
    },
}
impl Observation {
    pub fn manifest(&self) -> Option<&Manifest> {
        match &self.state {
            Observed::Missing => None,
            Observed::Present { manifest, .. } => Some(manifest),
        }
    }
    pub fn etag(&self) -> Option<&StrongEtag> {
        match &self.state {
            Observed::Missing => None,
            Observed::Present { etag, .. } => Some(etag),
        }
    }
    pub fn is_missing(&self) -> bool {
        matches!(self.state, Observed::Missing)
    }
}
fn response(outcome: Outcome) -> Result<WebDavResponse, Problem> {
    match outcome {
        Outcome::Response(r) => Ok(r),
        Outcome::CancelledBeforeDispatch => Err(Problem::CancelledBeforeDispatch),
        Outcome::CancelledPotentiallySent => Err(Problem::CancelledPotentiallySent),
        Outcome::TimedOutPotentiallySent => Err(Problem::TimedOutPotentiallySent),
        Outcome::TransportFailurePotentiallySent => Err(Problem::TransportFailurePotentiallySent),
        Outcome::TlsSetupFailed => Err(Problem::TlsSetupFailed),
        Outcome::InvalidRequest => Err(Problem::InvalidRequest),
        Outcome::ResponseTooLarge(code) => Err(Problem::ResponseTooLarge(code)),
        Outcome::InvalidResponse(code) => Err(Problem::InvalidResponse(code)),
    }
}
pub async fn observe(
    scope: &SyncScope,
    auth: ScopedCredential,
    cancel: &CancellationToken,
) -> Result<Observation, Problem> {
    if !scope.owns(&auth) {
        return Err(Problem::CredentialOwner);
    }
    let request = scope.manifest_request(Operation::Get {
        max_bytes: MANIFEST_LIMIT,
    })?;
    let response = response(send_reviewed(request, auth.credential, cancel).await)?;
    let state = match response.status {
        404 => Observed::Missing,
        200 => {
            let manifest =
                Manifest::parse_for(scope.0.domain, response.body().ok_or(Problem::MissingBody)?)?;
            let EntityTag::Strong(etag) = response.etag else {
                return Err(Problem::StrongEtagRequired);
            };
            Observed::Present { manifest, etag }
        }
        code => return Err(Problem::HttpStatus(code)),
    };
    Ok(Observation {
        scope: scope.clone(),
        state,
    })
}

/// 返回与已观察 manifest 完全匹配的 opaque 快照。不存在任何自动本地应用路径。
/// 即使远端 manifest 随后被合规作者推进，返回的仍是本次已审阅的历史快照。
pub struct VerifiedSnapshot {
    manifest: Manifest,
    bytes: Zeroizing<Vec<u8>>,
}
impl VerifiedSnapshot {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn bytes(&self) -> &[u8] {
        self.bytes.as_slice()
    }
    pub fn into_parts(self) -> (Manifest, Zeroizing<Vec<u8>>) {
        (self.manifest, self.bytes)
    }
}
async fn verified_object(
    manifest: &Manifest,
    request: PreparedRequest,
    auth: ScopedCredential,
    cancel: &CancellationToken,
) -> Result<Zeroizing<Vec<u8>>, Problem> {
    let response = response(send_reviewed(request, auth.credential, cancel).await)?;
    if response.status != 200 {
        return Err(Problem::HttpStatus(response.status));
    }
    let bytes = response.into_body().ok_or(Problem::MissingBody)?;
    manifest.validate_bytes(&bytes)?;
    Ok(bytes)
}
pub async fn download(
    observed: Observation,
    auth: ScopedCredential,
    cancel: &CancellationToken,
) -> Result<VerifiedSnapshot, Problem> {
    if !observed.scope.owns(&auth) {
        return Err(Problem::CredentialOwner);
    }
    let Observed::Present { manifest, .. } = observed.state else {
        return Err(Problem::ManifestMissing);
    };
    if manifest.domain != observed.scope.0.domain {
        return Err(Problem::InvalidScope);
    }
    let request = observed.scope.object_request(
        &manifest.snapshot_id,
        Operation::Get {
            max_bytes: manifest.bytes,
        },
    )?;
    let bytes = verified_object(&manifest, request, auth, cancel).await?;
    Ok(VerifiedSnapshot { manifest, bytes })
}

/// 一次明确发布审阅计划。持有准确的目标、对象字节、GET 校验和最终条件提交；
/// 不允许调用者传入任意 If-Match 值，必须来自同 scope 的有效观察。
pub struct PublishPlan {
    scope: SyncScope,
    manifest: Manifest,
    prior: Option<StrongEtag>,
    create_object: PreparedRequest,
    read_object: PreparedRequest,
    commit: PreparedRequest,
}
impl PublishPlan {
    pub fn prepare(observation: Observation, payload: NonSecretPayload) -> Result<Self, Problem> {
        if observation.scope.0.domain != Domain::Opaque {
            return Err(Problem::InvalidScope);
        }
        Self::prepare_bytes(observation, payload.0)
    }
    // Only typed public adapters can reach this private shared state machine.
    fn prepare_bytes(
        observation: Observation,
        mut bytes: Zeroizing<Vec<u8>>,
    ) -> Result<Self, Problem> {
        let Observation { scope, state } = observation;
        let manifest = Manifest::create_for(scope.0.domain, SnapshotId::random(), &bytes)?;
        let prior = match state {
            Observed::Missing => None,
            Observed::Present {
                manifest: old,
                etag,
            } => {
                if old.domain != manifest.domain {
                    return Err(Problem::InvalidScope);
                }
                if old.snapshot_id == manifest.snapshot_id {
                    return Err(Problem::Conflict);
                }
                Some(etag)
            }
        };
        let condition = prior.as_ref().map_or(PutCondition::CreateOnly, |tag| {
            PutCondition::Match(tag.clone())
        });
        // 任何准备期路径、条件、格式或长度失败都必须在第一条网络请求之前发生。
        let create_object = scope.object_request(
            &manifest.snapshot_id,
            Operation::Put {
                bytes: std::mem::take(&mut *bytes),
                condition: PutCondition::CreateOnly,
                content_type: PutType::OctetStream,
            },
        )?;
        let read_object = scope.object_request(
            &manifest.snapshot_id,
            Operation::Get {
                max_bytes: manifest.bytes,
            },
        )?;
        let commit = scope.manifest_request(Operation::Put {
            bytes: manifest.wire()?,
            condition,
            content_type: PutType::Json,
        })?;
        Ok(Self {
            scope,
            manifest,
            prior,
            create_object,
            read_object,
            commit,
        })
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn prior_etag(&self) -> Option<&StrongEtag> {
        self.prior.as_ref()
    }
    pub fn object_target(&self) -> &str {
        self.create_object.target()
    }
    pub fn manifest_target(&self) -> &str {
        self.commit.target()
    }
}
/// 一次发布的每个网络步骤都要有准确 scope 的独立认证输入。
/// 不会用前一步的认证复制、重试或静默匿名回退。
pub struct PublishCredentials {
    pub create_object: ScopedCredential,
    pub read_object: ScopedCredential,
    pub commit_manifest: ScopedCredential,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublishStage {
    Admission,
    CreateObject,
    VerifyObject,
    CommitManifest,
}
/// 历史事实：不以当前文件一定存在为前提，外部服务可能在稍后修改它。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectState {
    NotAttempted,
    ConditionRejected,
    MayHaveChanged,
    CreatedReported,
    Verified,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestState {
    NotAttempted,
    ConditionRejected,
    MayHaveChanged,
}
#[derive(Debug, Eq, PartialEq)]
pub struct PublishStopped {
    pub snapshot_id: SnapshotId,
    pub stage: PublishStage,
    pub object: ObjectState,
    pub manifest: ManifestState,
    pub problem: Problem,
}
#[derive(Debug)]
pub struct PublishedReceipt {
    pub manifest: Manifest,
    pub status: u16,
    /// 服务器此次返回的标签只作收据，下次发布须重新 observe，不直接重用。
    pub response_etag: EntityTag,
}
#[derive(Debug)]
pub enum PublishOutcome {
    ServerAccepted(PublishedReceipt),
    Stopped(PublishStopped),
}

/// 事务边界：create-only 对象 → 完整读回哈希/长度验证 → 最后条件提交 manifest。
/// 不会改写原 manifest 所指对象，也不会删除任何失败残留；收到失败或断线不重试。
pub async fn publish(
    plan: PublishPlan,
    auth: PublishCredentials,
    cancel: &CancellationToken,
) -> PublishOutcome {
    let PublishPlan {
        scope,
        manifest,
        prior,
        create_object,
        read_object,
        commit,
    } = plan;
    let id = manifest.snapshot_id;
    let stop = |stage, object, manifest_state, problem| {
        PublishOutcome::Stopped(PublishStopped {
            snapshot_id: id,
            stage,
            object,
            manifest: manifest_state,
            problem,
        })
    };
    // 在任一网络动作前核对三个独立认证都属于准确的已审阅 scope。
    if !scope.owns(&auth.create_object)
        || !scope.owns(&auth.read_object)
        || !scope.owns(&auth.commit_manifest)
    {
        return stop(
            PublishStage::Admission,
            ObjectState::NotAttempted,
            ManifestState::NotAttempted,
            Problem::CredentialOwner,
        );
    }
    let result =
        response(send_reviewed(create_object, auth.create_object.credential, cancel).await);
    match result {
        Ok(r) if r.status == 201 => (),
        Ok(r) if r.status == 412 => {
            return stop(
                PublishStage::CreateObject,
                ObjectState::ConditionRejected,
                ManifestState::NotAttempted,
                Problem::Conflict,
            );
        }
        Ok(r) => {
            return stop(
                PublishStage::CreateObject,
                ObjectState::MayHaveChanged,
                ManifestState::NotAttempted,
                receipt_problem(r.status),
            );
        }
        Err(problem) => {
            return stop(
                PublishStage::CreateObject,
                if problem.definitely_before_dispatch() {
                    ObjectState::NotAttempted
                } else {
                    ObjectState::MayHaveChanged
                },
                ManifestState::NotAttempted,
                problem,
            );
        }
    }
    if let Err(problem) = verified_object(&manifest, read_object, auth.read_object, cancel).await {
        return stop(
            PublishStage::VerifyObject,
            ObjectState::CreatedReported,
            ManifestState::NotAttempted,
            problem,
        );
    }
    let result = response(send_reviewed(commit, auth.commit_manifest.credential, cancel).await);
    match result {
        Ok(r)
            if (prior.is_none() && r.status == 201)
                || (prior.is_some() && matches!(r.status, 200 | 204)) =>
        {
            PublishOutcome::ServerAccepted(PublishedReceipt {
                manifest,
                status: r.status,
                response_etag: r.etag,
            })
        }
        Ok(r) if r.status == 412 => stop(
            PublishStage::CommitManifest,
            ObjectState::Verified,
            ManifestState::ConditionRejected,
            Problem::Conflict,
        ),
        Ok(r) => stop(
            PublishStage::CommitManifest,
            ObjectState::Verified,
            ManifestState::MayHaveChanged,
            receipt_problem(r.status),
        ),
        Err(problem) => stop(
            PublishStage::CommitManifest,
            ObjectState::Verified,
            if problem.definitely_before_dispatch() {
                ManifestState::NotAttempted
            } else {
                ManifestState::MayHaveChanged
            },
            problem,
        ),
    }
}
fn receipt_problem(status: u16) -> Problem {
    if (200..300).contains(&status) {
        Problem::UnexpectedReceipt(status)
    } else {
        Problem::HttpStatus(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, sync::Mutex, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::{JoinHandle, JoinSet},
    };

    const PREFIX: &str = "/dav/nexaterm-native-sync/v1/fixture/";
    const MANIFEST: &str = "/dav/nexaterm-native-sync/v1/fixture/manifest.json";
    const OLD_TAG: &str = "\"old-tag\"";
    const OLD_DATA: &[u8] = b"known old opaque fixture bytes";
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Call {
        method: String,
        path: String,
        if_none: Option<String>,
        if_match: Option<String>,
    }
    struct Request {
        call: Call,
        body: Vec<u8>,
        authorization: Option<String>,
    }
    async fn read_request(stream: &mut TcpStream) -> Request {
        let mut bytes = Vec::new();
        let end = loop {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buf[..count]);
            if let Some(at) = bytes.windows(4).position(|p| p == b"\r\n\r\n") {
                break at + 4;
            }
            assert!(bytes.len() < 32768);
        };
        let header = std::str::from_utf8(&bytes[..end]).unwrap();
        let field = |expected: &str| {
            header.lines().find_map(|line| {
                line.split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case(expected))
                    .map(|(_, v)| v.trim().to_owned())
            })
        };
        let first: Vec<_> = header.lines().next().unwrap().split_whitespace().collect();
        assert_eq!(first.len(), 3);
        assert_eq!(first[2], "HTTP/1.1");
        let call = Call {
            method: first[0].to_owned(),
            path: first[1].to_owned(),
            if_none: field("if-none-match"),
            if_match: field("if-match"),
        };
        let auth = field("authorization");
        let length = field("content-length").map_or(0, |v| v.parse::<usize>().unwrap());
        assert!(length <= SNAPSHOT_LIMIT);
        while bytes.len() < end + length {
            let mut buf = [0u8; 1024];
            let count = stream.read(&mut buf).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buf[..count]);
        }
        assert_eq!(bytes.len(), end + length);
        Request {
            call,
            body: bytes[end..].to_vec(),
            authorization: auth,
        }
    }
    #[derive(Clone, Copy, Debug)]
    enum Fault {
        CorruptReadback,
        ShortReadback,
        DropCreateReply,
        DropCommitReply,
        RejectCommit,
        UnexpectedCreateReceipt,
    }
    #[derive(Default)]
    struct State {
        domain: Domain,
        objects: BTreeMap<String, Vec<u8>>,
        manifest: Option<(Vec<u8>, String)>,
        calls: Vec<Call>,
        revision: u32,
        fault: Option<Fault>,
        basic: bool,
    }
    impl State {
        fn seed_old(&mut self) -> Manifest {
            self.seed_snapshot(OLD_DATA)
        }
        fn seed_snapshot(&mut self, data: &[u8]) -> Manifest {
            let old = Manifest::create_for(self.domain, SnapshotId([1; 16]), data).unwrap();
            self.objects.insert(old.snapshot_id.hex(), data.to_vec());
            self.manifest = Some((old.wire().unwrap(), OLD_TAG.into()));
            old
        }
        fn current(&self) -> Option<Manifest> {
            self.manifest
                .as_ref()
                .map(|(bytes, _)| Manifest::parse_for(self.domain, bytes).unwrap())
        }
        fn old_valid(&self, old: &Manifest) -> bool {
            self.current().as_ref() == Some(old)
                && self
                    .objects
                    .get(&old.snapshot_id.hex())
                    .is_some_and(|v| old.validate_bytes(v).is_ok())
        }
        fn handle(&mut self, request: Request) -> Option<Reply> {
            if self.basic {
                assert_eq!(
                    request.authorization.as_deref(),
                    Some("Basic Zml4dHVyZS11c2VyOmZpeHR1cmUtcGFzc3dvcmQ=")
                );
            } else {
                assert!(request.authorization.is_none());
            }
            self.calls.push(request.call.clone());
            let call = &request.call;
            let prefix = format!(
                "/dav/{}/v{}/fixture/",
                self.domain.format(),
                self.domain.protocol_version()
            );
            if call.path == format!("{prefix}manifest.json") {
                match call.method.as_str() {
                    "GET" => {
                        assert!(call.if_none.is_none() && call.if_match.is_none());
                        return Some(match &self.manifest {
                            Some((body, tag)) => {
                                Reply::new("200 OK", body.clone(), Some(tag.clone()))
                            }
                            None => Reply::new("404 Not Found", vec![], None),
                        });
                    }
                    "PUT" => {
                        let allowed = match &self.manifest {
                            None => call.if_none.as_deref() == Some("*") && call.if_match.is_none(),
                            Some((_, tag)) => {
                                call.if_match.as_deref() == Some(tag) && call.if_none.is_none()
                            }
                        };
                        if !allowed || matches!(self.fault, Some(Fault::RejectCommit)) {
                            return Some(Reply::new("412 Precondition Failed", vec![], None));
                        }
                        let candidate = Manifest::parse_for(self.domain, &request.body)
                            .expect("strict wire from candidate");
                        let object = self
                            .objects
                            .get(&candidate.snapshot_id.hex())
                            .expect("object created before manifest");
                        candidate
                            .validate_bytes(object)
                            .expect("object hash/size must match before publishing");
                        assert!(
                            self.calls.iter().any(|call| call.method == "GET"
                                && call.path
                                    == format!(
                                        "{prefix}objects/{}.blob",
                                        candidate.snapshot_id.hex()
                                    )),
                            "must verify object via actual GET before manifest PUT"
                        );
                        let status = if self.manifest.is_none() {
                            "201 Created"
                        } else {
                            "204 No Content"
                        };
                        self.revision += 1;
                        let tag = format!("\"rev-{}\"", self.revision);
                        self.manifest = Some((request.body, tag.clone()));
                        if matches!(self.fault, Some(Fault::DropCommitReply)) {
                            return None;
                        }
                        return Some(Reply::new(status, vec![], Some(tag)));
                    }
                    _ => panic!("unapproved method"),
                }
            }
            let id = call
                .path
                .strip_prefix(&format!("{prefix}objects/"))
                .and_then(|p| p.strip_suffix(".blob"))
                .expect("only native object namespace");
            SnapshotId::parse(id).expect("safe object ID derived from manifest");
            match call.method.as_str() {
                "PUT" => {
                    assert_eq!(call.if_none.as_deref(), Some("*"));
                    assert!(call.if_match.is_none());
                    if self.objects.contains_key(id) {
                        return Some(Reply::new("412 Precondition Failed", vec![], None));
                    }
                    self.objects.insert(id.to_owned(), request.body);
                    if matches!(self.fault, Some(Fault::DropCreateReply)) {
                        return None;
                    }
                    let status = if matches!(self.fault, Some(Fault::UnexpectedCreateReceipt)) {
                        "204 No Content"
                    } else {
                        "201 Created"
                    };
                    Some(Reply::new(status, vec![], None))
                }
                "GET" => {
                    assert!(call.if_match.is_none() && call.if_none.is_none());
                    let Some(body) = self.objects.get(id) else {
                        return Some(Reply::new("404 Not Found", vec![], None));
                    };
                    let mut body = body.clone();
                    if matches!(self.fault, Some(Fault::CorruptReadback)) {
                        body[0] ^= 1;
                    }
                    if matches!(self.fault, Some(Fault::ShortReadback)) {
                        body.pop();
                    }
                    Some(Reply::new("200 OK", body, None))
                }
                _ => panic!("unapproved method"),
            }
        }
    }
    struct Reply {
        status: &'static str,
        body: Vec<u8>,
        etag: Option<String>,
    }
    impl Reply {
        fn new(status: &'static str, body: Vec<u8>, etag: Option<String>) -> Self {
            Self { status, body, etag }
        }
        async fn send(self, stream: &mut TcpStream) {
            let tag = self
                .etag
                .map_or(String::new(), |tag| format!("ETag: {tag}\r\n"));
            let header = format!(
                "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n{tag}\r\n",
                self.status,
                self.body.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            if !self.body.is_empty() {
                stream.write_all(&self.body).await.unwrap();
            }
        }
    }
    struct Fixture {
        endpoint: WebDavEndpoint,
        state: Arc<Mutex<State>>,
        stop: CancellationToken,
        task: JoinHandle<()>,
    }
    impl Fixture {
        async fn new(state: State) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint =
                WebDavEndpoint::new(&format!("http://{}/dav/", listener.local_addr().unwrap()))
                    .unwrap();
            let state = Arc::new(Mutex::new(state));
            let shared = state.clone();
            let stop = CancellationToken::new();
            let stopped = stop.clone();
            let task = tokio::spawn(async move {
                let mut jobs = JoinSet::new();
                loop {
                    tokio::select! { biased;
                        _=stopped.cancelled()=>break,
                        accepted=listener.accept()=>{
                            let (mut stream,_)=accepted.unwrap();let shared=shared.clone();
                            jobs.spawn(async move {let request=read_request(&mut stream).await;let reply=shared.lock().unwrap().handle(request);if let Some(reply)=reply{reply.send(&mut stream).await;}});
                        }
                    }
                }
                while let Some(job) = jobs.join_next().await {
                    job.unwrap();
                }
            });
            Self {
                endpoint,
                state,
                stop,
                task,
            }
        }
        fn anon(&self) -> SyncScope {
            SyncScope::anonymous(self.endpoint.clone(), "fixture").unwrap()
        }
        fn basic(&self) -> SyncScope {
            SyncScope::basic(self.endpoint.clone(), "fixture", "fixture-user".into()).unwrap()
        }
        async fn finish(self) {
            self.stop.cancel();
            self.task.await.unwrap();
        }
    }
    fn anonymous(scope: &SyncScope) -> ScopedCredential {
        scope.authorize(None).unwrap()
    }
    fn basic(scope: &SyncScope) -> ScopedCredential {
        scope
            .authorize(Some(
                BasicCredential::new("fixture-user".into(), "fixture-password".into()).unwrap(),
            ))
            .unwrap()
    }
    fn credentials(scope: &SyncScope) -> PublishCredentials {
        PublishCredentials {
            create_object: anonymous(scope),
            read_object: anonymous(scope),
            commit_manifest: anonymous(scope),
        }
    }
    fn payload(data: &[u8]) -> NonSecretPayload {
        NonSecretPayload::reviewed(data.to_vec()).unwrap()
    }
    async fn observed(scope: &SyncScope) -> Observation {
        observe(scope, anonymous(scope), &CancellationToken::new())
            .await
            .unwrap()
    }
    fn stopped(outcome: PublishOutcome) -> PublishStopped {
        match outcome {
            PublishOutcome::Stopped(stop) => stop,
            PublishOutcome::ServerAccepted(_) => panic!("unexpected publication"),
        }
    }
    fn accepted(outcome: PublishOutcome) -> PublishedReceipt {
        match outcome {
            PublishOutcome::ServerAccepted(receipt) => receipt,
            PublishOutcome::Stopped(stop) => panic!("publication stopped: {stop:?}"),
        }
    }

    #[test]
    fn strict_manifest_and_native_namespace_no_paths_or_tauri_credentials() {
        let manifest = Manifest::create(SnapshotId([0xab; 16]), b"fixture bytes").unwrap();
        let bytes = manifest.wire().unwrap();
        assert_eq!(Manifest::parse(&bytes).unwrap(), manifest);
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for (key, value) in [
            ("format", serde_json::json!("mxterm-sync")),
            ("protocol_version", serde_json::json!(3)),
            ("snapshot_id", serde_json::json!("../data.enc")),
            ("snapshot_id", serde_json::json!("AB".repeat(16))),
            ("path", serde_json::json!("../manifest.json")),
            ("secrets", serde_json::json!({})),
        ] {
            let mut bad = parsed.clone();
            bad[key] = value;
            assert!(Manifest::parse(&serde_json::to_vec(&bad).unwrap()).is_err());
        }
        for (key, value) in [
            ("kind", serde_json::json!("vault")),
            ("version", serde_json::json!(99)),
            ("bytes", serde_json::json!(0)),
            ("bytes", serde_json::json!(SNAPSHOT_LIMIT + 1)),
            ("sha256", serde_json::json!("a".repeat(63))),
            ("sha256", serde_json::json!("A".repeat(64))),
            ("href", serde_json::json!("https://evil.invalid/")),
        ] {
            let mut bad = parsed.clone();
            bad["payload"][key] = value;
            assert!(Manifest::parse(&serde_json::to_vec(&bad).unwrap()).is_err());
        }
        assert!(
            Manifest::parse(
                format!(
                    "{{\"format\":\"bad\",{}",
                    std::str::from_utf8(&bytes).unwrap().trim_start_matches('{')
                )
                .as_bytes()
            )
            .is_err()
        );
        assert!(Manifest::parse(&vec![b' '; MANIFEST_LIMIT + 1]).is_err());
        assert!(NonSecretPayload::reviewed(vec![]).is_err());
        assert!(NonSecretPayload::reviewed(vec![0; SNAPSHOT_LIMIT + 1]).is_err());
        let endpoint = WebDavEndpoint::new("https://example.test/dav/").unwrap();
        for invalid in [
            "", "..", "../path", "a/b", "a\\b", "%2f", "中文", "x y", "Upper",
        ] {
            assert!(SyncScope::anonymous(endpoint.clone(), invalid).is_err());
        }
        let scope = SyncScope::anonymous(endpoint, "fixture").unwrap();
        let request = scope
            .object_request(
                &manifest.snapshot_id,
                Operation::Get {
                    max_bytes: manifest.bytes,
                },
            )
            .unwrap();
        assert_eq!(
            request.target(),
            format!(
                "https://example.test{PREFIX}objects/{}.blob",
                manifest.snapshot_id.hex()
            )
        );
    }
    #[tokio::test]
    async fn first_publish_create_verify_then_manifest_and_verified_download() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let fixture = Fixture::new(State::default()).await;
            let scope = fixture.anon();
            let stop = CancellationToken::new();
            let obs = observed(&scope).await;
            assert!(obs.is_missing());
            let plan = PublishPlan::prepare(obs, payload(b"new opaque bytes")).unwrap();
            assert!(plan.prior_etag().is_none());
            let id = plan.manifest().snapshot_id;
            assert_eq!(
                plan.manifest_target(),
                format!(
                    "{}{}",
                    fixture.endpoint.canonical().trim_end_matches("/dav/"),
                    MANIFEST
                )
            );
            let receipt = accepted(publish(plan, credentials(&scope), &stop).await);
            assert_eq!(receipt.status, 201);
            assert_eq!(receipt.manifest.snapshot_id, id);
            {
                let state = fixture.state.lock().unwrap();
                let calls = &state.calls;
                assert_eq!(calls.len(), 4);
                assert_eq!(calls[0].method, "GET");
                assert_eq!(calls[0].path, MANIFEST);
                assert_eq!(calls[1].method, "PUT");
                assert_eq!(calls[1].if_none.as_deref(), Some("*"));
                assert_eq!(calls[2].method, "GET");
                assert_eq!(calls[2].path, calls[1].path);
                assert_eq!(calls[3].path, MANIFEST);
                assert_eq!(calls[3].if_none.as_deref(), Some("*"));
                assert_eq!(state.current(), Some(receipt.manifest.clone()));
            }
            let observation = observed(&scope).await;
            let downloaded = download(observation, anonymous(&scope), &stop)
                .await
                .unwrap();
            assert_eq!(downloaded.manifest(), &receipt.manifest);
            assert_eq!(downloaded.bytes(), b"new opaque bytes");
            fixture.finish().await;
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn concurrent_writers_only_one_manifest_cas_succeeds_old_object_remains() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut state = State::default();
            let old = state.seed_old();
            let fixture = Fixture::new(state).await;
            let scope = fixture.anon();
            let cancel = CancellationToken::new();
            let a = observed(&scope).await;
            let b = observed(&scope).await;
            let historic = observed(&scope).await;
            assert_eq!(a.etag().unwrap().as_str(), OLD_TAG);
            assert_eq!(b.etag().unwrap().as_str(), OLD_TAG);
            let first = PublishPlan::prepare(a, payload(b"first")).unwrap();
            let second = PublishPlan::prepare(b, payload(b"second")).unwrap();
            let first_id = first.manifest().snapshot_id;
            let second_id = second.manifest().snapshot_id;
            assert_ne!(first_id, second_id);
            let (a, b) = tokio::join!(
                publish(first, credentials(&scope), &cancel),
                publish(second, credentials(&scope), &cancel)
            );
            let (winner, loser, expected) = match (a, b) {
                (PublishOutcome::ServerAccepted(w), PublishOutcome::Stopped(l)) => {
                    (w, l, b"first".as_slice())
                }
                (PublishOutcome::Stopped(l), PublishOutcome::ServerAccepted(w)) => {
                    (w, l, b"second".as_slice())
                }
                (a, b) => panic!("CAS must permit one success, got {a:?} {b:?}"),
            };
            assert_eq!(loser.stage, PublishStage::CommitManifest);
            assert_eq!(loser.problem, Problem::Conflict);
            assert_eq!(loser.object, ObjectState::Verified);
            assert_eq!(loser.manifest, ManifestState::ConditionRejected);
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 9);
                assert_eq!(state.objects.len(), 3);
                assert_eq!(state.objects.get(&old.snapshot_id.hex()).unwrap(), OLD_DATA);
                assert_eq!(state.current(), Some(winner.manifest.clone()));
                assert!(state.objects.contains_key(&loser.snapshot_id.hex()));
                assert_eq!(
                    state
                        .calls
                        .iter()
                        .filter(|c| c.method == "PUT"
                            && c.path == MANIFEST
                            && c.if_match.as_deref() == Some(OLD_TAG))
                        .count(),
                    2
                );
            }
            let previous = download(historic, anonymous(&scope), &cancel)
                .await
                .unwrap();
            assert_eq!(previous.manifest(), &old);
            assert_eq!(previous.bytes(), OLD_DATA);
            let new = download(observed(&scope).await, anonymous(&scope), &cancel)
                .await
                .unwrap();
            assert_eq!(new.bytes(), expected);
            assert_eq!(new.manifest(), &winner.manifest);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn interrupted_object_readback_and_conflict_never_modify_old_manifest() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for (fault, stage, object, problem, count) in [
                (
                    Fault::CorruptReadback,
                    PublishStage::VerifyObject,
                    ObjectState::CreatedReported,
                    Problem::HashMismatch,
                    3,
                ),
                (
                    Fault::ShortReadback,
                    PublishStage::VerifyObject,
                    ObjectState::CreatedReported,
                    Problem::SizeMismatch,
                    3,
                ),
                (
                    Fault::DropCreateReply,
                    PublishStage::CreateObject,
                    ObjectState::MayHaveChanged,
                    Problem::TransportFailurePotentiallySent,
                    2,
                ),
                (
                    Fault::UnexpectedCreateReceipt,
                    PublishStage::CreateObject,
                    ObjectState::MayHaveChanged,
                    Problem::UnexpectedReceipt(204),
                    2,
                ),
            ] {
                let mut initial = State::default();
                let old = initial.seed_old();
                initial.fault = Some(fault);
                let fixture = Fixture::new(initial).await;
                let scope = fixture.anon();
                let plan =
                    PublishPlan::prepare(observed(&scope).await, payload(b"new data")).unwrap();
                let id = plan.manifest.snapshot_id;
                let result =
                    stopped(publish(plan, credentials(&scope), &CancellationToken::new()).await);
                assert_eq!(
                    (result.stage, result.object, result.manifest, result.problem),
                    (stage, object, ManifestState::NotAttempted, problem)
                );
                {
                    let state = fixture.state.lock().unwrap();
                    assert_eq!(state.calls.len(), count);
                    assert!(state.old_valid(&old));
                    assert!(state.objects.contains_key(&id.hex()));
                    assert!(
                        !state
                            .calls
                            .iter()
                            .any(|call| call.method == "PUT" && call.path == MANIFEST)
                    );
                }
                // After the explicit injected failure is removed, an independent
                // reviewed download still reads the original manifest and object.
                fixture.state.lock().unwrap().fault = None;
                let previous = download(
                    observed(&scope).await,
                    anonymous(&scope),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
                assert_eq!(previous.manifest(), &old);
                assert_eq!(previous.bytes(), OLD_DATA);
                fixture.finish().await;
            }
            // Object name collision must not reuse or overwrite the preexisting object.
            let mut initial = State::default();
            let old = initial.seed_old();
            let fixture = Fixture::new(initial).await;
            let scope = fixture.anon();
            let plan = PublishPlan::prepare(observed(&scope).await, payload(b"new data")).unwrap();
            let id = plan.manifest.snapshot_id;
            fixture
                .state
                .lock()
                .unwrap()
                .objects
                .insert(id.hex(), b"existing other object".to_vec());
            let stop = stopped(publish(plan, credentials(&scope), &CancellationToken::new()).await);
            assert_eq!(
                (stop.stage, stop.object, stop.manifest, stop.problem),
                (
                    PublishStage::CreateObject,
                    ObjectState::ConditionRejected,
                    ManifestState::NotAttempted,
                    Problem::Conflict
                )
            );
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 2);
                assert!(state.old_valid(&old));
                assert_eq!(
                    state.objects.get(&id.hex()).unwrap(),
                    b"existing other object"
                );
            }
            fixture.finish().await;
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn manifest_conflict_or_lost_receipt_never_retries_and_explicit_observation_resolves() {
        tokio::time::timeout(Duration::from_secs(10), async {
            for fault in [Fault::RejectCommit, Fault::DropCommitReply] {
                let mut state = State::default();
                let old = state.seed_old();
                state.fault = Some(fault);
                let fixture = Fixture::new(state).await;
                let scope = fixture.anon();
                let cancel = CancellationToken::new();
                let plan = PublishPlan::prepare(observed(&scope).await, payload(b"new safe data"))
                    .unwrap();
                let id = plan.manifest.snapshot_id;
                let stop = stopped(publish(plan, credentials(&scope), &cancel).await);
                assert_eq!(stop.stage, PublishStage::CommitManifest);
                assert_eq!(stop.object, ObjectState::Verified);
                {
                    let state = fixture.state.lock().unwrap();
                    assert_eq!(state.calls.len(), 4);
                    assert!(state.objects.contains_key(&id.hex()));
                    assert_eq!(state.objects.get(&old.snapshot_id.hex()).unwrap(), OLD_DATA);
                    match fault {
                        Fault::RejectCommit => {
                            assert_eq!(stop.manifest, ManifestState::ConditionRejected);
                            assert_eq!(stop.problem, Problem::Conflict);
                            assert!(state.old_valid(&old));
                        }
                        Fault::DropCommitReply => {
                            assert_eq!(stop.manifest, ManifestState::MayHaveChanged);
                            assert_eq!(stop.problem, Problem::TransportFailurePotentiallySent);
                            assert_eq!(state.current().unwrap().snapshot_id, id);
                        }
                        _ => unreachable!(),
                    }
                }
                // No implicit retry/readback of unknown manifest result. Caller explicitly makes a new observation.
                let actual = observed(&scope).await;
                let verified = download(actual, anonymous(&scope), &cancel).await.unwrap();
                if matches!(fault, Fault::DropCommitReply) {
                    assert_eq!(verified.manifest().snapshot_id, id);
                    assert_eq!(verified.bytes(), b"new safe data");
                } else {
                    assert_eq!(verified.manifest(), &old);
                    assert_eq!(verified.bytes(), OLD_DATA);
                }
                fixture.finish().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn scope_owner_and_cancel_rejected_before_mutation_with_explicit_basic_each_step() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut initial = State {
                basic: true,
                ..Default::default()
            };
            initial.seed_old();
            let fixture = Fixture::new(initial).await;
            let scope = fixture.basic();
            let replacement = fixture.basic();
            let cancel = CancellationToken::new();
            assert!(scope.authorize(None).is_err());
            assert!(
                scope
                    .authorize(Some(
                        BasicCredential::new("other".into(), "test".into()).unwrap()
                    ))
                    .is_err()
            );
            assert!(matches!(
                observe(&scope, basic(&replacement), &cancel).await,
                Err(Problem::CredentialOwner)
            ));
            assert!(fixture.state.lock().unwrap().calls.is_empty());
            let obs = observe(&scope, basic(&scope), &cancel).await.unwrap();
            let plan = PublishPlan::prepare(obs, payload(b"new payload")).unwrap();
            let auth = PublishCredentials {
                create_object: basic(&scope),
                read_object: basic(&scope),
                commit_manifest: basic(&replacement),
            };
            let wrong = stopped(publish(plan, auth, &cancel).await);
            assert_eq!(
                (wrong.stage, wrong.problem),
                (PublishStage::Admission, Problem::CredentialOwner)
            );
            assert_eq!(wrong.object, ObjectState::NotAttempted);
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 1);
            let obs = observe(&scope, basic(&scope), &cancel).await.unwrap();
            let plan = PublishPlan::prepare(obs, payload(b"new payload")).unwrap();
            let stopped_token = CancellationToken::new();
            stopped_token.cancel();
            let auth = PublishCredentials {
                create_object: basic(&scope),
                read_object: basic(&scope),
                commit_manifest: basic(&scope),
            };
            let result = stopped(publish(plan, auth, &stopped_token).await);
            assert_eq!(result.problem, Problem::CancelledBeforeDispatch);
            assert_eq!(result.manifest, ManifestState::NotAttempted);
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 2);
            let obs = observe(&scope, basic(&scope), &cancel).await.unwrap();
            let plan = PublishPlan::prepare(obs, payload(b"new payload")).unwrap();
            let receipt = accepted(
                publish(
                    plan,
                    PublishCredentials {
                        create_object: basic(&scope),
                        read_object: basic(&scope),
                        commit_manifest: basic(&scope),
                    },
                    &cancel,
                )
                .await,
            );
            assert_eq!(receipt.status, 204);
            let obs = observe(&scope, basic(&scope), &cancel).await.unwrap();
            assert!(matches!(
                download(obs, basic(&replacement), &cancel).await,
                Err(Problem::CredentialOwner)
            ));
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 7);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn cancellation_after_object_dispatched_leaves_manifest_unattempted_unknown_object() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint =
                WebDavEndpoint::new(&format!("http://{}/dav/", listener.local_addr().unwrap()))
                    .unwrap();
            let scope = SyncScope::anonymous(endpoint, "fixture").unwrap();
            let (sent, received) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut manifest, _) = listener.accept().await.unwrap();
                let request = read_request(&mut manifest).await;
                assert_eq!(request.call.path, MANIFEST);
                Reply::new("404 Not Found", vec![], None)
                    .send(&mut manifest)
                    .await;
                drop(manifest);
                let (mut object, _) = listener.accept().await.unwrap();
                let request = read_request(&mut object).await;
                assert!(request.call.path.starts_with(&format!("{PREFIX}objects/")));
                assert_eq!(request.call.if_none.as_deref(), Some("*"));
                assert_eq!(request.body, b"explicit opaque fixture");
                sent.send(()).unwrap();
                // The server already received the content but its reply is unknown.
                // There must not be a verification, retry, or manifest publication.
                assert!(
                    tokio::time::timeout(Duration::from_millis(250), listener.accept())
                        .await
                        .is_err()
                );
                drop(object);
            });
            let plan =
                PublishPlan::prepare(observed(&scope).await, payload(b"explicit opaque fixture"))
                    .unwrap();
            let auth = credentials(&scope);
            let stop = CancellationToken::new();
            let child = stop.clone();
            let task = tokio::spawn(async move { publish(plan, auth, &child).await });
            received.await.unwrap();
            stop.cancel();
            let outcome = stopped(task.await.unwrap());
            assert_eq!(
                (
                    outcome.stage,
                    outcome.object,
                    outcome.manifest,
                    outcome.problem
                ),
                (
                    PublishStage::CreateObject,
                    ObjectState::MayHaveChanged,
                    ManifestState::NotAttempted,
                    Problem::CancelledPotentiallySent
                )
            );
            server.await.unwrap();
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn malformed_or_weak_manifest_and_corrupt_download_no_verified_snapshot() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let cancel = CancellationToken::new();
            for (wire, tag, problem) in [
                (
                    b"{\"format\":\"mxterm-sync\"}".to_vec(),
                    OLD_TAG.into(),
                    Problem::InvalidManifest,
                ),
                (
                    Manifest::create(SnapshotId([9; 16]), b"fixture")
                        .unwrap()
                        .wire()
                        .unwrap(),
                    "W/\"weak\"".into(),
                    Problem::StrongEtagRequired,
                ),
            ] {
                let fixture = Fixture::new(State {
                    manifest: Some((wire, tag)),
                    ..Default::default()
                })
                .await;
                let scope = fixture.anon();
                assert!(
                    matches!(observe(&scope,anonymous(&scope),&cancel).await,Err(p) if p==problem)
                );
                assert_eq!(fixture.state.lock().unwrap().calls.len(), 1);
                fixture.finish().await;
            }
            let mut state = State::default();
            let old = state.seed_old();
            let fixture = Fixture::new(state).await;
            let scope = fixture.anon();
            let obs = observed(&scope).await;
            fixture
                .state
                .lock()
                .unwrap()
                .objects
                .insert(old.snapshot_id.hex(), b"wrong".to_vec());
            assert!(matches!(
                download(obs, anonymous(&scope), &cancel).await,
                Err(Problem::SizeMismatch)
            ));
            let obs = observed(&scope).await;
            fixture
                .state
                .lock()
                .unwrap()
                .objects
                .insert(old.snapshot_id.hex(), vec![b'x'; OLD_DATA.len()]);
            assert!(matches!(
                download(obs, anonymous(&scope), &cancel).await,
                Err(Problem::HashMismatch)
            ));
            let obs = observed(&scope).await;
            fixture
                .state
                .lock()
                .unwrap()
                .objects
                .insert(old.snapshot_id.hex(), vec![b'x'; OLD_DATA.len() + 1]);
            assert!(matches!(
                download(obs, anonymous(&scope), &cancel).await,
                Err(Problem::ResponseTooLarge(200))
            ));
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 6);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    // Same actual TCP fixture as the opaque suite with an explicit, isolated
    // encrypted domain. No external host or real profile/secret involved.
    use crate::profiles::portable::{
        PortableDocument,
        encrypted::{BackupPassword, BundleError, SealedPortableMetadata},
    };
    use profile_backup as backup;
    const BACKUP_PREFIX: &str = "/dav/nexaterm-native-profile-backup/v1/fixture/";
    const BACKUP_MANIFEST: &str = "/dav/nexaterm-native-profile-backup/v1/fixture/manifest.json";
    const FIXTURE_PASSWORD: &str = "synthetic backup passphrase only";
    const FIXTURE_METADATA: &[u8] = br#"{"format":"nexaterm-native-portable-metadata","version":1,"capture":"0123456789abcdef0123456789abcdef","source_revision":2,"rows":[{"row":1,"label":"SYNTHETIC-PRIVATE-MARKER","address":"private-test.example:22","user":"fixture-account","host_key":"SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","auth":"prompt_password","route":"direct","group":null,"favorite":true,"remote_initial_dir":"/synthetic/remote"}],"groups":[],"preferences":{"theme":null,"recent_limit":null}}"#;
    fn backup_password() -> BackupPassword {
        BackupPassword::from_string(FIXTURE_PASSWORD.into()).unwrap()
    }
    fn sealed_fixture() -> SealedPortableMetadata {
        SealedPortableMetadata::seal(
            PortableDocument::parse_untrusted_metadata(FIXTURE_METADATA).unwrap(),
            backup_password(),
        )
        .unwrap()
    }
    fn backup_state() -> State {
        State {
            domain: Domain::EncryptedProfileBackup,
            ..Default::default()
        }
    }
    fn backup_anon(fixture: &Fixture) -> backup::BackupScope {
        backup::BackupScope::anonymous(fixture.endpoint.clone(), "fixture").unwrap()
    }
    fn backup_basic(fixture: &Fixture) -> backup::BackupScope {
        backup::BackupScope::basic(fixture.endpoint.clone(), "fixture", "fixture-user".into())
            .unwrap()
    }
    fn backup_anonymous(scope: &backup::BackupScope) -> backup::BackupCredential {
        scope.authorize(None).unwrap()
    }
    fn backup_basic_auth(scope: &backup::BackupScope) -> backup::BackupCredential {
        scope
            .authorize(Some(
                BasicCredential::new("fixture-user".into(), "fixture-password".into()).unwrap(),
            ))
            .unwrap()
    }
    fn backup_auth(scope: &backup::BackupScope) -> backup::BackupPublishCredentials {
        backup::BackupPublishCredentials {
            create_object: backup_anonymous(scope),
            read_object: backup_anonymous(scope),
            commit_manifest: backup_anonymous(scope),
        }
    }
    async fn backup_observed(scope: &backup::BackupScope) -> backup::BackupObservation {
        backup::observe(scope, backup_anonymous(scope), &CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn encrypted_backup_strict_domain_and_manifest_rejections_before_write() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let sealed = sealed_fixture();
            let encrypted_manifest = Manifest::create_for(
                Domain::EncryptedProfileBackup, SnapshotId([7; 16]), sealed.as_bytes(),
            ).unwrap();
            let bytes = encrypted_manifest.wire().unwrap();
            assert_eq!(Manifest::parse_for(Domain::EncryptedProfileBackup, &bytes).unwrap(), encrypted_manifest);
            assert_eq!(Manifest::parse(&bytes).err(), Some(Problem::UnsupportedManifest));
            let opaque = Manifest::create(SnapshotId([8;16]), OLD_DATA).unwrap().wire().unwrap();
            assert_eq!(Manifest::parse_for(Domain::EncryptedProfileBackup, &opaque).err(), Some(Problem::UnsupportedManifest));
            let v:serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(v["format"], "nexaterm-native-profile-backup");
            assert_eq!(v["payload"]["kind"], "encrypted-portable-metadata");
            let mut wrong_kind = v.clone(); wrong_kind["payload"]["kind"] = serde_json::json!("opaque-nonsecret");
            let mut wrong_version = v.clone(); wrong_version["payload"]["version"] = serde_json::json!(2);
            let mut wrong_path = v; wrong_path["snapshot_id"] = serde_json::json!("../data.enc");
            for (wire, tag, problem) in [
                (opaque, OLD_TAG, Problem::UnsupportedManifest),
                (serde_json::to_vec(&wrong_kind).unwrap(), OLD_TAG, Problem::UnsupportedManifest),
                (serde_json::to_vec(&wrong_version).unwrap(), OLD_TAG, Problem::UnsupportedManifest),
                (serde_json::to_vec(&wrong_path).unwrap(), OLD_TAG, Problem::InvalidManifest),
                (bytes, "W/\"weak\"", Problem::StrongEtagRequired),
            ] {
                let fixture = Fixture::new(State {manifest: Some((wire,tag.into())), ..backup_state()}).await;
                let scope = backup_anon(&fixture);
                assert!(matches!(backup::observe(&scope,backup_anonymous(&scope),&CancellationToken::new()).await,Err(p) if p==problem));
                {
                    let state = fixture.state.lock().unwrap();
                    assert_eq!(state.calls.len(),1);
                    assert_eq!(state.calls[0].method,"GET");
                    assert_eq!(state.calls[0].path,BACKUP_MANIFEST);
                    assert!(state.objects.is_empty());
                }
                fixture.finish().await;
            }
            // Even the private common scope cannot use the old raw-payload
            // constructor when marked as encrypted.
            let fixture = Fixture::new(backup_state()).await;
            let inner = SyncScope::new_for(Domain::EncryptedProfileBackup, fixture.endpoint.clone(), "fixture", None).unwrap();
            let obs = observe(&inner, anonymous(&inner), &CancellationToken::new()).await.unwrap();
            assert!(matches!(PublishPlan::prepare(obs,payload(OLD_DATA)), Err(Problem::InvalidScope)));
            assert_eq!(fixture.state.lock().unwrap().calls.len(),1);
            fixture.finish().await;
        }).await.unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_first_publish_and_explicit_decrypt_roundtrip() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let fixture = Fixture::new(State {
                basic: true,
                ..backup_state()
            })
            .await;
            let scope = backup_basic(&fixture);
            let cancel = CancellationToken::new();
            let obs = backup::observe(&scope, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            assert!(obs.is_missing());
            let encrypted = sealed_fixture();
            let expected_len = encrypted.as_bytes().len();
            let expected_hash = hex(&Sha256::digest(encrypted.as_bytes()));
            let plan = backup::BackupPublishPlan::prepare(obs, encrypted).unwrap();
            assert!(plan.prior_etag().is_none());
            assert!(plan.manifest_target().ends_with(BACKUP_MANIFEST));
            assert!(plan.object_target().contains(BACKUP_PREFIX));
            let id = plan.manifest().snapshot_id();
            let receipt = accepted(
                backup::publish(
                    plan,
                    backup::BackupPublishCredentials {
                        create_object: backup_basic_auth(&scope),
                        read_object: backup_basic_auth(&scope),
                        commit_manifest: backup_basic_auth(&scope),
                    },
                    &cancel,
                )
                .await,
            );
            assert_eq!(receipt.status, 201);
            assert_eq!(receipt.manifest.bytes(), expected_len);
            assert_eq!(receipt.manifest.sha256_hex(), expected_hash);
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 4);
                assert_eq!(state.calls[0].path, BACKUP_MANIFEST);
                assert_eq!(
                    state.calls[1].path,
                    format!("{BACKUP_PREFIX}objects/{}.blob", id.hex())
                );
                assert_eq!(state.calls[1].if_none.as_deref(), Some("*"));
                assert_eq!(state.calls[2].path, state.calls[1].path);
                assert_eq!(state.calls[2].method, "GET");
                assert_eq!(state.calls[3].path, BACKUP_MANIFEST);
                assert_eq!(state.calls[3].if_none.as_deref(), Some("*"));
                let stored = state.objects.get(&id.hex()).unwrap();
                let manifest = &state.manifest.as_ref().unwrap().0;
                for marker in [
                    &b"SYNTHETIC-PRIVATE-MARKER"[..],
                    b"private-test.example",
                    b"fixture-account",
                    b"/synthetic/remote",
                    FIXTURE_PASSWORD.as_bytes(),
                ] {
                    assert!(!stored.windows(marker.len()).any(|p| p == marker));
                    assert!(!manifest.windows(marker.len()).any(|p| p == marker));
                }
            }
            let obs = backup::observe(&scope, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            assert_eq!(obs.manifest(), Some(&receipt.manifest));
            let remote = backup::download(obs, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            let doc = remote.unlock(backup_password()).unwrap();
            assert_eq!(doc.rows()[0].label, "SYNTHETIC-PRIVATE-MARKER");
            assert_eq!(doc.rows()[0].address, "private-test.example:22");
            let obs = backup::observe(&scope, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            let remote = backup::download(obs, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            assert_eq!(
                remote
                    .unlock(
                        BackupPassword::from_string("incorrect fixture passphrase".into()).unwrap()
                    )
                    .err(),
                Some(BundleError::AuthenticationFailed)
            );
            // Unlock is not a network or local catalog operation.
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 8);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_two_writers_one_cas_no_delete_or_retry() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let old_bytes = sealed_fixture().as_bytes().to_vec();
            let mut initial = backup_state();
            let old = initial.seed_snapshot(&old_bytes);
            let fixture = Fixture::new(initial).await;
            let scope = backup_anon(&fixture);
            let a = backup_observed(&scope).await;
            let b = backup_observed(&scope).await;
            let pa = backup::BackupPublishPlan::prepare(a, sealed_fixture()).unwrap();
            let pb = backup::BackupPublishPlan::prepare(b, sealed_fixture()).unwrap();
            assert!(pa.prior_etag().is_some() && pb.prior_etag().is_some());
            let cancel = CancellationToken::new();
            let (first, second) = tokio::join!(
                backup::publish(pa, backup_auth(&scope), &cancel),
                backup::publish(pb, backup_auth(&scope), &cancel)
            );
            let (winner, loser) = match (first, second) {
                (PublishOutcome::ServerAccepted(win), PublishOutcome::Stopped(stop))
                | (PublishOutcome::Stopped(stop), PublishOutcome::ServerAccepted(win)) => {
                    (win, stop)
                }
                _ => panic!("exactly one accepted CAS"),
            };
            assert_eq!(winner.status, 204);
            assert_eq!(
                (loser.stage, loser.manifest, loser.problem),
                (
                    PublishStage::CommitManifest,
                    ManifestState::ConditionRejected,
                    Problem::Conflict
                )
            );
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.revision, 1);
                assert_eq!(state.objects.len(), 3);
                assert_eq!(state.objects.get(&old.snapshot_id.hex()), Some(&old_bytes));
                assert_eq!(state.current(), Some(winner.manifest));
                assert_eq!(state.calls.len(), 8);
                assert_eq!(
                    state
                        .calls
                        .iter()
                        .filter(|c| c.path == BACKUP_MANIFEST
                            && c.method == "PUT"
                            && c.if_match.as_deref() == Some(OLD_TAG))
                        .count(),
                    2
                );
                assert!(state.calls.iter().all(|c| c.path.starts_with(BACKUP_PREFIX)
                    && (c.method == "GET" || c.method == "PUT")));
            }
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_owner_rejected_before_any_mutation_or_fallback() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut initial = State {
                basic: true,
                ..backup_state()
            };
            let old = initial.seed_snapshot(sealed_fixture().as_bytes());
            let fixture = Fixture::new(initial).await;
            let scope = backup_basic(&fixture);
            let foreign = backup_basic(&fixture); // identical endpoint/account, distinct scope owner
            let cancel = CancellationToken::new();
            assert!(matches!(
                scope.authorize(None),
                Err(Problem::CredentialOwner)
            ));
            assert!(matches!(
                scope.authorize(Some(
                    BasicCredential::new("other".into(), "synthetic".into()).unwrap()
                )),
                Err(Problem::CredentialOwner)
            ));
            assert!(matches!(
                backup::observe(&scope, backup_basic_auth(&foreign), &cancel).await,
                Err(Problem::CredentialOwner)
            ));
            assert!(fixture.state.lock().unwrap().calls.is_empty());
            let obs = backup::observe(&scope, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            assert!(matches!(
                backup::download(obs, backup_basic_auth(&foreign), &cancel).await,
                Err(Problem::CredentialOwner)
            ));
            let obs = backup::observe(&scope, backup_basic_auth(&scope), &cancel)
                .await
                .unwrap();
            let plan = backup::BackupPublishPlan::prepare(obs, sealed_fixture()).unwrap();
            let stop = stopped(
                backup::publish(
                    plan,
                    backup::BackupPublishCredentials {
                        create_object: backup_basic_auth(&scope),
                        read_object: backup_basic_auth(&scope),
                        commit_manifest: backup_basic_auth(&foreign),
                    },
                    &cancel,
                )
                .await,
            );
            assert_eq!(
                (stop.stage, stop.object, stop.manifest, stop.problem),
                (
                    PublishStage::Admission,
                    ObjectState::NotAttempted,
                    ManifestState::NotAttempted,
                    Problem::CredentialOwner
                )
            );
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 2);
                assert!(
                    state
                        .calls
                        .iter()
                        .all(|c| c.method == "GET" && c.path == BACKUP_MANIFEST)
                );
                assert!(state.old_valid(&old));
            }
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_readback_failure_and_unknown_commit_no_retry() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut initial = backup_state();
            let old = initial.seed_snapshot(sealed_fixture().as_bytes());
            initial.fault = Some(Fault::CorruptReadback);
            let fixture = Fixture::new(initial).await;
            let scope = backup_anon(&fixture);
            let cancel = CancellationToken::new();
            let plan =
                backup::BackupPublishPlan::prepare(backup_observed(&scope).await, sealed_fixture())
                    .unwrap();
            let stop = stopped(backup::publish(plan, backup_auth(&scope), &cancel).await);
            assert_eq!(
                (stop.stage, stop.manifest, stop.problem),
                (
                    PublishStage::VerifyObject,
                    ManifestState::NotAttempted,
                    Problem::HashMismatch
                )
            );
            {
                let mut state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 3);
                assert!(state.old_valid(&old));
                assert_eq!(state.objects.len(), 2);
                state.fault = Some(Fault::DropCommitReply);
            }
            let plan =
                backup::BackupPublishPlan::prepare(backup_observed(&scope).await, sealed_fixture())
                    .unwrap();
            let id = plan.manifest().snapshot_id();
            let stop = stopped(backup::publish(plan, backup_auth(&scope), &cancel).await);
            assert_eq!(
                (stop.stage, stop.manifest),
                (PublishStage::CommitManifest, ManifestState::MayHaveChanged)
            );
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 7);
                assert_eq!(state.objects.len(), 3);
                assert!(state.objects.contains_key(&old.snapshot_id.hex()));
                assert_eq!(state.current().unwrap().snapshot_id(), id);
                assert_eq!(
                    state
                        .calls
                        .iter()
                        .filter(|c| c.method == "PUT" && c.path == BACKUP_MANIFEST)
                        .count(),
                    1
                );
            }
            // Only an explicit observation resolves the unknown receipt; no replay.
            let obs = backup_observed(&scope).await;
            assert_eq!(obs.manifest().unwrap().snapshot_id(), id);
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 8);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_download_hash_first_then_envelope_then_auth() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let legitimate = sealed_fixture().as_bytes().to_vec();
            let mut initial = backup_state();
            let old = initial.seed_snapshot(&legitimate);
            let fixture = Fixture::new(initial).await;
            let scope = backup_anon(&fixture);
            let cancel = CancellationToken::new();
            let obs = backup_observed(&scope).await;
            // Corrupt object, original manifest hash: reject at transport.
            let mut changed = legitimate.clone();
            let idx = changed.len() - 1;
            changed[idx] ^= 1;
            fixture
                .state
                .lock()
                .unwrap()
                .objects
                .insert(old.snapshot_id.hex(), changed.clone());
            assert!(matches!(
                backup::download(obs, backup_anonymous(&scope), &cancel).await,
                Err(Problem::HashMismatch)
            ));
            // A server may recalculate the manifest hash; AEAD must still reject.
            fixture.state.lock().unwrap().seed_snapshot(&changed);
            let remote = backup::download(
                backup_observed(&scope).await,
                backup_anonymous(&scope),
                &cancel,
            )
            .await
            .unwrap();
            assert_eq!(
                remote.unlock(backup_password()).err(),
                Some(BundleError::AuthenticationFailed)
            );
            // Matching hash/length but invalid encrypted envelope: structural failure.
            let mut invalid = legitimate;
            invalid[0] ^= 1;
            fixture.state.lock().unwrap().seed_snapshot(&invalid);
            assert!(matches!(
                backup::download(
                    backup_observed(&scope).await,
                    backup_anonymous(&scope),
                    &cancel
                )
                .await,
                Err(Problem::InvalidEncryptedEnvelope)
            ));
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 6);
                assert!(
                    state
                        .calls
                        .iter()
                        .all(|c| c.method == "GET" && c.path.starts_with(BACKUP_PREFIX))
                );
            }
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    async fn wait_backup_worker(
        worker: &mut backup::worker::Worker,
        id: backup::worker::TaskId,
    ) -> backup::worker::Outcome {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(outcome) = worker.take_finished(id) {
                    return outcome;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn encrypted_backup_worker_single_task_observe_publish_download_exact_receipts() {
        use backup::worker::{Admission, Operation, Outcome, Worker};
        tokio::time::timeout(Duration::from_secs(45), async {
            let fixture = Fixture::new(backup_state()).await;
            let scope = backup_anon(&fixture);
            assert!(scope.manifest_target().unwrap().ends_with(BACKUP_MANIFEST));
            assert!(fixture.state.lock().unwrap().calls.is_empty());
            let mut worker = Worker::default();
            let first = worker
                .start(Operation::Observe(scope.clone(), backup_anonymous(&scope)))
                .unwrap();
            assert_eq!(worker.task(), Some(first));
            assert_eq!(
                worker
                    .start(Operation::Observe(scope.clone(), backup_anonymous(&scope)))
                    .err(),
                Some(Admission::Busy)
            );
            let Outcome::Observed(Ok(obs)) = wait_backup_worker(&mut worker, first).await else {
                panic!("observation")
            };
            assert!(obs.is_missing() && obs.download_target().unwrap().is_none());
            assert!(worker.take_finished(first).is_none());
            let plan = backup::BackupPublishPlan::prepare(obs, sealed_fixture()).unwrap();
            let id = plan.manifest().snapshot_id();
            let expected = plan.object_target().to_owned();
            let second = worker
                .start(Operation::Publish(Box::new(plan), backup_auth(&scope)))
                .unwrap();
            assert_ne!(first, second);
            assert!(!worker.cancel(first));
            assert!(worker.take_finished(first).is_none());
            let Outcome::Published(PublishOutcome::ServerAccepted(receipt)) =
                wait_backup_worker(&mut worker, second).await
            else {
                panic!("publication")
            };
            assert_eq!(receipt.manifest.snapshot_id(), id);
            let third = worker
                .start(Operation::Observe(scope.clone(), backup_anonymous(&scope)))
                .unwrap();
            let Outcome::Observed(Ok(obs)) = wait_backup_worker(&mut worker, third).await else {
                panic!("observation")
            };
            assert_eq!(obs.download_target().unwrap(), Some(expected));
            let fourth = worker
                .start(Operation::Download(obs, backup_anonymous(&scope)))
                .unwrap();
            let Outcome::Downloaded(Ok(remote)) = wait_backup_worker(&mut worker, fourth).await
            else {
                panic!("download")
            };
            let doc = remote.unlock(backup_password()).unwrap();
            assert_eq!(doc.rows()[0].label, "SYNTHETIC-PRIVATE-MARKER");
            assert_eq!(fixture.state.lock().unwrap().calls.len(), 6);
            fixture.finish().await;
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_worker_cancellation_after_dispatch_retains_receipt_no_retry() {
        use backup::worker::{Admission, Operation, Outcome, Worker};
        tokio::time::timeout(Duration::from_secs(15), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint =
                WebDavEndpoint::new(&format!("http://{}/dav/", listener.local_addr().unwrap()))
                    .unwrap();
            let scope = backup::BackupScope::anonymous(endpoint, "fixture").unwrap();
            let mut worker = Worker::default();
            let id = worker
                .start(Operation::Observe(scope.clone(), backup_anonymous(&scope)))
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            assert_eq!(request.call.path, BACKUP_MANIFEST);
            assert_eq!(request.call.method, "GET");
            assert!(worker.cancel(id));
            assert_eq!(
                worker
                    .start(Operation::Observe(scope.clone(), backup_anonymous(&scope)))
                    .err(),
                Some(Admission::Busy)
            );
            let Outcome::Observed(Err(problem)) = wait_backup_worker(&mut worker, id).await else {
                panic!("cancel receipt")
            };
            assert_eq!(problem, Problem::CancelledPotentiallySent);
            assert!(
                tokio::time::timeout(Duration::from_millis(100), listener.accept())
                    .await
                    .is_err()
            );
            assert!(worker.task().is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn encrypted_backup_worker_lost_manifest_receipt_is_unknown_and_never_replayed() {
        use backup::worker::{Operation, Outcome, Worker};
        tokio::time::timeout(Duration::from_secs(30), async {
            let fixture = Fixture::new(State {
                fault: Some(Fault::DropCommitReply),
                ..backup_state()
            })
            .await;
            let scope = backup_anon(&fixture);
            let obs = backup_observed(&scope).await;
            let plan = backup::BackupPublishPlan::prepare(obs, sealed_fixture()).unwrap();
            let id = plan.manifest().snapshot_id();
            let mut worker = Worker::default();
            let task = worker
                .start(Operation::Publish(Box::new(plan), backup_auth(&scope)))
                .unwrap();
            let Outcome::Published(PublishOutcome::Stopped(stop)) =
                wait_backup_worker(&mut worker, task).await
            else {
                panic!("unknown receipt")
            };
            assert_eq!(
                (stop.stage, stop.manifest),
                (PublishStage::CommitManifest, ManifestState::MayHaveChanged)
            );
            assert_eq!(stop.snapshot_id, id);
            {
                let state = fixture.state.lock().unwrap();
                assert_eq!(state.calls.len(), 4);
                assert_eq!(state.current().unwrap().snapshot_id(), id);
                assert_eq!(
                    state
                        .calls
                        .iter()
                        .filter(|c| c.method == "PUT" && c.path == BACKUP_MANIFEST)
                        .count(),
                    1
                );
            }
            assert!(worker.take_finished(task).is_none());
            fixture.finish().await;
        })
        .await
        .unwrap();
    }
}
