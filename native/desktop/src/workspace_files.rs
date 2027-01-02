use crate::localization::{self as i18n, FileText, UiMessage as M, file_text, tr};
use gpui_kit::prelude::FluentBuilder;
use session_core::profiles::ui_preferences::Locale;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
        checkbox::Checkbox,
        input::{Input, InputState},
        menu::{ContextMenuExt, PopupMenuItem},
    },
    *,
};
use session_core::sftp::{
    ChangeState, ChangeTask, DOWNLOAD_BATCH_MAX, Entry, ListTask, Listing, RemoteDownloadStamp,
    TextTask, UploadState, UploadTask,
};

mod batch_delete;
mod comparison;
mod delete_prompt;
#[cfg(windows)]
mod external_copy;
mod follow_policy;
mod properties;
mod recursive_delete;
mod retry_transfer;
mod transfer_policy;
mod upload_selection;
use batch_delete::{BatchPrompt, DeleteBatch, receipt_action_live, receipt_label};
use comparison::ComparePrompt;
use delete_prompt::{DeletePrompt, delete_path_label};
use follow_policy::{FollowPolicy, FollowTarget};
use properties::PropertiesPrompt;
use recursive_delete::TreeDeleteUi;
pub(crate) use retry_transfer::TransferRetryPrompt;
use transfer_policy::{Action, Direction, Lane, Phase, Row, next_action, prune_for_admission};
use upload_selection::{SelectionKind, UploadSelection, classify_selection};

use crate::{ssh_view::SshView, workspace::Workspace, workspace_editor::Document};

const ROWS_PER_PAGE: usize = 200;
const MAX_TRANSFER_ROWS: usize = 128;
const UPLOAD_SELECTION_MAX: usize = 32;
const CWD_STARTUP_UI_LIMIT: Duration = Duration::from_secs(10);
const FOLLOW_MIN_INTERVAL: Duration = Duration::from_millis(300);

fn page_count(length: usize) -> usize {
    length.div_ceil(ROWS_PER_PAGE).max(1)
}

pub(crate) struct FileState {
    generation: Option<u64>,
    revision: u64,
    initial: Option<String>,
    jump: Entity<InputState>,
    listing: Option<Listing>,
    listing_version: u64,
    page: usize,
    pending: Option<ListTask>,
    cwd_report: Option<Arc<str>>,
    cwd_startup_until: Option<Instant>,
    cwd_probe: Option<CwdProbe>,
    cwd_error: Option<String>,
    follow: FollowPolicy,
    next_follow: Option<Instant>,
    batch: Option<BatchSelection>,
    refresh_after: HashSet<String>,
    error: Option<String>,
    drop_notice: Option<String>,
    editor_notice: Option<String>,
    change_draft: Option<ChangeDraft>,
    delete_prompt: Option<DeletePrompt<FileTicket>>,
    batch_delete_prompt: Option<BatchPrompt>,
    delete_batch: Option<DeleteBatch>,
    batch_delete_report: Option<DeleteBatch>,
    tree_delete: Option<TreeDeleteUi>,
    next_delete_id: u64,
    properties: Option<PropertiesPrompt<FileTicket>>,
    next_properties_id: u64,
    comparison: Option<ComparePrompt>,
    next_comparison_id: u64,
    change: Option<PendingChange>,
    next_change_id: u64,
    change_notice: Option<ChangeNotice>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileTicket {
    owner: EntityId,
    context: u64,
    generation: u64,
    revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EditorLocationTicket {
    owner: EntityId,
    document: EntityId,
    presentation: u64,
    generation: u64,
    path: String,
}

struct BatchSelection {
    ticket: FileTicket,
    paths: HashSet<String>,
}

struct CwdProbe {
    ticket: FileTicket,
    reason: CwdReason,
    work: ListTask,
}

enum CwdReason {
    Startup(Instant),
    Manual,
    Follow(FollowTarget),
}

fn apply_cwd_listing(
    current: &mut Option<Listing>,
    page: &mut usize,
    revision: &mut u64,
    listing: Listing,
) -> bool {
    // Inspect the canonical SFTP path only after REALPATH and complete listing.
    // Refresh remains an explicit Files action, not a side effect of a CWD hint.
    if current.as_ref().is_some_and(|old| old.path == listing.path) {
        return false;
    }
    *current = Some(listing);
    *page = 0;
    *revision += 1;
    true
}

struct ChangeDraft {
    ticket: FileTicket,
    directory: String,
    intent: ChangeIntent,
    input: Entity<InputState>,
}

enum ChangeIntent {
    NewFolder,
    NewFile,
    Rename(String),
}

#[derive(Clone)]
enum ChangeTarget {
    Delete(String),
    CreateFile(String),
}

struct PendingChange {
    id: u64,
    generation: u64,
    directory: String,
    target: Option<ChangeTarget>,
    task: ChangeTask,
}

impl PendingChange {
    fn receipt(&self, generation: Option<u64>) -> Option<(ChangeNotice, bool)> {
        terminal_change_receipt(
            self.task.state(),
            self.id,
            self.generation,
            generation,
            &self.directory,
            &self.target,
        )
    }
}

fn terminal_change_receipt(
    state: ChangeState,
    id: u64,
    origin: u64,
    current: Option<u64>,
    directory: &str,
    target: &Option<ChangeTarget>,
) -> Option<(ChangeNotice, bool)> {
    let old = current != Some(origin);
    let prefix = if old { "上一连接代次 " } else { "" };
    let location = delete_path_label(directory);
    let (notice, refresh) = match state {
        ChangeState::Queued | ChangeState::Publishing => return None,
        ChangeState::Complete => (
            ChangeNotice::Localized {
                zh: format!("{prefix}远端操作在 {location} 确认完成。"),
                en: format!(
                    "{}Remote operation at {location} confirmed complete.",
                    if old {
                        "Previous connection generation: "
                    } else {
                        ""
                    }
                ),
            },
            !old,
        ),
        ChangeState::Cancelled => (
            ChangeNotice::Localized {
                zh: format!("{prefix}远端操作在 {location} 发布前已取消。"),
                en: format!(
                    "{}Remote operation at {location} cancelled before publication.",
                    if old {
                        "Previous connection generation: "
                    } else {
                        ""
                    }
                ),
            },
            false,
        ),
        ChangeState::Rejected(error) => (
            ChangeNotice::Localized {
                zh: format!("{prefix}远端操作在 {location} 被拒绝：{error}"),
                en: format!(
                    "{}Remote operation at {location} rejected: {error}",
                    if old {
                        "Previous connection generation: "
                    } else {
                        ""
                    }
                ),
            },
            false,
        ),
        ChangeState::Unknown => (
            ChangeNotice::Unknown {
                id,
                directory: directory.to_owned(),
                target: target.clone(),
            },
            false,
        ),
    };
    Some((notice, refresh))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteChangeBarrier {
    Pending,
    Unknown,
    BatchReceipt,
    TreeReceipt,
}

enum ChangeNotice {
    Message(String),
    Localized {
        en: String,
        zh: String,
    },
    Unknown {
        id: u64,
        directory: String,
        target: Option<ChangeTarget>,
    },
}

impl ChangeNotice {
    #[cfg(test)]
    fn text(&self) -> String {
        self.localized_text(Locale::SimplifiedChinese)
    }
    fn localized_text(&self, locale: Locale) -> String {
        match self {
            Self::Message(message) => message.clone(),
            Self::Localized { en, zh } => match locale {
                Locale::English => en.clone(),
                Locale::SimplifiedChinese => zh.clone(),
            },
            Self::Unknown {
                directory, target, ..
            } => {
                let action = match (target, locale) {
                    (Some(ChangeTarget::Delete(path)), Locale::English) => {
                        format!("deletion of {}", delete_path_label(path))
                    }
                    (Some(ChangeTarget::Delete(path)), Locale::SimplifiedChinese) => {
                        format!("删除{}", delete_path_label(path))
                    }
                    (Some(ChangeTarget::CreateFile(path)), Locale::English) => {
                        format!("creation of {}", delete_path_label(path))
                    }
                    (Some(ChangeTarget::CreateFile(path)), Locale::SimplifiedChinese) => {
                        format!("创建{}", delete_path_label(path))
                    }
                    (None, Locale::English) => "remote operation".into(),
                    (None, Locale::SimplifiedChinese) => "远端操作".into(),
                };
                match locale {
                    Locale::English => format!(
                        "Previous {action} was not confirmed. Refresh {} to verify; no automatic retry.",
                        delete_path_label(directory)
                    ),
                    Locale::SimplifiedChinese => format!(
                        "先前未收到{action}确认，请刷新 {} 核对；不会自动重试。",
                        delete_path_label(directory)
                    ),
                }
            }
        }
    }
}

fn clear_exact_unknown_notice(notice: &mut Option<ChangeNotice>, id: u64) -> bool {
    if matches!(notice.as_ref(), Some(ChangeNotice::Unknown { id: current, .. }) if *current == id)
    {
        *notice = None;
        true
    } else {
        false
    }
}

pub(crate) struct PendingEditor {
    ticket: FileTicket,
    path: String,
    work: TextTask,
}

impl PendingEditor {
    pub(crate) fn owner(&self) -> EntityId {
        self.ticket.owner
    }
}

impl FileState {
    pub(crate) fn new(initial: Option<String>, jump: Entity<InputState>) -> Self {
        Self {
            generation: None,
            revision: 0,
            initial,
            jump,
            listing: None,
            listing_version: 0,
            page: 0,
            pending: None,
            cwd_report: None,
            cwd_startup_until: None,
            cwd_probe: None,
            cwd_error: None,
            follow: FollowPolicy::default(),
            next_follow: None,
            batch: None,
            refresh_after: HashSet::new(),
            error: None,
            drop_notice: None,
            editor_notice: None,
            change_draft: None,
            delete_prompt: None,
            batch_delete_prompt: None,
            delete_batch: None,
            batch_delete_report: None,
            tree_delete: None,
            next_delete_id: 0,
            properties: None,
            next_properties_id: 0,
            comparison: None,
            next_comparison_id: 0,
            change: None,
            next_change_id: 0,
            change_notice: None,
        }
    }

    pub(crate) fn remote_change_barrier(&self) -> Option<RemoteChangeBarrier> {
        // Keep guarding even a terminal task until poll_files has recorded its
        // outcome; auto-close must not race ahead and drop an unknown result.
        if self.change.is_some()
            || self.delete_batch.is_some()
            || self
                .tree_delete
                .as_ref()
                .is_some_and(TreeDeleteUi::is_running)
        {
            Some(RemoteChangeBarrier::Pending)
        } else if self
            .tree_delete
            .as_ref()
            .is_some_and(TreeDeleteUi::is_report)
        {
            Some(RemoteChangeBarrier::TreeReceipt)
        } else if self
            .batch_delete_report
            .as_ref()
            .is_some_and(|batch| batch.needs_review())
        {
            Some(RemoteChangeBarrier::BatchReceipt)
        } else if matches!(self.change_notice, Some(ChangeNotice::Unknown { .. })) {
            Some(RemoteChangeBarrier::Unknown)
        } else {
            None
        }
    }

    pub(crate) fn stop_delete_batch_tail(&mut self) {
        self.retire_tree_delete();
        if let Some(batch) = &mut self.delete_batch {
            batch
                .state
                .stop_tail("用户请求关闭有关窗格或窗口；余项未发送。");
        }
    }

    pub(crate) fn unknown_change_id(&self) -> Option<u64> {
        if self.remote_change_barrier() != Some(RemoteChangeBarrier::Unknown) {
            return None;
        }
        match self.change_notice.as_ref()? {
            ChangeNotice::Unknown { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn acknowledge_remote_change(&mut self, id: u64) {
        if self.unknown_change_id() == Some(id) {
            clear_exact_unknown_notice(&mut self.change_notice, id);
        }
    }

    pub(crate) fn retire_tree_delete(&mut self) {
        TreeDeleteUi::retire(&mut self.tree_delete);
    }

    fn destructive_busy(&self) -> bool {
        self.tree_delete.is_some() || self.remote_change_barrier().is_some()
    }

    fn reset(&mut self, generation: Option<u64>) {
        self.retire_tree_delete();
        self.generation = generation;
        self.cwd_report = None;
        self.cwd_startup_until = (generation.is_some() && self.initial.is_none())
            .then(|| Instant::now() + CWD_STARTUP_UI_LIMIT);
        self.cwd_probe = None;
        self.cwd_error = None;
        self.follow.reset(generation);
        self.next_follow = None;
        self.batch = None;
        self.change_draft = None;
        self.delete_prompt = None;
        self.batch_delete_prompt = None;
        if let Some(batch) = &mut self.delete_batch {
            batch.state.stop_tail("连接代次已变化；未派发项停止。");
        }
        self.properties = None;
        self.comparison = None;
        // The generation's worker owns any accepted ChangeTask until its
        // actual terminal state. Keep the old receiver and any already
        // recorded receipt through reset; no synthetic Unknown or refresh
        // of a new generation.
        self.revision += 1;
        self.pending = None;
        self.refresh_after.clear();
        self.listing = None;
        self.page = 0;
        self.error = None;
        self.drop_notice = None;
        self.editor_notice = None;
    }

    fn cwd_idle(&self) -> bool {
        self.pending.is_none()
            && self.refresh_after.is_empty()
            && self.change_draft.is_none()
            && self.delete_prompt.is_none()
            && self.batch_delete_prompt.is_none()
            && !self.destructive_busy()
    }

    fn begin_cwd(
        &mut self,
        ticket: FileTicket,
        path: &str,
        reason: CwdReason,
        list: impl FnOnce(&str) -> Result<ListTask, String>,
    ) -> bool {
        self.cwd_error = None;
        if self.listing.as_ref().is_some_and(|old| old.path == path) {
            return false;
        }
        match list(path) {
            Ok(work) => {
                self.cwd_probe = Some(CwdProbe {
                    ticket,
                    reason,
                    work,
                });
                true
            }
            Err(error) => {
                self.cwd_failed(error);
                false
            }
        }
    }

    fn cwd_failed(&mut self, error: String) {
        self.cwd_error = Some(format!("无法定位终端报告的目录，保留原文件目录。{error}"));
    }

    fn poll_cwd(&mut self, context: u64, now: Instant, ready: bool) -> bool {
        let Some(probe) = self.cwd_probe.as_ref() else {
            return false;
        };
        if !self.matches(probe.ticket)
            || probe.ticket.context != context
            || match &probe.reason {
                CwdReason::Startup(deadline) => now >= *deadline,
                CwdReason::Follow(target) => !self.follow.matches(target),
                CwdReason::Manual => false,
            }
        {
            self.cwd_probe = None;
            return true;
        }
        if !ready || !self.cwd_idle() {
            return false;
        }
        let Some(result) = self.cwd_probe.as_mut().and_then(|probe| probe.work.poll()) else {
            return false;
        };
        if let Some(CwdProbe {
            reason: CwdReason::Follow(target),
            ..
        }) = self.cwd_probe.take()
        {
            self.follow.complete(&target);
        }
        match result {
            Ok(listing) => {
                if apply_cwd_listing(
                    &mut self.listing,
                    &mut self.page,
                    &mut self.revision,
                    listing,
                ) {
                    self.listing_version = self
                        .listing_version
                        .checked_add(1)
                        .expect("listing version exhausted");
                    self.error = None;
                }
            }
            Err(error) => self.cwd_failed(error),
        }
        true
    }

    fn request(&mut self, work: Result<ListTask, String>) {
        self.retire_tree_delete();
        self.change_draft = None;
        self.delete_prompt = None;
        self.batch_delete_prompt = None;
        self.properties = None;
        self.comparison = None;
        self.revision += 1;
        self.error = None;
        self.pending = None;
        match work {
            Ok(task) => self.pending = Some(task),
            Err(error) => self.error = Some(error),
        }
    }

    fn poll(&mut self) -> bool {
        let Some(result) = self.pending.as_mut().and_then(ListTask::poll) else {
            return false;
        };
        self.pending = None;
        self.revision += 1;
        match result {
            Ok(listing) => {
                if self
                    .listing
                    .as_ref()
                    .is_none_or(|old| old.path != listing.path)
                {
                    self.page = 0;
                } else {
                    self.page = self.page.min(page_count(listing.entries.len()) - 1);
                }
                self.listing = Some(listing);
                self.listing_version = self
                    .listing_version
                    .checked_add(1)
                    .expect("listing version exhausted");
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    fn ticket(&self, owner: EntityId, context: u64) -> Option<FileTicket> {
        Some(FileTicket {
            owner,
            context,
            generation: self.generation?,
            revision: self.revision,
        })
    }

    fn matches(&self, ticket: FileTicket) -> bool {
        self.generation == Some(ticket.generation) && self.revision == ticket.revision
    }

    fn current_batch(&self, ticket: FileTicket) -> Option<&BatchSelection> {
        self.batch
            .as_ref()
            .filter(|batch| batch.ticket == ticket && self.pending.is_none())
    }

    fn selected_entries(&self, ticket: FileTicket) -> Option<(String, Vec<Entry>)> {
        let batch = self.current_batch(ticket)?;
        let listing = self.listing.as_ref()?;
        let entries: Vec<_> = listing
            .entries
            .iter()
            .skip(self.page * ROWS_PER_PAGE)
            .take(ROWS_PER_PAGE)
            .filter(|entry| entry.allows_delete() && batch.paths.contains(&entry.path))
            .cloned()
            .collect();
        ((2..=DOWNLOAD_BATCH_MAX).contains(&entries.len())
            && entries.len() == batch.paths.len()
            && entries
                .iter()
                .map(|entry| &entry.path)
                .collect::<HashSet<_>>()
                .len()
                == entries.len())
        .then(|| (listing.path.clone(), entries))
    }
}

// All paths and owner/generation are captured when admitted by the Files
// ticket. Dispatch never consults the current selection, listing or focus.
#[derive(Clone)]
struct TransferSpec {
    local: PathBuf,
    tree: bool,
    // Mandatory identity of the selected source/target, captured before
    // admission in the picker background executor. Dispatch fails closed
    // without the exact direction and path binding.
    source_stamp: Option<session_core::sftp::LocalSourceStamp>,
    destination_stamp: Option<session_core::sftp::LocalDestinationStamp>,
    remote_stamp: Option<RemoteDownloadStamp>,
    retrying: bool,
}

impl TransferSpec {
    fn upload_source(self) -> Result<session_core::sftp::LocalSourceStamp, String> {
        self.source_stamp
            .filter(|stamp| {
                self.destination_stamp.is_none()
                    && stamp.path() == self.local
                    && stamp.is_tree() == self.tree
            })
            .ok_or_else(|| "上传来源身份缺失或不匹配，请重新选择。".into())
    }

    fn retry_candidate(&self, direction: Direction, remote: &str) -> bool {
        if self.tree {
            return false;
        }
        match direction {
            Direction::Upload => {
                self.destination_stamp.is_none()
                    && self.remote_stamp.is_none()
                    && self
                        .source_stamp
                        .as_ref()
                        .is_some_and(|stamp| !stamp.is_tree() && stamp.path() == self.local)
            }
            Direction::Download => {
                self.source_stamp.is_none()
                    && self
                        .destination_stamp
                        .as_ref()
                        .is_some_and(|stamp| stamp.path() == self.local)
                    && self
                        .remote_stamp
                        .as_ref()
                        .is_some_and(|stamp| stamp.entry().path == remote)
            }
        }
    }

    // Background read-only revalidation. Never capture a replacement.
    fn verify_retry_identity(&self, direction: Direction, remote: &str) -> Result<(), String> {
        if !self.retry_candidate(direction, remote) {
            return Err("重试身份缺失或不匹配，请重新选择。".into());
        }
        match direction {
            Direction::Upload => self
                .source_stamp
                .as_ref()
                .expect("checked source")
                .verify_regular_identity(),
            Direction::Download => self
                .destination_stamp
                .as_ref()
                .expect("checked target")
                .verify_parent_identity(),
        }
    }

    fn download_target(self) -> Result<session_core::sftp::LocalDestinationStamp, String> {
        self.destination_stamp
            .filter(|stamp| self.source_stamp.is_none() && stamp.path() == self.local)
            .ok_or_else(|| "下载父目录身份缺失或不匹配，请重新选择。".into())
    }
}

enum TransferWork {
    Waiting(Box<TransferSpec>),
    Submitted(UploadTask),
    Settled,
}

pub(crate) struct Transfer {
    pub(crate) owner: EntityId,
    generation: u64,
    id: usize,
    directory: String,
    download: bool,
    tree_upload: bool,
    owner_name: String,
    local_name: String,
    work: TransferWork,
    state: UploadState,
    retry_spec: Option<TransferSpec>,
    retry_after_listing: Option<u64>,
    retry_note: Option<String>,
    retry_of: Option<usize>,
    retried_as: Option<usize>,
}

impl Transfer {
    fn waiting_download(
        ticket: FileTicket,
        id: usize,
        spec: session_core::sftp::BatchDownloadSpec,
        stamp: session_core::sftp::LocalDestinationStamp,
        remote_stamp: Option<RemoteDownloadStamp>,
        owner_name: String,
    ) -> Self {
        let local_name = spec
            .local
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Self {
            owner: ticket.owner,
            generation: ticket.generation,
            id,
            directory: spec.remote,
            download: true,
            tree_upload: false,
            owner_name,
            local_name,
            work: TransferWork::Waiting(Box::new(TransferSpec {
                local: spec.local,
                tree: spec.tree,
                source_stamp: None,
                destination_stamp: Some(stamp),
                remote_stamp,
                retrying: false,
            })),
            state: UploadState::Queued,
            retry_spec: None,
            retry_after_listing: None,
            retry_note: None,
            retry_of: None,
            retried_as: None,
        }
    }

    pub(crate) fn finished(&self) -> bool {
        // Close guards must wait until poll_files consumes the terminal
        // receipt; a raw finished task can still become an Unknown receipt.
        matches!(self.work, TransferWork::Settled)
    }

    pub(crate) fn needs_acknowledgement(&self) -> bool {
        self.finished() && self.state.is_failure()
    }

    fn retry_available(&self) -> bool {
        self.finished()
            && self.state.retry_before_write().is_some()
            && self.retried_as.is_none()
            && self.retry_after_listing.is_some()
            && self.retry_spec.as_ref().is_some_and(|spec| {
                spec.retry_candidate(self.row().lane.direction, &self.directory)
            })
    }

    fn retire_retry(&mut self, reason: String) {
        self.retry_spec = None;
        self.retry_after_listing = None;
        self.retry_note = Some(reason);
    }

    fn new_retry_attempt(&mut self, new_id: usize) -> Option<Self> {
        if !self.retry_available() || self.id == new_id {
            return None;
        }
        let mut spec = self.retry_spec.take()?;
        spec.retrying = true;
        // The old failure row and exact state remain intact, with a one-way
        // link to the new independently queued attempt.
        self.retried_as = Some(new_id);
        Some(Self {
            owner: self.owner,
            generation: self.generation,
            id: new_id,
            directory: self.directory.clone(),
            download: self.download,
            tree_upload: self.tree_upload,
            owner_name: self.owner_name.clone(),
            local_name: self.local_name.clone(),
            work: TransferWork::Waiting(Box::new(spec)),
            state: UploadState::Queued,
            retry_spec: None,
            retry_after_listing: None,
            retry_note: None,
            retry_of: Some(self.id),
            retried_as: None,
        })
    }

    pub(crate) fn cancel(&mut self) {
        match &self.work {
            TransferWork::Waiting(_) => {
                self.work = TransferWork::Settled;
                self.retry_spec = None;
                self.state = UploadState::Cancelled;
            }
            TransferWork::Submitted(task) => task.cancel(),
            TransferWork::Settled => {}
        }
    }

    fn row(&self) -> Row<EntityId> {
        Row {
            id: self.id,
            lane: Lane {
                owner: self.owner,
                generation: self.generation,
                direction: if self.download {
                    Direction::Download
                } else {
                    Direction::Upload
                },
            },
            // Only a polled receipt can be removed; a just-completed backend
            // task still holds its slot until the Files refresh is observed.
            phase: match &self.work {
                TransferWork::Waiting(_) => Phase::Waiting,
                TransferWork::Submitted(_) => Phase::Submitted,
                TransferWork::Settled => match &self.state {
                    UploadState::Complete => Phase::Complete,
                    UploadState::Cancelled => Phase::Cancelled,
                    _ => Phase::Failed,
                },
            },
        }
    }

    fn dispatch(
        &mut self,
        submit: impl FnOnce(Lane<EntityId>, &str, TransferSpec) -> Option<Result<UploadTask, String>>,
    ) {
        let lane = self.row().lane;
        let TransferWork::Waiting(_) = self.work else {
            return;
        };
        let TransferWork::Waiting(spec) = std::mem::replace(&mut self.work, TransferWork::Settled)
        else {
            unreachable!()
        };
        let spec = *spec;
        let retry_spec = spec
            .retry_candidate(lane.direction, &self.directory)
            .then(|| spec.clone());
        match submit(lane, &self.directory, spec) {
            Some(Ok(task)) => {
                self.retry_spec = retry_spec;
                self.work = TransferWork::Submitted(task);
            }
            Some(Err(error)) => self.state = UploadState::Failed(error),
            None => self.state = UploadState::Cancelled,
        }
    }

    fn remove_allowed(&self) -> bool {
        matches!(self.work, TransferWork::Settled)
    }
}

// One path for real scheduling and deterministic tests. The submit adapter
// must re-check the exact owner and generation and may reject a stale lane.
fn drain_transfer_rows(
    transfers: &mut [Transfer],
    paused: bool,
    limit: usize,
    current: impl Fn(Lane<EntityId>) -> bool,
    mut submit: impl FnMut(Lane<EntityId>, &str, TransferSpec) -> Option<Result<UploadTask, String>>,
) -> bool {
    let mut changed = false;
    loop {
        let rows: Vec<_> = transfers.iter().map(Transfer::row).collect();
        let Some(action) = next_action(&rows, paused, limit, &current) else {
            break;
        };
        let id = match action {
            Action::CancelStale(id) | Action::Dispatch(id) => id,
        };
        let Some(row) = transfers.iter_mut().find(|row| row.id == id) else {
            break;
        };
        match action {
            Action::CancelStale(_) => row.cancel(),
            Action::Dispatch(_) => row.dispatch(&mut submit),
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
fn transfer_caption(state: &UploadState, download: bool) -> String {
    transfer_caption_for(state, download, Locale::SimplifiedChinese)
}
fn transfer_caption_for(state: &UploadState, download: bool, locale: Locale) -> String {
    match state {
        UploadState::Queued => M::Queued.text(locale).into(),
        UploadState::TreeScanning => if download {
            M::RemoteTreeScanning.text(locale)
        } else {
            M::LocalTreeScanning.text(locale)
        }
        .into(),
        UploadState::Running { bytes, total } => match (download, locale) {
            (true, Locale::English) => format!("Downloading {bytes}/{total} B"),
            (false, Locale::English) => format!("Uploading {bytes}/{total} B"),
            (true, Locale::SimplifiedChinese) => format!("下载中 {bytes}/{total} B"),
            (false, Locale::SimplifiedChinese) => format!("上传中 {bytes}/{total} B"),
        },
        UploadState::TreeRunning {
            bytes,
            total,
            files,
            file_count,
        } => match (download, locale) {
            (true, Locale::English) => {
                format!("Downloading directory: {files}/{file_count} files, {bytes}/{total} B")
            }
            (false, Locale::English) => {
                format!("Uploading directory: {files}/{file_count} files, {bytes}/{total} B")
            }
            (true, Locale::SimplifiedChinese) => {
                format!("下载目录中 {files}/{file_count} 个文件，{bytes}/{total} B")
            }
            (false, Locale::SimplifiedChinese) => {
                format!("上传目录中 {files}/{file_count} 个文件，{bytes}/{total} B")
            }
        },
        UploadState::Publishing => M::PublishingTarget.text(locale).into(),
        UploadState::Complete => M::TransferComplete.text(locale).into(),
        UploadState::Cancelled => M::TransferCancelled.text(locale).into(),
        UploadState::Failed(error) => format!(
            "{}{sep}{error}",
            M::Failure.text(locale),
            sep = if locale == Locale::English {
                ": "
            } else {
                "："
            }
        ),
        UploadState::FailedBeforeWrite(reason) => format!(
            "{}: {}",
            M::BeforeWriteSftpFailed.text(locale),
            reason.message()
        ),
    }
}

fn remote_parent(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|parent| !parent.is_empty())
        .unwrap_or("/")
}

// A path offered by the Files view identifies either its own directory or a
// listed child directory. Do not resolve a stale picker to the new current path.
fn upload_target(listing: Option<&Listing>, directory: &str) -> bool {
    listing.is_some_and(|listing| {
        listing.path == directory
            || listing
                .entries
                .iter()
                .any(|entry| entry.is_dir && !entry.is_regular && entry.path == directory)
    })
}

fn shell_path(path: &str) -> Option<String> {
    if !path.starts_with('/')
        || path
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    // POSIX shell 单引号。仅走括号式 Paste，真实发送时再检查模式，不追加 CR/LF。
    Some(format!("'{}'", path.replace('\'', "'\\''")))
}

impl Workspace {
    // Every display authority retirement stops future recursive publications
    // synchronously, before a stale callback or the next polling tick.
    pub(crate) fn advance_files_context(&mut self) {
        self.revoke_mcp_live_monitor();
        self.files_context += 1;
        for files in self.files.values_mut() {
            files.retire_tree_delete();
        }
    }

    pub(crate) fn poll_files(&mut self, window: &Window, cx: &mut Context<Self>) {
        let active = self.active_pane().map(Entity::entity_id);
        let panes = self.panes();
        let mut changed = false;
        for pane in &panes {
            let owner = pane.entity_id();
            let view = pane.read(cx);
            let generation = view.file_generation();
            let batch_live = self
                .files
                .get(&owner)
                .and_then(|files| files.delete_batch.as_ref())
                .is_some_and(|batch| {
                    self.ticket_pane(batch.ticket, window, cx).is_some()
                        && !self.choosing_transfer_path
                        && !self.documents.contains_key(&owner)
                        && Instant::now() < batch.deadline
                });
            let tree_live = self
                .files
                .get(&owner)
                .and_then(|files| files.tree_delete.as_ref())
                .is_some_and(|state| self.tree_delete_live(state.request().ticket, window, cx));
            let Some(files) = self.files.get_mut(&owner) else {
                continue;
            };
            if files.generation != generation {
                files.reset(generation);
                if let Some(generation) = generation {
                    let work = view.list_files(files.initial.as_deref().unwrap_or("."));
                    files.request(work);
                    if generation == 0
                        && Some(owner) == active
                        && !self.profiles.editing()
                        && !self.show_files
                    {
                        window.invalidate_interaction_scope();
                        self.show_files = true;
                    }
                }
                changed = true;
            }
            changed |= files.poll();
            changed |= files.poll_tree_delete(tree_live);
            if let Some(change) = &files.change
                && let Some((notice, refresh)) = change.receipt(files.generation)
            {
                if refresh {
                    files.refresh_after.insert(change.directory.clone());
                }
                files.change = None;
                files.change_notice = Some(notice);
                changed = true;
            }
            if let Some(batch) = &mut files.delete_batch {
                if Instant::now() >= batch.deadline {
                    changed |= batch.state.stop_tail("超过批量派发时间上限；余项未发送。");
                }
                let directory = &batch.directory;
                changed |= batch.state.step(batch_live, DeleteBatch::observe, |entry| {
                    view.delete_remote(directory, entry)
                });
                if !batch.state.has_pending() {
                    let batch = files.delete_batch.take().expect("accepted batch");
                    // Refresh after terminal known outcomes, never between items.
                    if batch.any_completed()
                        && !batch.state.needs_acknowledgement()
                        && files.generation == Some(batch.ticket.generation)
                        && files
                            .listing
                            .as_ref()
                            .is_some_and(|listing| listing.path == batch.directory)
                    {
                        files.refresh_after.insert(batch.directory.clone());
                    }
                    files.batch_delete_report = Some(batch);
                    changed = true;
                }
            }
        }
        for transfer in &mut self.transfers {
            let TransferWork::Submitted(task) = &transfer.work else {
                continue;
            };
            let state = task.state();
            if state == transfer.state {
                continue;
            }
            if !transfer.download
                && (matches!(state, UploadState::Complete)
                    || (transfer.tree_upload && state.is_finished()))
                && let Some(files) = self.files.get_mut(&transfer.owner)
                && files.generation == Some(transfer.generation)
                && (files.pending.is_some()
                    || files
                        .listing
                        .as_ref()
                        .is_some_and(|listing| listing.path == transfer.directory))
            {
                files.refresh_after.insert(transfer.directory.clone());
            }
            if state.is_finished() {
                transfer.work = TransferWork::Settled;
                if state.retry_before_write().is_some() && transfer.retry_spec.is_some() {
                    transfer.retry_after_listing = self
                        .files
                        .get(&transfer.owner)
                        .filter(|files| files.generation == Some(transfer.generation))
                        .map(|files| files.listing_version);
                    if transfer.retry_after_listing.is_none() {
                        transfer.retry_spec = None;
                    }
                } else {
                    transfer.retry_spec = None;
                    transfer.retry_after_listing = None;
                }
            }
            transfer.state = state;
            changed = true;
        }
        changed |= self.dispatch_transfers(&panes, cx);
        for pane in &panes {
            if let Some(files) = self.files.get_mut(&pane.entity_id())
                && files.pending.is_none()
                && !files.refresh_after.is_empty()
            {
                let refresh = std::mem::take(&mut files.refresh_after);
                if let Some(listing) = &files.listing
                    && refresh.contains(&listing.path)
                {
                    files.request(pane.read(cx).list_files(&listing.path));
                    changed = true;
                }
            }
        }
        changed |= self.poll_terminal_directories(&panes, active, window, cx);
        changed |= self.poll_file_properties(&panes, active, window, cx);
        changed |= self.poll_file_comparison(&panes, window, cx);
        changed |= self.retire_stale_retry_specs(&panes, cx);
        changed |= self.expire_transfer_retry(window, cx);
        if changed {
            cx.notify();
        }
    }

    // Called by the ordinary Workspace poll even when the Files pane is
    // hidden. Pause is a dispatch gate, not a promise to stop accepted bytes.
    fn dispatch_transfers(&mut self, panes: &[Entity<SshView>], cx: &Context<Self>) -> bool {
        let paused = self.transfer_paused || !self.allows_open_connection();
        let current = |lane: Lane<EntityId>| {
            panes.iter().any(|pane| {
                pane.entity_id() == lane.owner
                    && pane.read(cx).file_generation() == Some(lane.generation)
            })
        };
        drain_transfer_rows(
            &mut self.transfers,
            paused,
            crate::transfer_settings_ui::active(cx).get().into(),
            current,
            |lane, remote, spec| {
                let pane = panes.iter().find(|pane| {
                    pane.entity_id() == lane.owner
                        && pane.read(cx).file_generation() == Some(lane.generation)
                })?;
                let view = pane.read(cx);
                if spec.retrying && !spec.retry_candidate(lane.direction, remote) {
                    return Some(Err("重试身份不匹配，未派发，请重新选择。".into()));
                }
                Some(match (lane.direction, spec.tree) {
                    (Direction::Download, true) => spec
                        .download_target()
                        .and_then(|stamp| view.download_tree(remote, stamp)),
                    (Direction::Download, false) => {
                        let retrying = spec.retrying;
                        let expected = spec.remote_stamp.clone();
                        spec.download_target().and_then(|stamp| {
                            if retrying {
                                let expected =
                                    expected.ok_or("重试的远端文件属性缺失，请重新选择。")?;
                                view.download_file_checked(remote, stamp, expected)
                            } else {
                                view.download_file(remote, stamp)
                            }
                        })
                    }
                    (Direction::Upload, true) => spec
                        .upload_source()
                        .and_then(|source| view.upload_tree(source, remote)),
                    (Direction::Upload, false) => spec
                        .upload_source()
                        .and_then(|source| view.upload_file(source, remote)),
                })
            },
        )
    }

    // Admission is atomic with respect to pruning; Failed includes uncertain
    // outcomes and is never auto-evicted. Only explicit removal clears it.
    fn admit_transfers(&mut self, count: usize) -> bool {
        let rows: Vec<_> = self.transfers.iter().map(Transfer::row).collect();
        let Some(prune) = prune_for_admission(&rows, count, MAX_TRANSFER_ROWS) else {
            return false;
        };
        self.transfers
            .retain(|transfer| !prune.contains(&transfer.id));
        true
    }

    fn poll_terminal_directories(
        &mut self,
        panes: &[Entity<SshView>],
        active: Option<EntityId>,
        window: &Window,
        cx: &Context<Self>,
    ) -> bool {
        let active = active.filter(|owner| {
            self.allows_file_action()
                && !self.choosing_transfer_path
                && self.pending_editor.is_none()
                && !panes.iter().any(|other| {
                    other.entity_id() != *owner && other.read(cx).focus_handle().is_focused(window)
                })
        });
        let now = Instant::now();
        let mut changed = false;
        for pane in panes {
            let owner = pane.entity_id();
            let view = pane.read(cx);
            let Some(files) = self.files.get_mut(&owner) else {
                continue;
            };
            let reported = view.reported_directories();
            if let Some(generation) = files.generation {
                files.follow.observe(generation, reported.latest.clone());
            }
            if files.cwd_report != reported.latest {
                files.cwd_report = reported.latest;
                changed = true;
            }
            let ready =
                active == Some(owner) && !files.jump.read(cx).focus_handle(cx).is_focused(window);
            changed |= files.poll_cwd(self.files_context, now, ready);
            if let Some(deadline) = files.cwd_startup_until {
                if now >= deadline {
                    files.cwd_startup_until = None;
                } else if ready
                    && files.cwd_idle()
                    && files.cwd_probe.is_none()
                    && let Some(path) = reported.initial
                    && let Some(ticket) = files.ticket(owner, self.files_context)
                {
                    files.cwd_startup_until = None;
                    files.begin_cwd(ticket, &path, CwdReason::Startup(deadline), |path| {
                        view.list_files(path)
                    });
                    changed = true;
                }
            }
            if ready
                && files.cwd_idle()
                && files.cwd_probe.is_none()
                && files.next_follow.is_none_or(|due| now >= due)
                && let Some(ticket) = files.ticket(owner, self.files_context)
                && let Some(target) = files.follow.target(ticket.generation).cloned()
            {
                files.next_follow = Some(now + FOLLOW_MIN_INTERVAL);
                if !files.begin_cwd(
                    ticket,
                    target.path(),
                    CwdReason::Follow(target.clone()),
                    |path| view.list_files(path),
                ) {
                    files.follow.complete(&target);
                }
                changed = true;
            }
        }
        changed
    }

    fn ticket_pane(
        &self,
        ticket: FileTicket,
        window: &Window,
        cx: &App,
    ) -> Option<Entity<SshView>> {
        if !self.allows_file_action() || self.files_context != ticket.context {
            return None;
        }
        let pane = self.active_pane()?;
        // GPUI 更新实际焦点早于下一帧的 on_focus；此时拒绝旧 Files 画面的动作。
        if self.panes().iter().any(|other| {
            other.entity_id() != ticket.owner && other.read(cx).focus_handle().is_focused(window)
        }) {
            return None;
        }
        (pane.entity_id() == ticket.owner
            && pane.read(cx).file_generation() == Some(ticket.generation)
            && self.files.get(&ticket.owner)?.matches(ticket))
        .then(|| pane.clone())
    }

    fn open_remote_editor(
        &mut self,
        ticket: FileTicket,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.protected_delete_busy(ticket.owner) {
            return;
        }
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        if let Some(editor) = self.documents.get(&ticket.owner) {
            let current = editor.read(cx);
            let matching = current.path() == path && current.generation() == ticket.generation;
            self.show_editor(ticket.owner, window, cx);
            if !matching {
                self.editor_notice(ticket.owner, "先关闭当前文件，再打开另一文件。");
                cx.notify();
            }
            return;
        }
        match pane.read(cx).read_text(path) {
            Ok(work) => {
                self.invalidate_owner_transition(window);
                if let Some(old) = self.pending_editor.take()
                    && let Some(files) = self.files.get_mut(&old.ticket.owner)
                {
                    files.editor_notice = None;
                }
                self.pending_editor = Some(PendingEditor {
                    ticket,
                    path: path.to_owned(),
                    work,
                });
                self.editor_notice(ticket.owner, "正在读取远端文本…");
            }
            Err(error) => self.editor_notice(ticket.owner, error),
        }
        cx.notify();
    }

    fn editor_notice(&mut self, owner: EntityId, notice: impl Into<String>) {
        if let Some(files) = self.files.get_mut(&owner) {
            files.editor_notice = Some(notice.into());
        }
    }

    pub(crate) fn poll_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut pending) = self.pending_editor.take() {
            let target = self.ticket_pane(pending.ticket, window, cx);
            let owner = pending.ticket.owner;
            if let Some(pane) = target {
                if let Some(result) = pending.work.poll_snapshot() {
                    match result.and_then(|text| {
                        Document::open(
                            &pane,
                            cx.entity().downgrade(),
                            pending.ticket.generation,
                            pending.path,
                            text,
                            window,
                            cx,
                        )
                        .map_err(str::to_owned)
                    }) {
                        Ok(editor) => {
                            self.documents.insert(owner, editor);
                            self.show_editor(owner, window, cx);
                            if let Some(files) = self.files.get_mut(&owner) {
                                files.editor_notice = None;
                            }
                        }
                        Err(error) => self.editor_notice(owner, error),
                    }
                    cx.notify();
                } else {
                    self.pending_editor = Some(pending);
                }
            } else if let Some(files) = self.files.get_mut(&owner)
                && files.editor_notice.as_deref() == Some("正在读取远端文本…")
            {
                files.editor_notice = None;
                cx.notify();
            }
        }

        for (&owner, editor) in &self.documents {
            let presentation = self.editor_presentation(owner);
            let path = editor.update(cx, |editor, cx| editor.poll(presentation, window, cx));
            if let Some(path) = path
                && let Some(files) = self.files.get_mut(&owner)
                && files.generation == Some(editor.read(cx).generation())
            {
                files.refresh_after.insert(remote_parent(&path).to_owned());
            }
        }
    }

    pub(crate) fn capture_editor_location(
        &self,
        owner: EntityId,
        cx: &App,
    ) -> Option<EditorLocationTicket> {
        let presentation = self.editor_presentation(owner)?;
        let document = self.documents.get(&owner)?;
        let current = document.read(cx);
        let generation = current.generation();
        let pane = self.active_pane()?;
        if pane.read(cx).file_generation() != Some(generation)
            || self.files.get(&owner)?.generation != Some(generation)
        {
            return None;
        }
        Some(EditorLocationTicket {
            owner,
            document: document.entity_id(),
            presentation,
            generation,
            path: current.path().to_owned(),
        })
    }

    /// Opens Files at the displayed document's parent, retaining the editor
    /// and its unsaved buffer. Never uses a shell command or a new connection.
    pub(crate) fn locate_editor_folder(
        &mut self,
        target: &EditorLocationTicket,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.capture_editor_location(target.owner, cx).as_ref() != Some(target)
            || self.panes().iter().any(|other| {
                other.entity_id() != target.owner
                    && other.read(cx).focus_handle().is_focused(window)
            })
        {
            return;
        }
        if !self.show_files {
            self.invalidate_owner_transition(window);
            self.show_files = true;
            self.advance_files_context();
        }
        if let Some(ticket) = self
            .files
            .get(&target.owner)
            .and_then(|files| files.ticket(target.owner, self.files_context))
        {
            self.navigate(ticket, remote_parent(&target.path), window, cx);
        }
    }

    fn navigate(
        &mut self,
        ticket: FileTicket,
        path: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.ticket_pane(ticket, window, cx) {
            let view = pane.read(cx);
            let work = view.list_files(path);
            if let Some(files) = self.files.get_mut(&ticket.owner) {
                files
                    .follow
                    .manual_navigation(ticket.generation, view.reported_directories().latest);
                files.cwd_startup_until = None;
                files.cwd_probe = None;
                files.cwd_error = None;
                files.request(work);
            }
            cx.notify();
        }
    }

    fn locate_reported_cwd(&mut self, ticket: FileTicket, window: &Window, cx: &mut Context<Self>) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        if self.choosing_transfer_path || self.pending_editor.is_some() {
            return;
        }
        let view = pane.read(cx);
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && files.cwd_idle()
            && files.cwd_probe.is_none()
            && let Some(path) = view.reported_directories().latest
        {
            files.cwd_startup_until = None;
            files
                .follow
                .manual_navigation(ticket.generation, Some(path.clone()));
            files.begin_cwd(ticket, &path, CwdReason::Manual, |path| {
                view.list_files(path)
            });
            cx.notify();
        }
    }

    fn toggle_cwd_follow(&mut self, ticket: FileTicket, window: &Window, cx: &mut Context<Self>) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let enabling = !files.follow.enabled(ticket.generation);
        files.follow.set_enabled(
            ticket.generation,
            enabling,
            pane.read(cx).reported_directories().latest,
        );
        if enabling {
            files.cwd_startup_until = None;
            files.next_follow = None;
        }
        if files
            .cwd_probe
            .as_ref()
            .is_some_and(|probe| match probe.reason {
                CwdReason::Startup(_) => enabling,
                CwdReason::Follow(_) => !enabling,
                CwdReason::Manual => false,
            })
        {
            files.cwd_probe = None;
        }
        files.cwd_error = None;
        cx.notify();
    }

    fn file_page(
        &mut self,
        ticket: FileTicket,
        page: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && files
                .listing
                .as_ref()
                .is_some_and(|listing| page < page_count(listing.entries.len()))
        {
            files.retire_tree_delete();
            files.page = page;
            files.batch_delete_prompt = None;
            files.revision += 1;
            cx.notify();
        }
    }

    fn upload_selection_live(
        &self,
        ticket: FileTicket,
        directory: &str,
        window: &Window,
        cx: &App,
    ) -> bool {
        self.ticket_pane(ticket, window, cx).is_some()
            && !self.protected_delete_busy(ticket.owner)
            && self.files.get(&ticket.owner).is_some_and(|files| {
                files.pending.is_none() && upload_target(files.listing.as_ref(), directory)
            })
    }

    fn files_drop(
        &mut self,
        ticket: FileTicket,
        directory: &str,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Dropping on a child row must not also enqueue against the list below.
        cx.stop_propagation();
        if self.choosing_transfer_path
            || !self.upload_selection_live(ticket, directory, window, cx)
            || paths.is_empty()
        {
            return;
        }
        if paths.len() > UPLOAD_SELECTION_MAX {
            self.files.get_mut(&ticket.owner).unwrap().drop_notice =
                Some("本次最多上传 32 项（文件或目录），整批未入队。".into());
            cx.notify();
            return;
        }

        let executor = cx.background_executor().clone();
        let paths = paths.to_vec();
        let directory = directory.to_owned();
        // Share the existing picker lock: all current paths into pickers and
        // drop respect it, so an old callback cannot unlock a newer operation.
        self.choosing_transfer_path = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move { classify_selection(paths, SelectionKind::Mixed).map(Some) })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.finish_upload_selection(ticket, &directory, result, window, cx);
                });
            });
        })
        .detach();
    }

    fn finish_upload_selection(
        &mut self,
        ticket: FileTicket,
        directory: &str,
        result: Result<Option<UploadSelection>, String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // Release the picker/classification lock even if the ticket is stale.
        self.choosing_transfer_path = false;
        cx.notify();
        if !self.upload_selection_live(ticket, directory, window, cx) {
            return;
        }
        let selection = match result {
            Ok(Some(selection)) => selection,
            Ok(None) => return,
            Err(error) => {
                self.files.get_mut(&ticket.owner).unwrap().drop_notice = Some(error);
                return;
            }
        };
        if selection.requested == 0 {
            return;
        }

        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        let owner_name = self.active_title().unwrap_or_default();
        if selection.items.is_empty() {
            self.files.get_mut(&ticket.owner).unwrap().drop_notice = selection.first_error;
            return;
        }
        if !self.admit_transfers(selection.items.len()) {
            self.files.get_mut(&ticket.owner).unwrap().drop_notice =
                Some("传输列表空位不足（失败记录需手动移除），整批未入队。".into());
            return;
        }
        let accepted = selection.items.len();
        let first_error = selection.first_error;
        for item in selection.items {
            let id = self.next_transfer;
            self.next_transfer += 1;
            self.transfers.push(Transfer {
                owner: ticket.owner,
                generation: ticket.generation,
                id,
                directory: directory.to_owned(),
                download: false,
                tree_upload: item.tree,
                owner_name: owner_name.clone(),
                local_name: item.name,
                work: TransferWork::Waiting(Box::new(TransferSpec {
                    local: item.source.path().to_path_buf(),
                    tree: item.tree,
                    source_stamp: Some(item.source),
                    destination_stamp: None,
                    remote_stamp: None,
                    retrying: false,
                })),
                state: UploadState::Queued,
                retry_spec: None,
                retry_after_listing: None,
                retry_note: None,
                retry_of: None,
                retried_as: None,
            });
        }
        self.files.get_mut(&ticket.owner).unwrap().drop_notice = first_error.map(|error| {
            file_text(
                cx,
                FileText::PartialAdmission {
                    accepted,
                    not_queued: selection.requested - accepted,
                    error: &error,
                },
            )
        });
        cx.notify();
    }

    fn choose_upload(
        &mut self,
        ticket: FileTicket,
        directory: String,
        tree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path
            || !self.upload_selection_live(ticket, &directory, window, cx)
        {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !tree,
            directories: tree,
            multiple: true,
            prompt: Some(
                if tree {
                    tr(cx, M::ChooseUploadFolder)
                } else {
                    tr(cx, M::ChooseUploadFiles)
                }
                .into(),
            ),
        });
        let kind = if tree {
            SelectionKind::Directories
        } else {
            SelectionKind::Files
        };
        let executor = cx.background_executor().clone();
        self.choosing_transfer_path = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(paths))) => {
                    executor
                        .spawn(async move { classify_selection(paths, kind).map(Some) })
                        .await
                }
                Ok(Ok(None)) => Ok(None),
                _ => Err("无法打开本地选择器，未入队。".into()),
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.finish_upload_selection(ticket, &directory, result, window, cx);
                });
            });
        })
        .detach();
    }

    fn start_change(
        &mut self,
        ticket: FileTicket,
        intent: ChangeIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if files.pending.is_some() || files.destructive_busy() {
            return;
        }
        let Some(listing) = &files.listing else {
            return;
        };
        let initial = match &intent {
            ChangeIntent::Rename(name) => {
                if !listing.entries.iter().any(|entry| &entry.name == name) {
                    return;
                }
                name.clone()
            }
            ChangeIntent::NewFolder | ChangeIntent::NewFile => String::new(),
        };
        files.delete_prompt = None;
        files.batch_delete_prompt = None;
        files.change_draft = Some(ChangeDraft {
            ticket,
            directory: listing.path.clone(),
            intent,
            input: cx.new(|cx| InputState::new(window, cx).default_value(initial)),
        });
        files.change_notice = None;
        cx.notify();
    }

    fn submit_change(
        &mut self,
        ticket: FileTicket,
        identity: EntityId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let Some(draft) = &files.change_draft else {
            return;
        };
        if draft.ticket != ticket
            || draft.input.entity_id() != identity
            || files.pending.is_some()
            || files.destructive_busy()
        {
            return;
        }
        let name = draft.input.read(cx).value();
        let view = pane.read(cx);
        let (work, target) = match &draft.intent {
            ChangeIntent::NewFolder => (view.change_remote(&draft.directory, None, &name), None),
            ChangeIntent::Rename(source) => (
                view.change_remote(&draft.directory, Some(source), &name),
                None,
            ),
            ChangeIntent::NewFile => (
                view.create_empty_remote(&draft.directory, &name),
                Some(ChangeTarget::CreateFile(format!(
                    "{}/{}",
                    draft.directory.trim_end_matches('/'),
                    name
                ))),
            ),
        };
        match work {
            Ok(task) => {
                let receipt_id = files.next_change_id;
                files.next_change_id = receipt_id
                    .checked_add(1)
                    .expect("single change receipt ID exhausted");
                files.change = Some(PendingChange {
                    id: receipt_id,
                    generation: ticket.generation,
                    directory: draft.directory.clone(),
                    target,
                    task,
                });
                files.change_draft = None;
                files.change_notice = None;
            }
            Err(error) => files.change_notice = Some(ChangeNotice::Message(error)),
        }
        cx.notify();
    }

    fn render_change(
        &self,
        ticket: FileTicket,
        files: &FileState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let draft = files
            .change_draft
            .as_ref()
            .filter(|draft| draft.ticket == ticket)?;
        let identity = draft.input.entity_id();
        let label = match &draft.intent {
            ChangeIntent::Rename(name) => format!("{}: {name}", tr(cx, M::RenameField)),
            ChangeIntent::NewFolder => tr(cx, M::NewFolder).into(),
            ChangeIntent::NewFile => tr(cx, M::NewEmptyFile).into(),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().truncate().child(label))
                .child(Input::new(&draft.input).small())
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("remote-confirm-change")
                                .label(tr(cx, M::Confirm))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.submit_change(ticket, identity, window, cx)
                                })),
                        )
                        .child(
                            Button::new("remote-cancel-change")
                                .label(tr(cx, M::Cancel))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(files) = this.files.get_mut(&ticket.owner)
                                        && files.change_draft.as_ref().is_some_and(|draft| {
                                            draft.ticket == ticket
                                                && draft.input.entity_id() == identity
                                        })
                                    {
                                        files.change_draft = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn request_delete(
        &mut self,
        ticket: FileTicket,
        entry: &Entry,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if files.pending.is_some() || files.destructive_busy() {
            return;
        }
        let Some(listing) = &files.listing else {
            return;
        };
        let Some(prompt) = DeletePrompt::new(ticket, files.next_delete_id, listing, entry) else {
            return;
        };
        files.next_delete_id = files
            .next_delete_id
            .checked_add(1)
            .expect("delete prompt ID exhausted");
        files.change_draft = None;
        files.delete_prompt = Some(prompt);
        files.batch_delete_prompt = None;
        files.change_notice = None;
        cx.notify();
    }

    fn confirm_delete(
        &mut self,
        ticket: FileTicket,
        id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if files.pending.is_some() || files.destructive_busy() {
            return;
        }
        let Some(listing) = &files.listing else {
            return;
        };
        let Some(prompt) =
            DeletePrompt::take_confirmed(&mut files.delete_prompt, ticket, id, listing)
        else {
            return;
        };
        // Only this explicit, one-shot confirmation dispatches a delete.
        match pane
            .read(cx)
            .delete_remote(&prompt.directory, &prompt.entry)
        {
            Ok(task) => {
                let receipt_id = files.next_change_id;
                files.next_change_id = receipt_id
                    .checked_add(1)
                    .expect("single change receipt ID exhausted");
                files.change = Some(PendingChange {
                    id: receipt_id,
                    generation: ticket.generation,
                    directory: prompt.directory,
                    target: Some(ChangeTarget::Delete(prompt.entry.path)),
                    task,
                });
            }
            Err(error) => files.change_notice = Some(ChangeNotice::Message(error)),
        }
        cx.notify();
    }

    pub(crate) fn protected_delete_busy(&self, owner: EntityId) -> bool {
        self.files.get(&owner).is_some_and(|files| {
            files.tree_delete.is_some()
                || files.delete_batch.is_some()
                || files
                    .batch_delete_report
                    .as_ref()
                    .is_some_and(DeleteBatch::needs_review)
        })
    }

    fn batch_delete_can_start(&self, ticket: FileTicket) -> bool {
        !self.choosing_transfer_path
            && !self.documents.contains_key(&ticket.owner)
            && self
                .pending_editor
                .as_ref()
                .is_none_or(|pending| pending.owner() != ticket.owner)
            && !self
                .transfers
                .iter()
                .any(|row| row.owner == ticket.owner && !row.finished())
            && self.files.get(&ticket.owner).is_some_and(|files| {
                files.pending.is_none()
                    && files.refresh_after.is_empty()
                    && files.cwd_probe.is_none()
                    && files.comparison.is_none()
                    && !files.destructive_busy()
                    && files.batch_delete_report.is_none()
            })
            && {
                #[cfg(windows)]
                {
                    !self.external_copy_busy
                }
                #[cfg(not(windows))]
                {
                    true
                }
            }
    }

    fn request_batch_delete(
        &mut self,
        ticket: FileTicket,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_none() {
            return;
        }
        if !self.batch_delete_can_start(ticket) {
            self.editor_notice(ticket.owner, tr(cx, M::BatchDeleteBlocked));
            cx.notify();
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let Some((_, entries)) = files.selected_entries(ticket) else {
            return;
        };
        let Some(listing) = &files.listing else {
            return;
        };
        let Some(prompt) = BatchPrompt::new(ticket, files.next_delete_id, listing, entries) else {
            files.change_notice = Some(ChangeNotice::Message(
                tr(cx, M::BatchDeleteUncertain).into(),
            ));
            cx.notify();
            return;
        };
        files.next_delete_id = files
            .next_delete_id
            .checked_add(1)
            .expect("delete prompt ID exhausted");
        files.change_draft = None;
        files.delete_prompt = None;
        files.batch_delete_prompt = Some(prompt);
        files.change_notice = None;
        cx.notify();
    }

    fn confirm_batch_delete(
        &mut self,
        ticket: FileTicket,
        id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        if !self.batch_delete_can_start(ticket) {
            return;
        }
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        let Some((directory, entries)) = files.selected_entries(ticket) else {
            return;
        };
        let Some(prompt) = files.batch_delete_prompt.as_ref() else {
            return;
        };
        if !prompt.matches(ticket, id, &directory, &entries) {
            return;
        }
        let Some(mut batch) = files.batch_delete_prompt.take().and_then(DeleteBatch::new) else {
            return;
        };
        files.batch = None;
        // The first request is dispatched only after consuming the exact
        // one-shot confirmation. A synchronous rejection counts as NotSent.
        batch.state.step(true, DeleteBatch::observe, |entry| {
            pane.read(cx).delete_remote(&directory, entry)
        });
        if batch.state.has_pending() {
            files.delete_batch = Some(batch);
        } else {
            files.batch_delete_report = Some(batch);
        }
        cx.notify();
    }

    fn render_batch_delete_prompt(
        &self,
        ticket: FileTicket,
        files: &FileState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let prompt = files
            .batch_delete_prompt
            .as_ref()
            .filter(|prompt| prompt.ticket == ticket)?;
        let id = prompt.id;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().child(file_text(
                    cx,
                    FileText::BatchDeleteReview {
                        count: prompt.entries.len(),
                    },
                )))
                .child(
                    div()
                        .id("batch-delete-paths")
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .overflow_x_scroll()
                        .children(prompt.entries.iter().map(|entry| {
                            div()
                                .text_xs()
                                .whitespace_nowrap()
                                .child(delete_path_label(&entry.path))
                        })),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("batch-delete-confirm")
                                .label(tr(cx, M::ConfirmItemDelete))
                                .danger()
                                .xsmall()
                                .disabled(!self.batch_delete_can_start(ticket))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_batch_delete(ticket, id, window, cx)
                                })),
                        )
                        .child(
                            Button::new("batch-delete-cancel")
                                .label(tr(cx, M::Cancel))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(files) = this.files.get_mut(&ticket.owner)
                                        && files.batch_delete_prompt.as_ref().is_some_and(
                                            |prompt| prompt.ticket == ticket && prompt.id == id,
                                        )
                                    {
                                        files.batch_delete_prompt = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_single_change_ack(&self, owner: EntityId, cx: &Context<Self>) -> Option<AnyElement> {
        let id = self.files.get(&owner)?.unknown_change_id()?;
        let context = self.files_context;
        Some(
            Button::new("remote-acknowledge-exact-change")
                .label(tr(cx, M::AcknowledgeUnknownOperation))
                .xsmall()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !receipt_action_live(
                        this.allows_file_action(),
                        this.files_context,
                        context,
                        this.active_pane().map(Entity::entity_id),
                        owner,
                        this.panes().iter().any(|other| {
                            other.entity_id() != owner
                                && other.read(cx).focus_handle().is_focused(window)
                        }),
                    ) {
                        return;
                    }
                    if let Some(files) = this.files.get_mut(&owner) {
                        files.acknowledge_remote_change(id);
                        cx.notify();
                    }
                }))
                .into_any_element(),
        )
    }

    fn render_batch_delete_receipt(
        &self,
        owner: EntityId,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let files = self.files.get(&owner)?;
        let (batch, running) = if let Some(batch) = &files.delete_batch {
            (batch, true)
        } else {
            (files.batch_delete_report.as_ref()?, false)
        };
        let id = batch.id;
        let context = self.files_context;
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(div().text_xs().child(if running {
                    tr(cx, M::BatchDeleteInProgress)
                } else {
                    tr(cx, M::BatchDeleteReceipt)
                }))
                .child(
                    div()
                        .id("batch-delete-receipts")
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .overflow_x_scroll()
                        .children(
                            batch
                                .state
                                .entries()
                                .iter()
                                .zip(batch.state.receipts())
                                .map(|(entry, receipt)| {
                                    div().text_xs().whitespace_nowrap().child(format!(
                                        "{}：{}",
                                        delete_path_label(&entry.path),
                                        receipt_label(receipt, i18n::active(cx).effective)
                                    ))
                                }),
                        ),
                )
                .child(
                    Button::new("batch-delete-receipt-action")
                        .label(if running {
                            tr(cx, M::StopRemainingPending)
                        } else {
                            tr(cx, M::ClearReviewedReceipt)
                        })
                        .xsmall()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if !receipt_action_live(
                                this.allows_file_action(),
                                this.files_context,
                                context,
                                this.active_pane().map(Entity::entity_id),
                                owner,
                                this.panes().iter().any(|other| {
                                    other.entity_id() != owner
                                        && other.read(cx).focus_handle().is_focused(window)
                                }),
                            ) {
                                return;
                            }
                            let Some(files) = this.files.get_mut(&owner) else {
                                return;
                            };
                            if running {
                                if let Some(batch) = &mut files.delete_batch
                                    && batch.id == id
                                {
                                    batch.state.stop_tail(tr(cx, M::StopRemainingUser));
                                }
                            } else if files
                                .batch_delete_report
                                .as_ref()
                                .is_some_and(|batch| batch.id == id)
                            {
                                files.batch_delete_report = None;
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_delete(
        &self,
        ticket: FileTicket,
        files: &FileState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let prompt = files
            .delete_prompt
            .as_ref()
            .filter(|prompt| prompt.ticket == ticket)?;
        let id = prompt.id;
        let path = delete_path_label(&prompt.entry.path);
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_xs().child(if prompt.entry.is_dir {
                    tr(cx, M::DeleteEmptyDirWarning)
                } else {
                    tr(cx, M::DeleteRemoteFileWarning)
                }))
                .child(
                    div()
                        .id("remote-delete-exact-path")
                        .w_full()
                        .flex()
                        .overflow_x_scroll()
                        .child(div().flex_none().whitespace_nowrap().text_xs().child(path)),
                )
                .child(div().text_xs().child(tr(cx, M::EscapedPathExplanation)))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("remote-delete-confirm")
                                .label(tr(cx, M::ConfirmDelete))
                                .danger()
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_delete(ticket, id, window, cx);
                                })),
                        )
                        .child(
                            Button::new("remote-delete-cancel")
                                .label(tr(cx, M::Cancel))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(files) = this.files.get_mut(&ticket.owner)
                                        && DeletePrompt::cancel(
                                            &mut files.delete_prompt,
                                            ticket,
                                            id,
                                        )
                                    {
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn choose_download(
        &mut self,
        ticket: FileTicket,
        remote: String,
        name: String,
        tree: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path
            || self.protected_delete_busy(ticket.owner)
            || self.ticket_pane(ticket, window, cx).is_none()
        {
            return;
        }
        let remote_stamp = if tree {
            None
        } else {
            self.files
                .get(&ticket.owner)
                .and_then(|files| files.listing.as_ref())
                .and_then(|listing| {
                    let entry = listing
                        .entries
                        .iter()
                        .find(|entry| entry.path == remote && entry.name == name)?;
                    let stamp = RemoteDownloadStamp::capture(entry).ok()?;
                    stamp.matches_listing(listing).then_some(stamp)
                })
        };
        let folder = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let proposed = if name.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*'])
            || name.ends_with(['.', ' '])
        {
            "nexaterm-download"
        } else {
            &name
        };
        let chosen_file = (!tree).then(|| {
            cx.prompt_for_new_path(folder.as_deref().unwrap_or(Path::new("")), Some(proposed))
        });
        let chosen_parent = tree.then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some(tr(cx, M::ChooseDownloadParent).into()),
            })
        });
        let executor = cx.background_executor().clone();
        self.choosing_transfer_path = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = if let Some(chosen) = chosen_parent {
                match chosen.await {
                    Ok(Ok(Some(mut paths))) if paths.len() == 1 => {
                        let selected = paths.remove(0);
                        executor
                            .spawn(async move {
                                let parent =
                                    session_core::sftp::LocalDestinationParent::capture(&selected)?;
                                parent.target(&parent.path().join(&name)).map(Some)
                            })
                            .await
                    }
                    Ok(Ok(None)) => Ok(None),
                    _ => Err("无法打开本地文件夹选择器。".into()),
                }
            } else {
                match chosen_file.unwrap().await {
                    Ok(Ok(Some(path))) => {
                        executor
                            .spawn(async move {
                                session_core::sftp::LocalDestinationStamp::capture(&path).map(Some)
                            })
                            .await
                    }
                    Ok(Ok(None)) => Ok(None),
                    _ => Err("无法打开系统保存对话框。".into()),
                }
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.choosing_transfer_path = false;
                    cx.notify();
                    if this.protected_delete_busy(ticket.owner)
                        || this.ticket_pane(ticket, window, cx).is_none()
                    {
                        return;
                    }
                    let stamp = match result {
                        Ok(Some(stamp)) => stamp,
                        Ok(None) => return,
                        Err(error) => {
                            this.files.get_mut(&ticket.owner).unwrap().drop_notice = Some(error);
                            cx.notify();
                            return;
                        }
                    };
                    let local = stamp.path().to_path_buf();
                    if !this.admit_transfers(1) {
                        this.files.get_mut(&ticket.owner).unwrap().drop_notice =
                            Some("传输列表已满，请先移除失败记录。".into());
                        return;
                    }
                    let owner_name = this.active_title().unwrap_or_default();
                    this.files.get_mut(&ticket.owner).unwrap().drop_notice = None;
                    let id = this.next_transfer;
                    this.next_transfer += 1;
                    this.transfers.push(Transfer::waiting_download(
                        ticket,
                        id,
                        session_core::sftp::BatchDownloadSpec {
                            remote,
                            local,
                            tree,
                        },
                        stamp,
                        remote_stamp,
                        owner_name,
                    ));
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn toggle_batch_mode(&mut self, ticket: FileTicket, window: &Window, cx: &mut Context<Self>) {
        if self.choosing_transfer_path
            || self.protected_delete_busy(ticket.owner)
            || self.ticket_pane(ticket, window, cx).is_none()
        {
            return;
        }
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && files.listing.is_some()
            && files.pending.is_none()
        {
            files.batch_delete_prompt = None;
            files.batch = if files.current_batch(ticket).is_some() {
                None
            } else {
                Some(BatchSelection {
                    ticket,
                    paths: HashSet::new(),
                })
            };
            cx.notify();
        }
    }

    fn select_batch_entry(
        &mut self,
        ticket: FileTicket,
        path: &str,
        checked: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path
            || self.protected_delete_busy(ticket.owner)
            || self.ticket_pane(ticket, window, cx).is_none()
        {
            return;
        }
        if let Some(files) = self.files.get_mut(&ticket.owner)
            && files.pending.is_none()
            && let Some(listing) = &files.listing
            && listing
                .entries
                .iter()
                .skip(files.page * ROWS_PER_PAGE)
                .take(ROWS_PER_PAGE)
                .any(|entry| entry.path == path && entry.allows_delete())
            && let Some(batch) = &mut files.batch
            && batch.ticket == ticket
        {
            let changed = if checked {
                batch.paths.len() < DOWNLOAD_BATCH_MAX && batch.paths.insert(path.into())
            } else {
                batch.paths.remove(path)
            };
            if changed {
                files.batch_delete_prompt = None;
                cx.notify();
            }
        }
    }

    fn choose_download_batch(
        &mut self,
        ticket: FileTicket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.choosing_transfer_path
            || self.protected_delete_busy(ticket.owner)
            || self.ticket_pane(ticket, window, cx).is_none()
        {
            return;
        }
        let Some((directory, entries)) = self
            .files
            .get(&ticket.owner)
            .and_then(|files| files.selected_entries(ticket))
        else {
            return;
        };
        // Switching the selected batch to a download consumes no delete
        // confirmation and invalidates any previous destructive prompt.
        if let Some(files) = self.files.get_mut(&ticket.owner) {
            files.batch_delete_prompt = None;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr(cx, M::ChooseBatchDownloadParent).into()),
        });
        let executor = cx.background_executor().clone();
        self.choosing_transfer_path = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => {
                    let parent = paths.remove(0);
                    executor
                        .spawn(async move {
                            session_core::sftp::LocalDestinationParent::capture(&parent).map(Some)
                        })
                        .await
                }
                Ok(Ok(None)) => Ok(None),
                _ => Err("无法打开本地文件夹选择器，整批未入队。".into()),
            };
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.choosing_transfer_path = false;
                    cx.notify();
                    if this.protected_delete_busy(ticket.owner)
                        || this.ticket_pane(ticket, window, cx).is_none()
                    {
                        return;
                    }
                    if !this
                        .files
                        .get(&ticket.owner)
                        .and_then(|files| files.selected_entries(ticket))
                        .is_some_and(|live| live.0 == directory && live.1 == entries)
                    {
                        return;
                    }
                    let parent = match result {
                        Ok(Some(path)) => path,
                        Ok(None) => return,
                        Err(error) => {
                            this.files.get_mut(&ticket.owner).unwrap().drop_notice = Some(error);
                            return;
                        }
                    };
                    let paths = match session_core::sftp::batch_download_specs(
                        &directory,
                        &entries,
                        parent.path(),
                    ) {
                        Ok(paths) => paths,
                        Err(error) => {
                            this.files.get_mut(&ticket.owner).unwrap().drop_notice = Some(error);
                            return;
                        }
                    };
                    let prepared: Result<Vec<_>, String> = paths
                        .into_iter()
                        .map(|spec| {
                            let stamp = parent.target(&spec.local)?;
                            let remote_stamp = if spec.tree {
                                None
                            } else {
                                entries
                                    .iter()
                                    .find(|entry| entry.path == spec.remote)
                                    .and_then(|entry| RemoteDownloadStamp::capture(entry).ok())
                                    .filter(|stamp| {
                                        this.files
                                            .get(&ticket.owner)
                                            .and_then(|files| files.listing.as_ref())
                                            .is_some_and(|listing| stamp.matches_listing(listing))
                                    })
                            };
                            Ok((spec, stamp, remote_stamp))
                        })
                        .collect();
                    let prepared = match prepared {
                        Ok(prepared) => prepared,
                        Err(reason) => {
                            this.files.get_mut(&ticket.owner).unwrap().drop_notice = Some(reason);
                            return;
                        }
                    };
                    if !this.admit_transfers(prepared.len()) {
                        this.files.get_mut(&ticket.owner).unwrap().drop_notice =
                            Some("传输列表空位不足（失败记录需手动移除），整批未入队。".into());
                        return;
                    }
                    let owner_name = this.active_title().unwrap_or_default();
                    let files = this.files.get_mut(&ticket.owner).unwrap();
                    files.batch = None;
                    files.drop_notice = None;
                    for (spec, stamp, remote_stamp) in prepared {
                        let id = this.next_transfer;
                        this.next_transfer += 1;
                        this.transfers.push(Transfer::waiting_download(
                            ticket,
                            id,
                            spec,
                            stamp,
                            remote_stamp,
                            owner_name.clone(),
                        ));
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn insert_file_path(
        &mut self,
        ticket: FileTicket,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shown_editor.is_none()
            && let Some(pane) = self.ticket_pane(ticket, window, cx)
            && let Some(text) = shell_path(path)
        {
            pane.update(cx, |pane, cx| pane.paste_path_token(text, window, cx));
        }
    }

    fn file_row(
        &self,
        entry: &Entry,
        index: usize,
        ticket: FileTicket,
        cx: &Context<Self>,
    ) -> AnyElement {
        let path = entry.path.clone();
        let drop_path = path.clone();
        let menu_path = path.clone();
        let menu_name = entry.name.clone();
        let owner = cx.weak_entity();
        let is_dir = entry.is_dir;
        let protected_delete = self.protected_delete_busy(ticket.owner);
        let upload_busy = self.choosing_transfer_path || protected_delete;
        let can_download = (entry.is_dir || entry.is_regular) && !protected_delete;
        let can_compare =
            entry.is_regular && !is_dir && self.shown_editor.is_none() && !protected_delete;
        #[cfg(windows)]
        let can_external_copy = entry.is_regular
            && !is_dir
            && !self.external_copy_busy
            && !self.choosing_transfer_path
            && !protected_delete;
        let delete_entry = entry.clone();
        let can_tree_delete = entry.is_dir
            && !entry.is_regular
            && entry.modified.is_some()
            && self.tree_delete_can_start(ticket);
        let can_delete = entry.allows_delete();
        let selection_path = entry.path.clone();
        let batch = self
            .files
            .get(&ticket.owner)
            .and_then(|files| files.current_batch(ticket));
        let checked = batch.is_some_and(|batch| batch.paths.contains(&selection_path));
        let change_blocked = self
            .files
            .get(&ticket.owner)
            .is_none_or(FileState::destructive_busy);
        let terminal_visible = self.shown_editor.is_none();
        let style = cx.theme().muted;
        div()
            .id(SharedString::from(format!(
                "remote-file-{}-{}-{index}",
                ticket.context, ticket.revision
            )))
            .flex()
            .w_full()
            .min_h(px(26.))
            .items_center()
            .gap_1()
            .px_1()
            .hover(|row| row.bg(style))
            .when(batch.is_some() && entry.allows_delete(), |row| {
                row.child(
                    Checkbox::new(("native-file-batch-check", index))
                        .small()
                        .accessibility_label(format!(
                            "{} {}",
                            tr(cx, M::SelectFile),
                            delete_path_label(&entry.name)
                        ))
                        .checked(checked)
                        .disabled(
                            self.choosing_transfer_path
                                || protected_delete
                                || (!checked
                                    && batch.is_some_and(|b| b.paths.len() >= DOWNLOAD_BATCH_MAX)),
                        )
                        .on_change(cx.listener(move |this, checked, window, cx| {
                            this.select_batch_entry(ticket, &selection_path, *checked, window, cx);
                        })),
                )
            })
            .when(is_dir, |row| {
                row.cursor_pointer()
                    .drag_over::<ExternalPaths>(move |row, _, _, _| row.bg(style))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                        this.files_drop(ticket, &drop_path, paths.paths(), window, cx)
                    }))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if event.click_count() >= 2 {
                            this.navigate(ticket, &path, window, cx);
                        }
                    }))
            })
            .context_menu(move |menu, _window, _cx| {
                #[cfg(windows)]
                let menu = {
                    let external_owner = owner.clone();
                    let external_path = menu_path.clone();
                    menu.submenu(
                        match i18n::active(_cx).effective {
                            Locale::English => "Local text copy",
                            Locale::SimplifiedChinese => "本地文本副本",
                        },
                        _window,
                        _cx,
                        move |menu, _, cx| {
                            use crate::external_text_copy::CopyApp;
                            [
                                (
                                    match i18n::active(cx).effective {
                                        Locale::English => "Save and open in Notepad…",
                                        Locale::SimplifiedChinese => "保存并用记事本打开…",
                                    },
                                    CopyApp::Notepad,
                                ),
                                (
                                    match i18n::active(cx).effective {
                                        Locale::English => "Save and open with default app…",
                                        Locale::SimplifiedChinese => "保存并用默认应用打开…",
                                    },
                                    CopyApp::Associated,
                                ),
                                (
                                    match i18n::active(cx).effective {
                                        Locale::English => "Save and choose an app…",
                                        Locale::SimplifiedChinese => "保存并选择打开方式…",
                                    },
                                    CopyApp::Choose,
                                ),
                            ]
                            .into_iter()
                            .fold(menu, |menu, (label, app)| {
                                let owner = external_owner.clone();
                                let path = external_path.clone();
                                menu.item(
                                    PopupMenuItem::new(label)
                                        .disabled(!can_external_copy)
                                        .on_click(move |_, window, cx| {
                                            let _ = owner.update(cx, |this, cx| {
                                                this.start_external_copy(
                                                    ticket, &path, app, window, cx,
                                                );
                                            });
                                        }),
                                )
                            })
                        },
                    )
                };
                let insert_owner = owner.clone();
                let insert_path = menu_path.clone();
                let upload_owner = owner.clone();
                let upload_path = if is_dir {
                    menu_path.clone()
                } else {
                    remote_parent(&menu_path).to_owned()
                };
                let tree_upload_owner = owner.clone();
                let tree_upload_path = menu_path.clone();
                let download_owner = owner.clone();
                let download_path = menu_path.clone();
                let download_name = menu_name.clone();
                let rename_name = menu_name.clone();
                let rename_owner = owner.clone();
                let delete_owner = owner.clone();
                let delete_entry = delete_entry.clone();
                let tree_owner = owner.clone();
                let tree_entry = delete_entry.clone();
                let edit_owner = owner.clone();
                let edit_path = menu_path.clone();
                let compare_owner = owner.clone();
                let compare_path = menu_path.clone();
                let properties_owner = owner.clone();
                let properties_path = menu_path.clone();
                let copy_owner = owner.clone();
                let copy_path = menu_path.clone();
                let open_owner = owner.clone();
                let open_path = menu_path.clone();
                menu.item(
                    PopupMenuItem::new(tr(_cx, M::OpenFolder))
                        .disabled(!is_dir)
                        .on_click(move |_, window, cx| {
                            let _ = open_owner.update(cx, |this, cx| {
                                this.navigate(ticket, &open_path, window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if is_dir {
                        tr(_cx, M::UploadFileHere)
                    } else {
                        tr(_cx, M::UploadFileParent)
                    })
                    .disabled(upload_busy)
                    .on_click(move |_, window, cx| {
                        let _ = upload_owner.update(cx, |this, cx| {
                            this.choose_upload(ticket, upload_path.clone(), false, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::UploadFolderHere))
                        .disabled(upload_busy || !is_dir)
                        .on_click(move |_, window, cx| {
                            let _ = tree_upload_owner.update(cx, |this, cx| {
                                this.choose_upload(
                                    ticket,
                                    tree_upload_path.clone(),
                                    true,
                                    window,
                                    cx,
                                );
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if is_dir {
                        tr(_cx, M::DownloadFolder)
                    } else {
                        tr(_cx, M::DownloadLocal)
                    })
                    .disabled(!can_download)
                    .on_click(move |_, window, cx| {
                        let _ = download_owner.update(cx, |this, cx| {
                            this.choose_download(
                                ticket,
                                download_path.clone(),
                                download_name.clone(),
                                is_dir,
                                window,
                                cx,
                            )
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::Rename))
                        .disabled(change_blocked)
                        .on_click(move |_, window, cx| {
                            let _ = rename_owner.update(cx, |this, cx| {
                                this.start_change(
                                    ticket,
                                    ChangeIntent::Rename(rename_name.clone()),
                                    window,
                                    cx,
                                )
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::EditUtf8))
                        .disabled(is_dir || protected_delete)
                        .on_click(move |_, window, cx| {
                            let _ = edit_owner.update(cx, |this, cx| {
                                this.open_remote_editor(ticket, &edit_path, window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::FileComparison))
                        .disabled(!can_compare)
                        .on_click(move |_, window, cx| {
                            let _ = compare_owner.update(cx, |this, cx| {
                                this.open_file_comparison(ticket, &compare_path, window, cx);
                            });
                        }),
                )
                .item(PopupMenuItem::new(tr(_cx, M::CopyRemotePath)).on_click(
                    move |_, window, cx| {
                        let _ = copy_owner.update(cx, |this, cx| {
                            if this.ticket_pane(ticket, window, cx).is_some() {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                            }
                        });
                    },
                ))
                .item(
                    PopupMenuItem::new(tr(_cx, M::InsertTerminalPath))
                        .disabled(!terminal_visible || shell_path(&menu_path).is_none())
                        .on_click(move |_, window, cx| {
                            let _ = insert_owner.update(cx, |this, cx| {
                                this.insert_file_path(ticket, &insert_path, window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::Properties)).on_click(move |_, window, cx| {
                        let _ = properties_owner.update(cx, |this, cx| {
                            this.open_file_properties(ticket, &properties_path, window, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::InspectRecursiveDelete))
                        .disabled(!can_tree_delete)
                        .on_click(move |_, window, cx| {
                            let _ = tree_owner.update(cx, |this, cx| {
                                this.request_tree_delete(ticket, &tree_entry, window, cx)
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr(_cx, M::DeleteEllipsis))
                        .disabled(change_blocked || !can_delete)
                        .on_click(move |_, window, cx| {
                            let _ = delete_owner.update(cx, |this, cx| {
                                this.request_delete(ticket, &delete_entry, window, cx)
                            });
                        }),
                )
            })
            .occlude(true)
            .child(div().flex_none().text_xs().child(if is_dir {
                tr(cx, M::Directory)
            } else {
                tr(cx, M::File)
            }))
            .child(
                div()
                    .text_sm()
                    .min_w(px(0.))
                    .flex_1()
                    .truncate()
                    .child(entry.name.clone()),
            )
            .into_any_element()
    }

    fn transfer_queue(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .id("native-queue")
            .max_h(px(148.))
            .overflow_y_scroll()
            .flex_none()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .child(div().text_xs().child(format!(
                        "{} · {}: {}",
                        if self.transfer_paused {
                            tr(cx, M::TransferQueuePaused)
                        } else {
                            tr(cx, M::TransferQueueAll)
                        },
                        tr(cx, M::TransferSettingsRunning),
                        crate::transfer_settings_ui::active(cx).get(),
                    )))
                    .child(
                        Button::new("native-transfer-pause")
                            .label(if self.transfer_paused {
                                tr(cx, M::ResumeQueue)
                            } else {
                                tr(cx, M::PauseQueue)
                            })
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.transfer_paused = !this.transfer_paused;
                                cx.notify();
                            })),
                    ),
            )
            .children(self.transfers.iter().rev().map(|transfer| {
                let id = transfer.id;
                let (from, to) = if transfer.download {
                    (&transfer.directory, &transfer.local_name)
                } else {
                    (&transfer.local_name, &transfer.directory)
                };
                let description = format!("#{id} {from} → {to} ({})", transfer.owner_name);
                let retry_link = transfer
                    .retried_as
                    .map(|id| format!("{} #{id}", tr(cx, M::NewAttemptReceipt)))
                    .or_else(|| {
                        transfer
                            .retry_of
                            .map(|id| format!("{} #{id}", tr(cx, M::OriginalReceipt)))
                    });
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(div().text_xs().truncate().child(description))
                            .child(div().text_xs().child(
                                if matches!(transfer.work, TransferWork::Waiting(_))
                                    && self.transfer_paused
                                {
                                    tr(cx, M::WaitingPaused).into()
                                } else {
                                    transfer_caption_for(
                                        &transfer.state,
                                        transfer.download,
                                        i18n::active(cx).effective,
                                    )
                                },
                            ))
                            .children(retry_link.map(|link| div().text_xs().child(link)))
                            .children(
                                transfer
                                    .retry_note
                                    .as_ref()
                                    .map(|note| div().text_xs().child(note.clone())),
                            ),
                    )
                    .when(transfer.retry_available(), |row| {
                        let ready = self.retry_origin(id, cx).is_some();
                        row.child(
                            Button::new(("native-retry-transfer", id))
                                .label(if ready {
                                    tr(cx, M::ReviewRetry)
                                } else {
                                    tr(cx, M::RefreshBeforeRetry)
                                })
                                .xsmall()
                                .ghost()
                                .disabled(!ready)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.request_transfer_retry(id, window, cx)
                                })),
                        )
                    })
                    .when(
                        matches!(
                            transfer.state,
                            UploadState::Queued
                                | UploadState::TreeScanning
                                | UploadState::Running { .. }
                                | UploadState::TreeRunning { .. }
                        ),
                        |row| {
                            row.child(
                                Button::new(("native-cancel-transfer", id))
                                    .label(tr(cx, M::Cancel))
                                    .xsmall()
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(transfer) = this
                                            .transfers
                                            .iter_mut()
                                            .find(|transfer| transfer.id == id)
                                        {
                                            transfer.cancel();
                                        }
                                        cx.notify();
                                    })),
                            )
                        },
                    )
                    .when(transfer.remove_allowed(), |row| {
                        row.child(
                            Button::new(("native-remove-transfer", id))
                                .label(tr(cx, M::RemoveRecord))
                                .xsmall()
                                .ghost()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.transfers.retain(|transfer| {
                                        transfer.id != id || !transfer.remove_allowed()
                                    });
                                    cx.notify();
                                })),
                        )
                    })
            }))
            .into_any_element()
    }

    pub(crate) fn render_files(&self, cx: &Context<Self>) -> AnyElement {
        let body = div()
            .flex()
            .flex_col()
            .min_h(px(0.))
            .flex_1()
            .overflow_hidden();
        let frame = div().flex_1().min_h(px(0.)).flex().flex_col().px_2().pb_1();
        let frame = if let Some(pane) = self.active_pane()
            && let Some(files) = self.files.get(&pane.entity_id())
            && let Some(ticket) = files.ticket(pane.entity_id(), self.files_context)
            && let Some(review) = self.render_tree_review(ticket, files, cx)
        {
            // Give a destructive review the full Files area. The ordinary
            // file rows, upload controls and unrelated prompts stay hidden.
            frame.child(review)
        } else if let Some(pane) = self.active_pane()
            && let Some(files) = self.files.get(&pane.entity_id())
            && let Some(ticket) = files.ticket(pane.entity_id(), self.files_context)
        {
            let path = files.listing.as_ref().map(|listing| listing.path.as_str());
            let up = path.map(remote_parent).map(str::to_owned);
            let refresh = path
                .unwrap_or_else(|| files.initial.as_deref().unwrap_or("."))
                .to_owned();
            let upload_directory = path.map(str::to_owned);
            let tree_upload_directory = upload_directory.clone();
            let jump = files.jump.clone();
            let mut frame = frame
                .child(
                    div()
                        .py_1()
                        .text_xs()
                        .truncate()
                        .child(self.active_title().unwrap_or_default()),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new("remote-up")
                                .label(tr(cx, M::ParentDirectory))
                                .xsmall()
                                .disabled(
                                    path.is_none_or(|path| path == "/") || files.pending.is_some(),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(up) = &up {
                                        this.navigate(ticket, up, window, cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("remote-home")
                                .label(tr(cx, M::UserDirectory))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate(ticket, ".", window, cx)
                                })),
                        )
                        .child(
                            Button::new("remote-refresh")
                                .label(tr(cx, M::Refresh))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.navigate(ticket, &refresh, window, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .py_1()
                        .child(
                            div()
                                .min_w(px(0.))
                                .flex_1()
                                .child(Input::new(&files.jump).small()),
                        )
                        .child(
                            Button::new("remote-jump")
                                .label(tr(cx, M::Visit))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let path = jump.read(cx).value().to_string();
                                    if !path.is_empty() {
                                        this.navigate(ticket, &path, window, cx);
                                    }
                                })),
                        ),
                )
                .child(
                    Button::new("remote-locate-cwd")
                        .label(tr(cx, M::LocateReportedCwd))
                        .xsmall()
                        .disabled(
                            files.cwd_report.is_none()
                                || files.cwd_probe.is_some()
                                || !files.cwd_idle()
                                || self.choosing_transfer_path
                                || self.pending_editor.is_some(),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.locate_reported_cwd(ticket, window, cx)
                        })),
                )
                .child(
                    Button::new("remote-toggle-cwd-follow")
                        .label(if files.follow.enabled(ticket.generation) {
                            tr(cx, M::FollowCwdOn)
                        } else {
                            tr(cx, M::FollowCwdOff)
                        })
                        .xsmall()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.toggle_cwd_follow(ticket, window, cx)
                        })),
                )
                .when(files.cwd_probe.is_some(), |frame| {
                    frame.child(div().text_xs().child(tr(cx, M::CheckingReportedCwd)))
                })
                .child(
                    Button::new("remote-upload-files")
                        .label(tr(cx, M::UploadFiles))
                        .xsmall()
                        .disabled(
                            path.is_none()
                                || files.pending.is_some()
                                || self.choosing_transfer_path
                                || self.protected_delete_busy(ticket.owner),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(directory) = &upload_directory {
                                this.choose_upload(ticket, directory.clone(), false, window, cx);
                            }
                        })),
                )
                .child(
                    Button::new("remote-upload-directory")
                        .label(tr(cx, M::UploadFolders))
                        .xsmall()
                        .disabled(
                            path.is_none()
                                || files.pending.is_some()
                                || self.choosing_transfer_path
                                || self.protected_delete_busy(ticket.owner),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(directory) = &tree_upload_directory {
                                this.choose_upload(ticket, directory.clone(), true, window, cx);
                            }
                        })),
                )
                .child(
                    Button::new("remote-new-folder")
                        .label(tr(cx, M::NewFolderEllipsis))
                        .xsmall()
                        .disabled(
                            path.is_none() || files.pending.is_some() || files.destructive_busy(),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_change(ticket, ChangeIntent::NewFolder, window, cx)
                        })),
                )
                .child(
                    Button::new("remote-new-empty-file")
                        .label(tr(cx, M::NewEmptyFileEllipsis))
                        .xsmall()
                        .disabled(
                            path.is_none() || files.pending.is_some() || files.destructive_busy(),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_change(ticket, ChangeIntent::NewFile, window, cx)
                        })),
                )
                .children(self.render_change(ticket, files, cx))
                .children(self.render_delete(ticket, files, cx))
                .children(self.render_batch_delete_prompt(ticket, files, cx))
                .children(self.render_file_properties(ticket, files, cx))
                .when(files.change.is_some(), |frame| {
                    frame.child(div().text_xs().child(tr(cx, M::ProcessingRemoteOperation)))
                })
                .children(path.map(|path| div().truncate().text_xs().py_1().child(path.to_owned())))
                .children(
                    files
                        .error
                        .iter()
                        .chain(files.cwd_error.iter())
                        .chain(files.drop_notice.iter())
                        .chain(files.editor_notice.iter())
                        .cloned()
                        .chain(
                            files
                                .change_notice
                                .iter()
                                .map(|notice| notice.localized_text(i18n::active(cx).effective)),
                        )
                        .map(|error| div().text_xs().child(error)),
                );
            if files.pending.is_some() {
                frame = frame.child(div().text_xs().child(tr(cx, M::ReadingDirectory)));
            } else if let Some(listing) = &files.listing {
                let directory = listing.path.clone();
                let style = cx.theme().muted;
                let region = div()
                    .id("native-drop-directory")
                    .flex_1()
                    .min_h(px(48.))
                    .p_2()
                    .text_xs()
                    .child(tr(cx, M::UploadDropHelp))
                    .drag_over::<ExternalPaths>(move |region, _, _, _| region.bg(style))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                        this.files_drop(ticket, &directory, paths.paths(), window, cx)
                    }));
                let page = files.page;
                let total_pages = page_count(listing.entries.len());
                let batch = files.current_batch(ticket);
                frame = frame
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("files-batch-mode")
                                    .label(if batch.is_none() {
                                        tr(cx, M::MultiSelect)
                                    } else {
                                        tr(cx, M::ExitMultiSelect)
                                    })
                                    .xsmall()
                                    .disabled(
                                        files.pending.is_some()
                                            || self.choosing_transfer_path
                                            || self.protected_delete_busy(ticket.owner),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.toggle_batch_mode(ticket, window, cx);
                                    })),
                            )
                            .when_some(batch, |row, batch| {
                                row.child(
                                    Button::new("files-batch-download")
                                        .label(format!(
                                            "{} ({})",
                                            tr(cx, M::DownloadSelected),
                                            batch.paths.len()
                                        ))
                                        .xsmall()
                                        .disabled(
                                            self.choosing_transfer_path
                                                || self.protected_delete_busy(ticket.owner)
                                                || files.selected_entries(ticket).is_none(),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.choose_download_batch(ticket, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("files-batch-delete")
                                        .label(format!(
                                            "{} ({})…",
                                            tr(cx, M::DeleteSelected),
                                            batch.paths.len()
                                        ))
                                        .danger()
                                        .xsmall()
                                        .disabled(
                                            files.selected_entries(ticket).is_none()
                                                || !self.batch_delete_can_start(ticket),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.request_batch_delete(ticket, window, cx)
                                        })),
                                )
                            }),
                    )
                    .when(total_pages > 1, |frame| {
                        frame.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_xs()
                                .child(
                                    Button::new("files-prev-page")
                                        .label(tr(cx, M::PreviousPage))
                                        .xsmall()
                                        .disabled(page == 0)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.file_page(
                                                ticket,
                                                page.saturating_sub(1),
                                                window,
                                                cx,
                                            )
                                        })),
                                )
                                .child(format!("{} / {total_pages}", page + 1))
                                .child(
                                    Button::new("files-next-page")
                                        .label(tr(cx, M::NextPage))
                                        .xsmall()
                                        .disabled(page + 1 >= total_pages)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.file_page(ticket, page + 1, window, cx)
                                        })),
                                ),
                        )
                    })
                    .when(listing.skipped > 0, |frame| {
                        frame.child(div().text_xs().child(file_text(
                            cx,
                            FileText::SkippedNames {
                                count: listing.skipped,
                            },
                        )))
                    })
                    .child(
                        div()
                            .id(("native-file-rows", page))
                            .min_h(px(0.))
                            .flex_1()
                            .overflow_y_scroll()
                            .child(
                                div()
                                    .min_h_full()
                                    .flex()
                                    .flex_col()
                                    .children(
                                        listing
                                            .entries
                                            .iter()
                                            .enumerate()
                                            .skip(page * ROWS_PER_PAGE)
                                            .take(ROWS_PER_PAGE)
                                            .map(|(i, entry)| self.file_row(entry, i, ticket, cx)),
                                    )
                                    .child(region),
                            ),
                    );
            }
            frame
        } else {
            let old_files = self
                .active_pane()
                .and_then(|pane| self.files.get(&pane.entity_id()));
            frame
                .child(div().text_sm().child(tr(cx, M::FilesConnectSsh)))
                .when(
                    old_files.is_some_and(|files| files.change.is_some()),
                    |frame| frame.child(div().text_xs().child(tr(cx, M::WaitTrueRemoteReceipt))),
                )
                .children(
                    old_files
                        .and_then(|files| files.change_notice.as_ref())
                        .map(|notice| {
                            div()
                                .text_xs()
                                .child(notice.localized_text(i18n::active(cx).effective))
                        }),
                )
        };
        let open_editor = self.active_pane().map(Entity::entity_id).filter(|owner| {
            self.documents.contains_key(owner) && self.shown_editor != Some(*owner)
        });
        body.children(open_editor.map(|owner| {
            div().px_2().pb_1().child(
                Button::new("resume-remote-editor")
                    .small()
                    .ghost()
                    .label(tr(cx, M::ReturnRemoteEditor))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_editor(owner, window, cx);
                    })),
            )
        }))
        .child(frame)
        .children(
            self.active_pane()
                .and_then(|pane| self.render_single_change_ack(pane.entity_id(), cx)),
        )
        .children(
            self.active_pane()
                .and_then(|pane| self.render_batch_delete_receipt(pane.entity_id(), cx)),
        )
        .children(
            self.active_pane()
                .and_then(|pane| self.render_tree_receipt(pane.entity_id(), cx)),
        )
        .children(self.render_transfer_retry(cx))
        .when(!self.transfers.is_empty(), |body| {
            body.child(self.transfer_queue(cx))
        })
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EditorLocationTicket, EntityId, Entry, Listing, UploadState, apply_cwd_listing, page_count,
        remote_parent, shell_path, transfer_caption, upload_target,
    };

    fn queue_test_row(id: usize, owner: u64, generation: u64, download: bool) -> super::Transfer {
        super::Transfer {
            owner: EntityId::from(owner),
            generation,
            id,
            directory: format!("/accepted/{id}"),
            download,
            tree_upload: !download,
            owner_name: format!("owner-{owner}"),
            local_name: format!("local-{id}"),
            work: super::TransferWork::Waiting(Box::new(super::TransferSpec {
                local: std::path::PathBuf::from(format!("local-{id}")),
                tree: !download,
                source_stamp: None,
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            })),
            state: UploadState::Queued,
            retry_spec: None,
            retry_after_listing: None,
            retry_note: None,
            retry_of: None,
            retried_as: None,
        }
    }

    #[test]
    fn upload_dispatch_spec_requires_exact_admitted_source_type_and_path() {
        use super::TransferSpec;
        use session_core::sftp::LocalSourceStamp;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        std::fs::write(&path, b"file").unwrap();
        let stamp = LocalSourceStamp::capture(&path, false).unwrap();
        assert!(
            TransferSpec {
                local: path.clone(),
                tree: false,
                source_stamp: Some(stamp.clone()),
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            }
            .upload_source()
            .is_ok()
        );
        assert!(
            TransferSpec {
                local: path.clone(),
                tree: true,
                source_stamp: Some(stamp.clone()),
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            }
            .upload_source()
            .is_err()
        );
        assert!(
            TransferSpec {
                local: temp.path().join("other"),
                tree: false,
                source_stamp: Some(stamp),
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            }
            .upload_source()
            .is_err()
        );
        assert!(
            TransferSpec {
                local: path,
                tree: false,
                source_stamp: None,
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            }
            .upload_source()
            .is_err()
        );
    }

    #[test]
    fn download_dispatch_requires_exact_selected_destination_not_recapture() {
        use super::TransferSpec;
        use session_core::sftp::{LocalDestinationStamp, LocalSourceStamp};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("target");
        let stamp = LocalDestinationStamp::capture(&path).unwrap();
        assert!(
            TransferSpec {
                local: path.clone(),
                tree: false,
                source_stamp: None,
                destination_stamp: Some(stamp.clone()),
                remote_stamp: None,
                retrying: false,
            }
            .download_target()
            .is_ok()
        );
        assert!(
            TransferSpec {
                local: tmp.path().join("other"),
                tree: true,
                source_stamp: None,
                destination_stamp: Some(stamp.clone()),
                remote_stamp: None,
                retrying: false,
            }
            .download_target()
            .is_err()
        );
        assert!(
            TransferSpec {
                local: path.clone(),
                tree: false,
                source_stamp: None,
                destination_stamp: None,
                remote_stamp: None,
                retrying: false,
            }
            .download_target()
            .is_err()
        );
        let source = tmp.path().join("source");
        std::fs::write(&source, b"source").unwrap();
        let original = LocalSourceStamp::capture(&source, false).unwrap();
        assert!(
            TransferSpec {
                local: path,
                tree: false,
                source_stamp: Some(original),
                destination_stamp: Some(stamp),
                remote_stamp: None,
                retrying: false,
            }
            .download_target()
            .is_err()
        );
    }

    #[test]
    fn mixed_download_queue_adapter_keeps_captured_types_targets_and_owner_after_pause() {
        use super::{Direction, FileTicket, Transfer, drain_transfer_rows};
        let ticket = FileTicket {
            owner: EntityId::from(31_u64),
            generation: 7,
            context: 10,
            revision: 2,
        };
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().to_path_buf();
        let entries = [
            Entry {
                name: "file".into(),
                path: "/r/file".into(),
                is_dir: false,
                is_regular: true,
                size: Some(1),
                modified: Some(2),
            },
            Entry {
                name: "目录".into(),
                path: "/r/目录".into(),
                is_dir: true,
                is_regular: false,
                size: None,
                modified: Some(2),
            },
        ];
        let binding = session_core::sftp::LocalDestinationParent::capture(&parent).unwrap();
        let specs =
            session_core::sftp::batch_download_specs("/r", &entries, binding.path()).unwrap();
        let mut rows: Vec<_> = specs
            .into_iter()
            .enumerate()
            .map(|(id, spec)| {
                let stamp = binding.target(&spec.local).unwrap();
                Transfer::waiting_download(ticket, id, spec, stamp, None, "fixture".into())
            })
            .collect();
        let mut calls = Vec::new();
        let mut submit = |lane, path: &str, spec: super::TransferSpec| {
            let tree = spec.tree;
            let stamp = spec.download_target().expect("exact admitted destination");
            calls.push((lane, path.to_owned(), stamp.path().to_path_buf(), tree));
            Some(Err("fixture rejection".into()))
        };
        let live = |lane: super::Lane<EntityId>| {
            lane.owner == ticket.owner && lane.generation == ticket.generation
        };
        assert!(!drain_transfer_rows(&mut rows, true, 3, live, &mut submit));
        assert!(drain_transfer_rows(&mut rows, false, 3, live, &mut submit));
        assert!(!drain_transfer_rows(&mut rows, false, 3, live, &mut submit));
        assert_eq!(calls.len(), 2);
        for (call, entry) in calls.iter().zip(entries) {
            assert_eq!(call.0.owner, ticket.owner);
            assert_eq!(call.0.generation, ticket.generation);
            assert_eq!(call.0.direction, Direction::Download);
            assert_eq!(call.1, entry.path);
            assert_eq!(call.2, parent.join(entry.name));
            assert_eq!(call.3, entry.is_dir);
        }
    }

    #[test]
    fn single_unknown_receipt_requires_exact_current_operation_id() {
        let mut notice = Some(super::ChangeNotice::Unknown {
            id: 11,
            directory: "/work".into(),
            target: None,
        });
        assert!(!super::clear_exact_unknown_notice(&mut notice, 10));
        assert!(notice.is_some());
        assert!(super::clear_exact_unknown_notice(&mut notice, 11));
        assert!(!super::clear_exact_unknown_notice(&mut notice, 11));
    }

    #[test]
    fn old_single_change_terminal_receipt_is_not_invented_or_refreshed_into_new_generation() {
        use super::{ChangeNotice, ChangeTarget, terminal_change_receipt};
        use session_core::sftp::ChangeState;
        let target = Some(ChangeTarget::Delete("/work/file".into()));
        assert!(
            terminal_change_receipt(ChangeState::Publishing, 9, 3, Some(4), "/work", &target)
                .is_none()
        );
        assert!(
            terminal_change_receipt(ChangeState::Queued, 9, 3, None, "/work", &target).is_none()
        );
        let (result, refresh) =
            terminal_change_receipt(ChangeState::Complete, 9, 3, Some(4), "/work", &target)
                .unwrap();
        assert!(!refresh);
        assert!(result.text().contains("上一连接代次"));
        assert!(result.text().contains("确认完成"));
        assert!(
            terminal_change_receipt(ChangeState::Complete, 9, 3, Some(3), "/work", &target)
                .unwrap()
                .1
        );
        let (result, refresh) =
            terminal_change_receipt(ChangeState::Unknown, 9, 3, Some(4), "/work", &target).unwrap();
        assert!(!refresh);
        assert!(matches!(&result, ChangeNotice::Unknown { id: 9, .. }));
        assert!(result.text().contains("/work/file"));
        let (result, refresh) = terminal_change_receipt(
            ChangeState::Rejected("fixture".into()),
            9,
            3,
            None,
            "/work",
            &target,
        )
        .unwrap();
        assert!(!refresh);
        assert!(result.text().contains("fixture"));
        let (result, refresh) =
            terminal_change_receipt(ChangeState::Cancelled, 9, 3, None, "/work", &target).unwrap();
        assert!(!refresh);
        assert!(result.text().contains("发布前已取消"));
    }

    #[test]
    fn queue_dispatches_only_captured_targets_once_after_resume() {
        use super::{Direction, Phase, drain_transfer_rows};
        let a = EntityId::from(11);
        let b = EntityId::from(12);
        let mut rows = vec![
            queue_test_row(1, 11, 3, false),
            queue_test_row(2, 11, 2, false), // obsolete generation
            queue_test_row(3, 12, 8, true),
            queue_test_row(4, 12, 8, true), // cancelled before dispatch
        ];
        rows[3].cancel();
        assert!(rows[3].finished());
        let current = |lane: super::Lane<EntityId>| {
            (lane.owner == a && lane.generation == 3) || (lane.owner == b && lane.generation == 8)
        };
        let mut calls = Vec::new();
        let mut submit = |lane, remote: &str, spec: super::TransferSpec| {
            calls.push((lane, remote.to_owned(), spec.local, spec.tree));
            Some(Err("fixture rejected request".into()))
        };
        assert!(drain_transfer_rows(
            &mut rows,
            true,
            3,
            current,
            &mut submit
        ));
        assert_eq!(rows[1].row().phase, Phase::Cancelled);
        assert!(!rows[0].finished());
        assert!(!rows[0].remove_allowed());
        assert!(!drain_transfer_rows(
            &mut rows,
            true,
            3,
            current,
            &mut submit
        ));
        assert!(drain_transfer_rows(
            &mut rows,
            false,
            3,
            current,
            &mut submit
        ));
        assert!(!drain_transfer_rows(
            &mut rows,
            false,
            3,
            current,
            &mut submit
        ));
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.owner, a);
        assert_eq!(calls[0].0.direction, Direction::Upload);
        assert_eq!(calls[0].1, "/accepted/1");
        assert_eq!(calls[0].2, std::path::PathBuf::from("local-1"));
        assert!(calls[0].3);
        assert_eq!(calls[1].0.owner, b);
        assert_eq!(calls[1].0.direction, Direction::Download);
        assert_eq!(calls[1].1, "/accepted/3");
        assert_eq!(rows[0].row().phase, Phase::Failed);
        assert!(rows[0].remove_allowed());
        assert!(rows[0].needs_acknowledgement());
        assert_eq!(rows[2].row().phase, Phase::Failed);
        assert_eq!(rows[3].row().phase, Phase::Cancelled);
        assert!(!rows[3].needs_acknowledgement());
    }

    #[test]
    fn queue_rechecks_recipient_at_submission_without_retargeting() {
        let mut rows = vec![queue_test_row(5, 11, 3, false)];
        let mut attempts = 0;
        assert!(super::drain_transfer_rows(
            &mut rows,
            false,
            3,
            |_| true,
            |_, _, _| {
                attempts += 1;
                None // exact owner/generation no longer available in adapter
            }
        ));
        assert_eq!(attempts, 1);
        assert_eq!(rows[0].row().phase, super::Phase::Cancelled);
        assert!(!super::drain_transfer_rows(
            &mut rows,
            false,
            3,
            |_| true,
            |_, _, _| { panic!("cancelled row must never dispatch again") }
        ));
    }

    #[test]
    fn equivalent_cwd_leaves_listing_and_all_ticket_components_unchanged() {
        let old = Listing {
            path: "/remote/kept".into(),
            entries: vec![],
            skipped: 1,
        };
        let mut shown = Some(old.clone());
        let (mut page, mut revision) = (2, 77);
        assert!(!apply_cwd_listing(
            &mut shown,
            &mut page,
            &mut revision,
            Listing {
                skipped: 0,
                ..old.clone()
            },
        ));
        assert_eq!((shown, page, revision), (Some(old), 2, 77));
    }

    #[test]
    fn successful_non_equivalent_cwd_replaces_listing_with_new_revision() {
        let old = Listing {
            path: "/remote/kept".into(),
            entries: vec![],
            skipped: 0,
        };
        let new = Listing {
            path: "/mnt/localhome/测试".into(),
            ..old.clone()
        };
        let mut shown = Some(old);
        let (mut page, mut revision) = (2, 77);
        assert!(apply_cwd_listing(
            &mut shown,
            &mut page,
            &mut revision,
            new.clone()
        ));
        assert_eq!((shown, page, revision), (Some(new), 0, 78));
    }

    #[test]
    fn upload_target_only_accepts_current_listing_or_a_directory_entry() {
        let listing = Listing {
            path: "/remote".into(),
            entries: vec![
                Entry {
                    name: "child".into(),
                    path: "/remote/child".into(),
                    is_dir: true,
                    is_regular: false,
                    size: None,
                    modified: None,
                },
                Entry {
                    name: "file".into(),
                    path: "/remote/file".into(),
                    is_dir: false,
                    is_regular: true,
                    size: Some(1),
                    modified: None,
                },
            ],
            skipped: 0,
        };
        assert!(upload_target(Some(&listing), "/remote"));
        assert!(upload_target(Some(&listing), "/remote/child"));
        assert!(!upload_target(Some(&listing), "/remote/file"));
        assert!(!upload_target(Some(&listing), "/remote/stale"));
        assert!(!upload_target(None, "/remote"));
    }

    #[test]
    fn directory_transfer_status_distinguishes_upload_from_download() {
        assert_eq!(
            transfer_caption(&UploadState::TreeScanning, false),
            "正在核对本地目录清单…"
        );
        assert_eq!(
            transfer_caption(&UploadState::TreeScanning, true),
            "正在核对远端目录清单…"
        );
        let running = UploadState::TreeRunning {
            bytes: 3,
            total: 7,
            files: 1,
            file_count: 2,
        };
        assert_eq!(
            transfer_caption(&running, false),
            "上传目录中 1/2 个文件，3/7 B"
        );
        assert_eq!(
            transfer_caption(&running, true),
            "下载目录中 1/2 个文件，3/7 B"
        );
    }

    #[test]
    fn english_receipts_do_not_conflate_partial_unknown_or_success() {
        use super::{
            ChangeNotice, ChangeTarget, Locale, terminal_change_receipt, transfer_caption_for,
        };
        let locale = Locale::English;
        let outcome = transfer_caption_for(
            &UploadState::TreeRunning {
                bytes: 3,
                total: 7,
                files: 1,
                file_count: 2,
            },
            true,
            locale,
        );
        assert!(outcome.contains("1/2 files") && outcome.contains("3/7 B"));
        assert_ne!(
            outcome,
            transfer_caption_for(&UploadState::Complete, true, locale)
        );
        let directory = "/root/雪";
        let (unknown, refresh) = terminal_change_receipt(
            super::ChangeState::Unknown,
            9,
            1,
            Some(2),
            directory,
            &Some(ChangeTarget::Delete("/root/雪/file".into())),
        )
        .unwrap();
        assert!(matches!(&unknown, ChangeNotice::Unknown { .. }) && !refresh);
        let shown = unknown.localized_text(locale);
        assert!(
            shown.contains("not confirmed")
                && shown.contains("no automatic retry")
                && shown.contains(directory)
        );
        let (done, refresh) = terminal_change_receipt(
            super::ChangeState::Complete,
            9,
            1,
            Some(2),
            directory,
            &None,
        )
        .unwrap();
        let shown = done.localized_text(locale);
        assert!(
            !refresh
                && shown.contains("Previous connection generation")
                && shown.contains("confirmed complete")
        );
    }
    #[test]
    fn large_directories_have_reachable_last_page() {
        assert_eq!(page_count(0), 1);
        assert_eq!(page_count(200), 1);
        assert_eq!(page_count(201), 2);
    }

    #[test]
    fn editor_location_identity_distinguishes_same_path_reopen_and_save_as() {
        let ticket = EditorLocationTicket {
            owner: EntityId::from(1_u64),
            document: EntityId::from(2_u64),
            presentation: 3,
            generation: 4,
            path: "/mnt/localhome/u/x".into(),
        };
        assert_eq!(remote_parent(&ticket.path), "/mnt/localhome/u");
        assert_ne!(
            ticket,
            EditorLocationTicket {
                document: EntityId::from(9_u64),
                ..ticket.clone()
            }
        );
        assert_ne!(
            ticket,
            EditorLocationTicket {
                presentation: 5,
                ..ticket.clone()
            }
        );
        assert_ne!(
            ticket,
            EditorLocationTicket {
                generation: 5,
                ..ticket.clone()
            }
        );
        assert_ne!(
            ticket,
            EditorLocationTicket {
                path: "/mnt/localhome/u/y".into(),
                ..ticket.clone()
            }
        );
        assert_ne!(
            ticket,
            EditorLocationTicket {
                owner: EntityId::from(7_u64),
                ..ticket.clone()
            }
        );
    }

    #[test]
    fn remote_parent_keeps_root_and_server_home_segments() {
        assert_eq!(remote_parent("/"), "/");
        assert_eq!(remote_parent("/mnt/localhome/denis"), "/mnt/localhome");
        assert_eq!(remote_parent("/odd name/"), "/");
    }

    #[test]
    fn path_insertion_preserves_quotes_spaces_and_has_no_enter() {
        assert_eq!(shell_path("/tmp/a'b c"), Some("'/tmp/a'\\''b c'".into()));
        assert_eq!(shell_path("/tmp/a\nb"), None);
        assert_eq!(shell_path("relative"), None);
        assert_eq!(shell_path("/tmp/a\u{2028}b"), None);
        assert_eq!(shell_path("/tmp/a\u{2029}b"), None);
    }
}
