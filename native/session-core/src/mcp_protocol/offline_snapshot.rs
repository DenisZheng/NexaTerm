//! Explicit offline metadata disclosure. This is a portable read-only
//! document, not a live/revocable grant or authority to open the catalog.
//! The trusted UI must review exact selected profile rows/recipient/file
//! destination and compare fresh state before writing these bytes. This
//! reader deliberately provides no disk writer or automatic launch; the
//! profiles::mcp_export sibling owns the explicit reviewed file write.
use super::{
    ConnectionProjection, GRANT_LIFETIME, GrantOwner, Session, SnapshotReview, valid_text,
};
use crate::selected_file::{self, SelectedFileError};
use rand::{TryRng, rngs::SysRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const FORMAT: &str = "nexaterm-native-mcp-offline-snapshot";
const VERSION: u32 = 1;
pub const EXTENSION: &str = "nxpmcp";
pub const MAX_DOCUMENT: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OfflineError {
    InvalidReview,
    Declined,
    Clock,
    Expired,
    Entropy,
    Limit,
    Digest,
    InvalidEnvelope,
    InvalidPath,
    UnsafeFile,
    Unavailable,
    Changed,
}
fn selected_error(e: SelectedFileError) -> OfflineError {
    match e {
        SelectedFileError::InvalidPath => OfflineError::InvalidPath,
        SelectedFileError::UnsafeFile => OfflineError::UnsafeFile,
        SelectedFileError::Unavailable => OfflineError::Unavailable,
        SelectedFileError::FileChanged => OfflineError::Changed,
        SelectedFileError::Limit => OfflineError::Limit,
    }
}
fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn wall_now() -> Result<Duration, OfflineError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| OfflineError::Clock)
}
fn remaining(created: u64, expires: u64, now: Duration) -> Result<Duration, OfflineError> {
    let span = expires
        .checked_sub(created)
        .ok_or(OfflineError::InvalidEnvelope)?;
    if created == 0 || span == 0 || span > GRANT_LIFETIME.as_secs() {
        return Err(OfflineError::InvalidEnvelope);
    }
    if now < Duration::from_secs(created) {
        return Err(OfflineError::Clock);
    }
    Duration::from_secs(expires)
        .checked_sub(now)
        .filter(|v| !v.is_zero())
        .ok_or(OfflineError::Expired)
}
fn recipient_valid(s: &str) -> bool {
    valid_text(s, 128) && s.trim() == s
}
/// A local disclosure draft; no approval, write or launch until caller has
/// shown every exact row, recipient, duration and explicit destination.
pub struct OfflineSnapshotReview {
    snapshot: SnapshotReview,
    recipient: String,
    ttl: Duration,
}
impl OfflineSnapshotReview {
    pub fn new(
        snapshot: SnapshotReview,
        recipient: String,
        seconds: u16,
    ) -> Result<Self, OfflineError> {
        let ttl = Duration::from_secs(u64::from(seconds));
        if snapshot.has_organizer()
            || !recipient_valid(&recipient)
            || ttl.is_zero()
            || ttl > GRANT_LIFETIME
        {
            return Err(OfflineError::InvalidReview);
        }
        Ok(Self {
            snapshot,
            recipient,
            ttl,
        })
    }
    pub fn snapshot_preview(&self) -> &str {
        self.snapshot.preview()
    }
    pub fn recipient(&self) -> &str {
        &self.recipient
    }
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
    pub fn approve(
        self,
        explicitly_approved: bool,
    ) -> Result<ApprovedOfflineSnapshot, OfflineError> {
        self.approve_at(explicitly_approved, wall_now()?)
    }
    fn approve_at(
        self,
        explicitly_approved: bool,
        now: Duration,
    ) -> Result<ApprovedOfflineSnapshot, OfflineError> {
        if !explicitly_approved {
            return Err(OfflineError::Declined);
        }
        let created = now.as_secs();
        let expires = created
            .checked_add(self.ttl.as_secs())
            .ok_or(OfflineError::Clock)?;
        remaining(created, expires, now)?;
        let mut nonce = [0u8; 16];
        SysRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| OfflineError::Entropy)?;
        let export_id = nonce.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let envelope = ExportEnvelope {
            format: FORMAT,
            version: VERSION,
            export_id,
            recipient: self.recipient,
            created_at: created,
            expires_at: expires,
            rows: self.snapshot.rows,
        };
        let bytes = Zeroizing::new(
            serde_json::to_vec_pretty(&envelope).map_err(|_| OfflineError::InvalidEnvelope)?,
        );
        if bytes.len() > MAX_DOCUMENT {
            return Err(OfflineError::Limit);
        }
        Ok(ApprovedOfflineSnapshot {
            sha256: digest(&bytes),
            bytes,
            expires_at: expires,
        })
    }
}
#[derive(Serialize)]
struct ExportEnvelope {
    format: &'static str,
    version: u32,
    export_id: String,
    recipient: String,
    created_at: u64,
    expires_at: u64,
    rows: Vec<ConnectionProjection>,
}
/// Explicitly approved offline plaintext metadata bytes. SHA-256 pins the
/// chosen disclosure; it is not a signature, encryption or proof of user
/// identity. Future destination writer must be create-only and reviewed.
pub struct ApprovedOfflineSnapshot {
    bytes: Zeroizing<Vec<u8>>,
    sha256: String,
    expires_at: u64,
}
impl ApprovedOfflineSnapshot {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireEnvelope {
    format: String,
    version: u32,
    export_id: String,
    recipient: String,
    created_at: u64,
    expires_at: u64,
    rows: Vec<WireRow>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRow {
    id: String,
    name: String,
    protocol: String,
    host: String,
    port: u16,
    username: String,
    redacted: bool,
}
/// Exact bounded document read from explicit path+digest, not a catalog.
/// Selection/launch from a copied artifact before expiry is intentionally
/// possible. There is no claim of cross-process owner revocation.
pub struct SelectedOfflineSnapshot {
    snapshot: SnapshotReview,
    created_at: u64,
    expires_at: u64,
}
impl SelectedOfflineSnapshot {
    pub fn read(path: &Path, expected_sha256: &str) -> Result<Self, OfflineError> {
        // Reject caller arguments before opening any file.
        if !lower_hex(expected_sha256, 64) {
            return Err(OfflineError::Digest);
        }
        let wire = Zeroizing::new(
            selected_file::read_regular(path, &[EXTENSION], MAX_DOCUMENT)
                .map_err(selected_error)?,
        );
        Self::parse_at(&wire, expected_sha256, wall_now()?)
    }
    fn parse_at(bytes: &[u8], expected_sha256: &str, now: Duration) -> Result<Self, OfflineError> {
        if bytes.is_empty() || bytes.len() > MAX_DOCUMENT {
            return Err(OfflineError::Limit);
        }
        if !lower_hex(expected_sha256, 64) || digest(bytes) != expected_sha256 {
            return Err(OfflineError::Digest);
        }
        let wire: WireEnvelope =
            serde_json::from_slice(bytes).map_err(|_| OfflineError::InvalidEnvelope)?;
        if wire.format != FORMAT
            || wire.version != VERSION
            || !lower_hex(&wire.export_id, 32)
            || !recipient_valid(&wire.recipient)
        {
            return Err(OfflineError::InvalidEnvelope);
        }
        remaining(wire.created_at, wire.expires_at, now)?;
        if wire.rows.is_empty() || wire.rows.len() > super::MAX_ROWS {
            return Err(OfflineError::Limit);
        }
        let mut rows = Vec::with_capacity(wire.rows.len());
        for row in wire.rows {
            if row.protocol != "ssh" || !row.redacted {
                return Err(OfflineError::InvalidEnvelope);
            }
            let projected =
                ConnectionProjection::new(row.id, row.name, row.host, row.port, row.username)
                    .map_err(|_| OfflineError::InvalidEnvelope)?;
            rows.push(projected);
        }
        let snapshot = SnapshotReview::new(rows).map_err(|_| OfflineError::InvalidEnvelope)?;
        Ok(Self {
            snapshot,
            created_at: wire.created_at,
            expires_at: wire.expires_at,
        })
    }
    /// Explicit caller launches the stdio reader for this exact artifact.
    /// Recheck precise wall time then freeze remaining monotonic lease; no
    /// re-read, reload, network, original profile resolution or grant renewal.
    pub fn into_stdio(self) -> Result<(Session, GrantOwner, Instant), OfflineError> {
        self.into_stdio_at(wall_now()?)
    }
    fn into_stdio_at(self, now: Duration) -> Result<(Session, GrantOwner, Instant), OfflineError> {
        let duration = remaining(self.created_at, self.expires_at, now)?;
        let (mut grant, owner) = self
            .snapshot
            .approve(true)
            .map_err(|_| OfflineError::InvalidEnvelope)?;
        let deadline = Instant::now() + duration;
        grant.expires = deadline;
        let mut session = Session::with_grant(grant);
        session.offline_export = true;
        Ok((session, owner, deadline))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    fn review() -> OfflineSnapshotReview {
        let row = ConnectionProjection::new(
            "fixture-a".into(),
            "Synthetic A 雪".into(),
            "fixture.invalid".into(),
            22,
            "fixture-user".into(),
        )
        .unwrap();
        OfflineSnapshotReview::new(
            SnapshotReview::new(vec![row]).unwrap(),
            "synthetic recipient".into(),
            60,
        )
        .unwrap()
    }
    #[test]
    fn explicit_review_bounds_and_exact_digest_expiry() {
        let now = Duration::from_secs(1000);
        assert!(matches!(
            review().approve_at(false, now),
            Err(OfflineError::Declined)
        ));
        let v = review();
        assert!(v.snapshot_preview().contains("Synthetic A 雪"));
        assert_eq!(v.ttl(), Duration::from_secs(60));
        let doc = v.approve_at(true, now).unwrap();
        assert_eq!(doc.expires_at(), 1060);
        let file = SelectedOfflineSnapshot::parse_at(
            doc.as_bytes(),
            doc.sha256(),
            now + Duration::from_secs(15),
        )
        .unwrap();
        let launch = now + Duration::from_secs(17) + Duration::from_millis(500);
        assert_eq!(
            remaining(1000, 1060, launch).unwrap(),
            Duration::from_millis(42500)
        );
        let (_, _, deadline) = file.into_stdio_at(launch).unwrap();
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(left <= Duration::from_millis(42500) && !left.is_zero()); // cannot renew
        assert!(matches!(
            SelectedOfflineSnapshot::parse_at(
                doc.as_bytes(),
                doc.sha256(),
                now + Duration::from_secs(60)
            ),
            Err(OfflineError::Expired)
        ));
        assert!(matches!(
            SelectedOfflineSnapshot::parse_at(
                doc.as_bytes(),
                doc.sha256(),
                now - Duration::from_secs(1)
            ),
            Err(OfflineError::Clock)
        ));
        let mut changed = doc.as_bytes().to_vec();
        changed.push(b' ');
        assert!(matches!(
            SelectedOfflineSnapshot::parse_at(&changed, doc.sha256(), now),
            Err(OfflineError::Digest)
        ));
        let row = ConnectionProjection::new(
            "id".into(),
            "A".into(),
            "fixture.invalid".into(),
            22,
            "user".into(),
        )
        .unwrap();
        assert!(matches!(
            OfflineSnapshotReview::new(
                SnapshotReview::new(vec![row]).unwrap(),
                "recipient".into(),
                601
            ),
            Err(OfflineError::InvalidReview)
        ));
    }
    #[test]
    fn strict_envelope_and_projection_no_arbitrary_fields_or_duplicate_ids() {
        let now = Duration::from_secs(1000);
        let doc = review().approve_at(true, now).unwrap();
        let v: Value = serde_json::from_slice(doc.as_bytes()).unwrap();
        let mut bads = Vec::new();
        let mut x = v.clone();
        x["version"] = json!(2);
        bads.push(x);
        let mut x = v.clone();
        x["rows"][0]["private_key_path"] = json!("SYNTHETIC_SECRET");
        bads.push(x);
        let mut x = v.clone();
        x["rows"][0]["redacted"] = json!(false);
        bads.push(x);
        let mut x = v.clone();
        x["rows"][0]["protocol"] = json!("rdp");
        bads.push(x);
        let mut x = v.clone();
        x["rows"][0]["host"] = json!("user@host");
        bads.push(x);
        let mut x = v.clone();
        x["expires_at"] = json!(9999999);
        bads.push(x);
        let mut x = v.clone();
        x["rows"] = json!([v["rows"][0].clone(), v["rows"][0].clone()]);
        bads.push(x);
        for x in bads {
            let bytes = serde_json::to_vec(&x).unwrap();
            assert!(SelectedOfflineSnapshot::parse_at(&bytes, &digest(&bytes), now).is_err());
        }
        let duplicate = format!(
            "{{\"format\":\"wrong\",{}",
            String::from_utf8(doc.as_bytes().to_vec())
                .unwrap()
                .trim_start_matches('{')
        );
        let bytes = duplicate.as_bytes();
        assert!(SelectedOfflineSnapshot::parse_at(bytes, &digest(bytes), now).is_err());
    }
    #[test]
    fn reader_rechecks_expiry_at_launch_and_bounded_user_selected_file() {
        let d = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let root = d.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = d.path().to_path_buf();
        let path = root.join("snapshot.nxpmcp");
        let doc = review().approve(true).unwrap();
        std::fs::write(&path, doc.as_bytes()).unwrap();
        let read = SelectedOfflineSnapshot::read(&path, doc.sha256()).unwrap();
        assert!(matches!(
            read.into_stdio_at(Duration::from_secs(doc.expires_at())),
            Err(OfflineError::Expired)
        ));
        assert!(matches!(
            SelectedOfflineSnapshot::read(&path, "NOT_DIGEST"),
            Err(OfflineError::Digest)
        ));
        let wrong = root.join("snapshot.json");
        std::fs::write(&wrong, doc.as_bytes()).unwrap();
        assert!(SelectedOfflineSnapshot::read(&wrong, doc.sha256()).is_err());
        let big = root.join("large.nxpmcp");
        std::fs::write(&big, vec![b'x'; MAX_DOCUMENT + 1]).unwrap();
        assert!(matches!(
            SelectedOfflineSnapshot::read(&big, &"0".repeat(64)),
            Err(OfflineError::Limit)
        ));
        #[cfg(unix)]
        {
            let link = root.join("link.nxpmcp");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(SelectedOfflineSnapshot::read(&link, doc.sha256()).is_err());
        }
    }
}
