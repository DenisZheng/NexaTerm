//! Two-phase bounded SFTP tree removal. No shell, link following, or retry.
//! SFTP v3 has no atomic compare-and-remove operation: these pathname/metadata
//! checks reject observed changes, but cannot prove inode identity against races.
use super::{
    Entry, Error, FileAttributes, Reply, Sftp, StatusCode, canonical_path, canonicalize,
    child_path, open_cancellable, poll_response, remote_file_path,
    tree_manifest::{TreeManifest, discover},
    valid_leaf,
};
use russh::client;
use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const PLAN_TTL: Duration = Duration::from_secs(120);
const PLAN_SCAN_LIMIT: Duration = Duration::from_secs(120);
const EXEC_LIMIT: Duration = Duration::from_secs(300);
const CHECK_LIMIT: Duration = Duration::from_secs(45);
const MUTATION_LIMIT: Duration = Duration::from_secs(30);
const CHANGED: &str = "远端目录树或属性已变化；停止，未发送余项。";
const CANCELLED: &str = "已取消，未发送余项。";
const EXPIRED: &str = "目录清单已过期，请重新检查并确认。";
const LOST: &str = "连接已结束，未发送余项。";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeDeleteItem {
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeDeleteReceipt {
    Waiting,
    Publishing,
    Complete,
    Rejected(String),
    Unknown,
    NotSent(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeDeletePhase {
    Queued,
    Rechecking,
    Running,
    Finished,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeDeleteStatus {
    pub phase: TreeDeletePhase,
    pub receipts: Vec<TreeDeleteReceipt>,
    pub stop_reason: Option<String>,
}

impl TreeDeleteStatus {
    fn finish_unsent(&mut self, reason: &str) {
        for receipt in &mut self.receipts {
            if *receipt == TreeDeleteReceipt::Waiting {
                *receipt = TreeDeleteReceipt::NotSent(reason.into());
            }
        }
        self.phase = TreeDeletePhase::Finished;
        self.stop_reason = Some(reason.into());
    }
}

/// Opaque, one-use plan. A different Client (including a reconnect) cannot
/// submit it. UI may review exactly these paths before consuming it.
pub struct TreeDeletePlan {
    owner: Arc<()>,
    directory: String,
    root: Entry,
    parent: Stamp,
    nodes: BTreeMap<String, Stamp>,
    items: Arc<[TreeDeleteItem]>,
    bytes: u64,
    expires: Instant,
}

impl TreeDeletePlan {
    pub fn root(&self) -> &str {
        &self.root.path
    }
    pub fn items(&self) -> &[TreeDeleteItem] {
        &self.items
    }
    pub fn total_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }
}

pub struct TreeDeletePlanTask {
    response: Option<oneshot::Receiver<Reply<TreeDeletePlan>>>,
    stop: CancellationToken,
}

impl TreeDeletePlanTask {
    pub fn poll(&mut self) -> Option<Reply<TreeDeletePlan>> {
        if self.stop.is_cancelled() {
            return self.response.take().map(|_| Err(CANCELLED.into()));
        }
        poll_response(&mut self.response, LOST)
    }

    pub fn cancel(&self) {
        self.stop.cancel();
    }
}
impl Drop for TreeDeletePlanTask {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct TreeDeleteTask {
    items: Arc<[TreeDeleteItem]>,
    state: watch::Receiver<TreeDeleteStatus>,
    stop: CancellationToken,
}

impl TreeDeleteTask {
    pub fn items(&self) -> &[TreeDeleteItem] {
        &self.items
    }

    pub fn state(&self) -> TreeDeleteStatus {
        let current = self.state.borrow();
        let mut status = current.clone();
        // Hold the watch read lock while checking sender closure so a newer
        // terminal receipt cannot be lost between reading and observing closure.
        if self.state.has_changed().is_err() && status.phase != TreeDeletePhase::Finished {
            for receipt in &mut status.receipts {
                if *receipt == TreeDeleteReceipt::Publishing {
                    *receipt = TreeDeleteReceipt::Unknown;
                }
            }
            status.finish_unsent(LOST);
        }
        status
    }

    /// Stops before a subsequent publication. Does not revoke or relabel a
    /// mutation already sent; the actual status or Unknown still wins.
    pub fn cancel_remaining(&self) {
        let _current = self.state.borrow();
        self.stop.cancel();
    }
}
impl Drop for TreeDeleteTask {
    fn drop(&mut self) {
        self.cancel_remaining();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    mode: u32,
    uid: Option<u32>,
    gid: Option<u32>,
    modified: u32,
    size: Option<u64>,
    is_dir: bool,
}

impl Stamp {
    fn from_attrs(attrs: &FileAttributes) -> Reply<Self> {
        let kind = attrs.file_type();
        let is_dir = kind.is_dir();
        if !is_dir && !kind.is_file() {
            return Err(CHANGED.into());
        }
        Ok(Self {
            mode: attrs.permissions.ok_or(CHANGED)?,
            uid: attrs.uid,
            gid: attrs.gid,
            modified: attrs.mtime.ok_or("服务器未提供可复核的修改时间。")?,
            size: if is_dir {
                None
            } else {
                Some(attrs.size.ok_or("服务器未提供可复核的文件大小。")?)
            },
            is_dir,
        })
    }

    // Only the directly changed parent can have a new mtime after one
    // confirmed child removal. Its other attributes may not change.
    fn same_directory_metadata(&self, new: &Self) -> bool {
        self.is_dir
            && new.is_dir
            && self.mode == new.mode
            && self.uid == new.uid
            && self.gid == new.gid
    }

    fn matches_listing(&self, attrs: &FileAttributes) -> bool {
        let kind = attrs.file_type();
        (if self.is_dir {
            kind.is_dir()
        } else {
            kind.is_file()
        }) && attrs.permissions.is_none_or(|m| m == self.mode)
            && attrs.uid.is_none_or(|u| Some(u) == self.uid)
            && attrs.gid.is_none_or(|g| Some(g) == self.gid)
            && attrs.mtime.is_none_or(|t| t == self.modified)
            && (self.is_dir || attrs.size.is_none_or(|size| Some(size) == self.size))
    }
}

struct ReviewedNodes {
    nodes: BTreeMap<String, Stamp>,
    items: Vec<TreeDeleteItem>,
    bytes: u64,
}

struct Scan {
    parent: Stamp,
    reviewed: ReviewedNodes,
}

fn plan_nodes(manifest: TreeManifest) -> Reply<ReviewedNodes> {
    let mut nodes = BTreeMap::new();
    for dir in manifest.dirs {
        if nodes
            .insert(dir.remote, Stamp::from_attrs(&dir.attrs)?)
            .is_some()
        {
            return Err(CHANGED.into());
        }
    }
    for file in manifest.files {
        if nodes
            .insert(file.remote, Stamp::from_attrs(&file.attrs)?)
            .is_some()
        {
            return Err(CHANGED.into());
        }
    }
    let mut items: Vec<_> = nodes
        .iter()
        .map(|(path, stamp)| TreeDeleteItem {
            path: path.clone(),
            is_dir: stamp.is_dir,
            size: stamp.size,
        })
        .collect();
    // Files are independent leaves; all directories follow all files, deepest
    // first, and root last. Equal-depth paths use a stable exact lexical order.
    items.sort_by(|a, b| {
        a.is_dir
            .cmp(&b.is_dir)
            .then_with(|| {
                if a.is_dir {
                    b.path
                        .bytes()
                        .filter(|&c| c == b'/')
                        .count()
                        .cmp(&a.path.bytes().filter(|&c| c == b'/').count())
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(ReviewedNodes {
        nodes,
        items,
        bytes: manifest.total_bytes,
    })
}

async fn checked<T>(stop: &CancellationToken, work: impl Future<Output = Reply<T>>) -> Reply<T> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(CANCELLED.into()),
        result = timeout(CHECK_LIMIT, work) => result.unwrap_or(Err("目录删除复核超时。".into())),
    }
}

async fn named(sftp: &Sftp, path: &str) -> Reply<Stamp> {
    Stamp::from_attrs(&sftp.lstat(path).await.map_err(|_| CHANGED)?.attrs)
}

async fn directory_stamp(sftp: &Sftp, path: &str) -> Reply<Stamp> {
    let stamp = named(sftp, path).await?;
    if !stamp.is_dir || canonicalize(sftp, path).await? != path {
        return Err(CHANGED.into());
    }
    Ok(stamp)
}

fn root_valid(directory: &str, root: &Entry) -> bool {
    canonical_path(directory)
        && root.path != "/"
        && root.allows_delete()
        && root.is_dir
        && root.modified.is_some()
        && root.path == child_path(directory, &root.name)
}

async fn scan(sftp: &Sftp, directory: &str, root: &Entry, stop: &CancellationToken) -> Reply<Scan> {
    timeout(PLAN_SCAN_LIMIT, async {
        let parent = checked(stop, directory_stamp(sftp, directory)).await?;
        let reviewed = plan_nodes(discover(sftp, &root.path, stop).await?)?;
        let root_stamp = reviewed.nodes.get(&root.path).ok_or(CHANGED)?;
        if !root_stamp.is_dir
            || Some(root_stamp.modified) != root.modified
            || checked(stop, directory_stamp(sftp, directory)).await? != parent
        {
            return Err(CHANGED.into());
        }
        Ok(Scan { parent, reviewed })
    })
    .await
    .unwrap_or_else(|_| Err("目录清单复核超时。".into()))
}

pub(super) struct PlanRequest {
    directory: String,
    root: Entry,
    owner: Arc<()>,
    reply: oneshot::Sender<Reply<TreeDeletePlan>>,
    stop: CancellationToken,
}

impl PlanRequest {
    pub(super) fn new(
        directory: &str,
        root: &Entry,
        owner: Arc<()>,
        stop: CancellationToken,
    ) -> Reply<(Self, TreeDeletePlanTask)> {
        if !root_valid(directory, root) {
            return Err("请选择当前目录中属性明确的普通子目录。".into());
        }
        let (reply, response) = oneshot::channel();
        Ok((
            Self {
                directory: directory.into(),
                root: root.clone(),
                owner,
                reply,
                stop: stop.clone(),
            },
            TreeDeletePlanTask {
                response: Some(response),
                stop,
            },
        ))
    }

    pub(super) async fn run<H: client::Handler>(self, ssh: &client::Handle<H>) {
        let Self {
            directory,
            root,
            owner,
            reply,
            stop,
        } = self;
        if reply.is_closed() || stop.is_cancelled() {
            return;
        }
        let result = async {
            let sftp = open_cancellable(ssh, Some(&stop)).await?;
            let Scan {
                parent,
                reviewed:
                    ReviewedNodes {
                        nodes,
                        items,
                        bytes,
                    },
            } = scan(&sftp, &directory, &root, &stop).await?;
            if stop.is_cancelled() {
                return Err(CANCELLED.into());
            }
            Ok(TreeDeletePlan {
                owner,
                directory,
                root,
                parent,
                nodes,
                items: items.into(),
                bytes,
                expires: Instant::now() + PLAN_TTL,
            })
        }
        .await;
        let _ = reply.send(result);
    }
}

pub(super) struct TreeDelete {
    plan: TreeDeletePlan,
    state: watch::Sender<TreeDeleteStatus>,
    stop: CancellationToken,
}

impl TreeDelete {
    pub(super) fn new(
        plan: TreeDeletePlan,
        owner: &Arc<()>,
        stop: CancellationToken,
    ) -> Reply<(Self, TreeDeleteTask)> {
        if !Arc::ptr_eq(&plan.owner, owner) {
            return Err("清单不属于当前连接。".into());
        }
        if plan.expired() {
            return Err(EXPIRED.into());
        }
        let items = plan.items.clone();
        let (state, events) = watch::channel(TreeDeleteStatus {
            phase: TreeDeletePhase::Queued,
            receipts: vec![TreeDeleteReceipt::Waiting; items.len()],
            stop_reason: None,
        });
        Ok((
            Self {
                plan,
                state,
                stop: stop.clone(),
            },
            TreeDeleteTask {
                items,
                state: events,
                stop,
            },
        ))
    }

    pub(super) async fn run<H: client::Handler>(self, ssh: &client::Handle<H>) {
        let result = self.execute(ssh).await;
        self.state.send_modify(|s| match result {
            Ok(()) => {
                s.phase = TreeDeletePhase::Finished;
            }
            Err(reason) => s.finish_unsent(&reason),
        });
    }

    async fn execute<H: client::Handler>(&self, ssh: &client::Handle<H>) -> Reply<()> {
        if self.stop.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if self.plan.expired() {
            return Err(EXPIRED.into());
        }
        self.state
            .send_modify(|s| s.phase = TreeDeletePhase::Rechecking);
        let sftp = open_cancellable(ssh, Some(&self.stop)).await?;
        let Scan {
            parent,
            reviewed:
                ReviewedNodes {
                    nodes: mut remaining,
                    items,
                    bytes,
                },
        } = scan(&sftp, &self.plan.directory, &self.plan.root, &self.stop).await?;
        if parent != self.plan.parent
            || remaining != self.plan.nodes
            || items.as_slice() != self.plan.items.as_ref()
            || bytes != self.plan.bytes
        {
            return Err(CHANGED.into());
        }
        self.state
            .send_modify(|s| s.phase = TreeDeletePhase::Running);
        let deadline = Instant::now() + EXEC_LIMIT;
        for (index, item) in self.plan.items.iter().enumerate() {
            if self.stop.is_cancelled() {
                return Err(CANCELLED.into());
            }
            if Instant::now() >= deadline {
                return Err("目录删除时间上限，余项未发送。".into());
            }
            let result = checked(&self.stop, self.verify_before(&sftp, &remaining, item)).await;
            if let Err(reason) = result {
                if !self.stop.is_cancelled() {
                    self.receipt(index, TreeDeleteReceipt::NotSent(reason.clone()));
                }
                return Err(reason);
            }
            if Instant::now() >= deadline {
                return Err("目录删除时间上限，余项未发送。".into());
            }
            // Serialize cancellation with the publication state, then always
            // await the mutation status (or Unknown); no cancel-select here.
            if !self.state.send_if_modified(|s| {
                if self.stop.is_cancelled() {
                    return false;
                }
                s.receipts[index] = TreeDeleteReceipt::Publishing;
                true
            }) {
                return Err(CANCELLED.into());
            }
            let result = timeout(MUTATION_LIMIT, async {
                if item.is_dir {
                    sftp.rmdir(&item.path).await
                } else {
                    sftp.remove(&item.path).await
                }
            })
            .await;
            let receipt = match result {
                Ok(Ok(_)) => TreeDeleteReceipt::Complete,
                Ok(Err(Error::Status(status)))
                    if matches!(
                        status.status_code,
                        StatusCode::Failure
                            | StatusCode::PermissionDenied
                            | StatusCode::OpUnsupported
                            | StatusCode::NoSuchFile
                    ) =>
                {
                    TreeDeleteReceipt::Rejected("服务器拒绝删除。".into())
                }
                _ => TreeDeleteReceipt::Unknown,
            };
            self.receipt(index, receipt.clone());
            if receipt != TreeDeleteReceipt::Complete {
                return Err("前一项未获确认成功；余项未发送。".into());
            }
            remaining.remove(&item.path).ok_or(CHANGED)?;
            if index + 1 == self.plan.items.len() {
                return Ok(());
            }
            if self.stop.is_cancelled() {
                return Err(CANCELLED.into());
            }
            let parent_path = remote_file_path(&item.path).ok_or(CHANGED)?;
            // Parent belongs to the reviewed tree unless root itself was just
            // deleted (which is always the final step).
            let old = remaining.get(parent_path).ok_or(CHANGED)?.clone();
            let new = checked(&self.stop, async {
                let outer = remote_file_path(parent_path).ok_or(CHANGED)?;
                self.verify_ancestors(&sftp, &remaining, outer).await?;
                let new = directory_stamp(&sftp, parent_path).await?;
                if !old.same_directory_metadata(&new) {
                    return Err(CHANGED.into());
                }
                check_children(&sftp, parent_path, &new, &remaining).await?;
                Ok(new)
            })
            .await?;
            remaining.insert(parent_path.into(), new);
        }
        Err(CHANGED.into())
    }

    fn receipt(&self, index: usize, receipt: TreeDeleteReceipt) {
        self.state.send_modify(|s| s.receipts[index] = receipt);
    }

    async fn verify_ancestors(
        &self,
        sftp: &Sftp,
        remaining: &BTreeMap<String, Stamp>,
        directory: &str,
    ) -> Reply<()> {
        if directory_stamp(sftp, &self.plan.directory).await? != self.plan.parent {
            return Err(CHANGED.into());
        }
        // Visit ancestors from the reviewed root downward, not deepest first:
        // do not probe a descendant through an already-observed stable alias.
        let mut ancestors = Vec::new();
        let mut current = directory;
        while current != self.plan.directory {
            ancestors.push(current);
            current = remote_file_path(current).ok_or(CHANGED)?;
        }
        for path in ancestors.into_iter().rev() {
            let expected = remaining.get(path).ok_or(CHANGED)?;
            if &directory_stamp(sftp, path).await? != expected {
                return Err(CHANGED.into());
            }
        }
        Ok(())
    }

    async fn verify_before(
        &self,
        sftp: &Sftp,
        remaining: &BTreeMap<String, Stamp>,
        item: &TreeDeleteItem,
    ) -> Reply<()> {
        let parent = remote_file_path(&item.path).ok_or(CHANGED)?;
        self.verify_ancestors(sftp, remaining, parent).await?;
        if let Some(parent_stamp) = remaining.get(parent) {
            check_children(sftp, parent, parent_stamp, remaining).await?;
        }
        let expected = remaining.get(&item.path).ok_or(CHANGED)?;
        if item.is_dir {
            if &directory_stamp(sftp, &item.path).await? != expected {
                return Err(CHANGED.into());
            }
            // RMDIR only after all reviewed descendants have settled. Unexpected
            // entries are never removed; the server independently checks empty.
            if remaining
                .keys()
                .any(|p| remote_file_path(p) == Some(item.path.as_str()))
            {
                return Err(CHANGED.into());
            }
            check_children(sftp, &item.path, expected, remaining).await?;
        } else if &named(sftp, &item.path).await? != expected {
            return Err(CHANGED.into());
        }
        // Narrow the final parent alias window. SFTP cannot make this atomic.
        let parent_stamp = remaining.get(parent).unwrap_or(&self.plan.parent);
        if &directory_stamp(sftp, parent).await? != parent_stamp {
            return Err(CHANGED.into());
        }
        Ok(())
    }
}

// Compare one directory's complete direct children against only the expected
// remaining reviewed paths. No newly discovered child is added to the plan.
async fn check_children(
    sftp: &Sftp,
    directory: &str,
    stamp: &Stamp,
    remaining: &BTreeMap<String, Stamp>,
) -> Reply<()> {
    if &directory_stamp(sftp, directory).await? != stamp {
        return Err(CHANGED.into());
    }
    let mut expected: BTreeMap<_, _> = remaining
        .iter()
        .filter(|(p, _)| remote_file_path(p) == Some(directory))
        .map(|(p, s)| (p.as_str(), s))
        .collect();
    let handle = sftp.opendir(directory).await.map_err(|_| CHANGED)?.handle;
    let mut reserved = HashSet::new();
    loop {
        let batch = match sftp.readdir(&handle).await {
            Ok(names) if !names.files.is_empty() => names.files,
            Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
            _ => return Err(CHANGED.into()),
        };
        for row in batch {
            if matches!(row.filename.as_str(), "." | "..") {
                if !reserved.insert(row.filename) {
                    return Err(CHANGED.into());
                }
                continue;
            }
            if !valid_leaf(&row.filename) {
                return Err(CHANGED.into());
            }
            let p = child_path(directory, &row.filename);
            let child = expected.remove(p.as_str()).ok_or(CHANGED)?;
            if !child.matches_listing(&row.attrs) {
                return Err(CHANGED.into());
            }
        }
    }
    sftp.close(handle).await.map_err(|_| CHANGED)?;
    if !expected.is_empty() || &directory_stamp(sftp, directory).await? != stamp {
        return Err(CHANGED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opaque_plan_owner_and_expiry_are_validated_before_any_job() {
        let owner = Arc::new(());
        let make = |expires| TreeDeletePlan {
            owner: owner.clone(),
            directory: "/delete".into(),
            root: Entry {
                name: "tree".into(),
                path: "/delete/tree".into(),
                is_dir: true,
                is_regular: false,
                size: None,
                modified: Some(42),
            },
            parent: Stamp {
                mode: 0o40755,
                uid: Some(1),
                gid: Some(1),
                modified: 42,
                size: None,
                is_dir: true,
            },
            nodes: BTreeMap::new(),
            items: Vec::<TreeDeleteItem>::new().into(),
            bytes: 0,
            expires,
        };
        assert!(
            TreeDelete::new(
                make(Instant::now() + PLAN_TTL),
                &Arc::new(()),
                CancellationToken::new()
            )
            .is_err()
        );
        assert!(
            TreeDelete::new(
                make(Instant::now() - Duration::from_secs(1)),
                &owner,
                CancellationToken::new()
            )
            .is_err()
        );
    }

    #[test]
    fn dropped_worker_preserves_confirmed_prefix_and_marks_only_publishing_unknown() {
        let (sender, state) = watch::channel(TreeDeleteStatus {
            phase: TreeDeletePhase::Running,
            receipts: vec![
                TreeDeleteReceipt::Complete,
                TreeDeleteReceipt::Publishing,
                TreeDeleteReceipt::Waiting,
            ],
            stop_reason: None,
        });
        let task = TreeDeleteTask {
            items: Vec::<TreeDeleteItem>::new().into(),
            state,
            stop: CancellationToken::new(),
        };
        drop(sender);
        let result = task.state();
        assert_eq!(result.phase, TreeDeletePhase::Finished);
        assert_eq!(result.receipts[0], TreeDeleteReceipt::Complete);
        assert_eq!(result.receipts[1], TreeDeleteReceipt::Unknown);
        assert!(matches!(result.receipts[2], TreeDeleteReceipt::NotSent(_)));
    }
}
