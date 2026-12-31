//! Explicit retry of a proven pre-write ordinary-file failure only. The old
//! receipt remains settled. Confirmation creates a new independently queued
//! attempt on the original live pane/generation; never reroutes or recaptures.
use super::{FileTicket, delete_path_label, remote_parent};
use crate::localization::{FileText, UiMessage as M, file_text, tr};
use crate::{ssh_view::SshView, workspace::Workspace};
use gpui_kit::{
    component::{ActiveTheme, Disableable, Sizable, button::Button},
    *,
};

pub(crate) struct TransferRetryPrompt {
    attempt: usize,
    ticket: FileTicket,
    nonce: u64,
    checking: bool,
    message: Option<String>,
}

impl TransferRetryPrompt {
    fn matches(&self, attempt: usize, ticket: FileTicket, nonce: u64) -> bool {
        self.attempt == attempt && self.ticket == ticket && self.nonce == nonce
    }
}

fn listing_revalidated(
    row: &super::Transfer,
    listing_version: u64,
    listing: &session_core::sftp::Listing,
) -> bool {
    if !row
        .retry_after_listing
        .is_some_and(|after| listing_version > after)
    {
        return false;
    }
    if row.download {
        listing.path == remote_parent(&row.directory)
            && row
                .retry_spec
                .as_ref()
                .and_then(|spec| spec.remote_stamp.as_ref())
                .is_some_and(|stamp| stamp.matches_listing(listing))
    } else {
        // Upload target is a path on the same connection, not an inode.
        listing.path == row.directory
    }
}

impl Workspace {
    /// Render-time check plus an exact FileTicket for the actual event handler.
    /// A new *successful* listing (not a page change or a failed refresh) must
    /// have been observed after the original failure was recorded.
    pub(super) fn retry_origin(&self, id: usize, cx: &App) -> Option<FileTicket> {
        let transfer = self.transfers.iter().find(|row| row.id == id)?;
        if !transfer.retry_available()
            || !self.allows_file_action()
            || self.choosing_transfer_path
            || self.protected_delete_busy(transfer.owner)
            || self.documents.contains_key(&transfer.owner)
            || self
                .pending_editor
                .as_ref()
                .is_some_and(|pending| pending.owner() == transfer.owner)
        {
            return None;
        }
        #[cfg(windows)]
        if self.external_copy_busy {
            return None;
        }
        let pane = self.active_pane()?;
        if pane.entity_id() != transfer.owner
            || pane.read(cx).file_generation() != Some(transfer.generation)
        {
            return None;
        }
        let files = self.files.get(&transfer.owner)?;
        if files.pending.is_some()
            || !files.refresh_after.is_empty()
            || files.cwd_probe.is_some()
            || files.error.is_some()
            || files.remote_change_barrier().is_some()
            || files.change_draft.is_some()
            || files.delete_prompt.is_some()
            || files.batch_delete_prompt.is_some()
            || files.comparison.is_some()
        {
            return None;
        }
        let listing = files.listing.as_ref()?;
        let matches = listing_revalidated(transfer, files.listing_version, listing);
        let ticket = files.ticket(transfer.owner, self.files_context)?;
        (matches && ticket.generation == transfer.generation).then_some(ticket)
    }

    fn retry_action_live(&self, id: usize, ticket: FileTicket, window: &Window, cx: &App) -> bool {
        self.retry_origin(id, cx) == Some(ticket) && self.ticket_pane(ticket, window, cx).is_some()
    }

    pub(super) fn request_transfer_retry(
        &mut self,
        id: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ticket) = self.retry_origin(id, cx) else {
            return;
        };
        if !self.retry_action_live(id, ticket, window, cx) {
            return;
        }
        let nonce = self.next_transfer_retry_nonce;
        self.next_transfer_retry_nonce = nonce.checked_add(1).expect("retry nonce exhausted");
        self.transfer_retry = Some(TransferRetryPrompt {
            attempt: id,
            ticket,
            nonce,
            checking: false,
            message: None,
        });
        cx.notify();
    }

    fn confirm_transfer_retry(
        &mut self,
        id: usize,
        ticket: FileTicket,
        nonce: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.retry_action_live(id, ticket, window, cx)
            || !self
                .transfer_retry
                .as_ref()
                .is_some_and(|prompt| prompt.matches(id, ticket, nonce) && !prompt.checking)
        {
            return;
        }
        let Some(row) = self.transfers.iter().find(|row| row.id == id) else {
            return;
        };
        let Some(spec) = row.retry_spec.clone() else {
            return;
        };
        let direction = row.row().lane.direction;
        let remote = row.directory.clone();
        let prompt = self.transfer_retry.as_mut().expect("checked prompt");
        prompt.checking = true;
        prompt.message = None;
        cx.notify();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let verified = executor
                .spawn(async move { spec.verify_retry_identity(direction, &remote) })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.finish_transfer_retry(id, ticket, nonce, verified, window, cx);
                });
            });
        })
        .detach();
    }

    fn finish_transfer_retry(
        &mut self,
        id: usize,
        ticket: FileTicket,
        nonce: u64,
        verified: Result<(), String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // Only the currently visible exact confirmation may consume a valid
        // result. A replaced/cancelled prompt or removed receipt is harmless.
        if !self
            .transfer_retry
            .as_ref()
            .is_some_and(|p| p.matches(id, ticket, nonce) && p.checking)
        {
            return;
        }
        if !self.retry_action_live(id, ticket, window, cx) {
            self.transfer_retry = None;
            cx.notify();
            return;
        }
        if let Err(reason) = verified {
            if let Some(row) = self.transfers.iter_mut().find(|row| row.id == id) {
                // Keep the original failure receipt, but a lost/changed
                // admission identity requires new selection, not another retry.
                row.retire_retry(format!("原本地对象无法核对，请重新选择：{reason}"));
            }
            self.transfer_retry = None;
            self.editor_notice(ticket.owner, format!("不能重试，请重新选择：{reason}"));
            cx.notify();
            return;
        }
        if !self.admit_transfers(1) {
            let prompt = self.transfer_retry.as_mut().expect("checked prompt");
            prompt.checking = false;
            prompt.message = Some("传输列表已满，请核对并移除其他记录；此次未入队。".into());
            cx.notify();
            return;
        }
        let new_id = self.next_transfer;
        let Some(next) = self
            .transfers
            .iter_mut()
            .find(|row| row.id == id)
            .and_then(|row| row.new_retry_attempt(new_id))
        else {
            self.transfer_retry = None;
            cx.notify();
            return;
        };
        self.next_transfer = new_id.checked_add(1).expect("transfer ID exhausted");
        self.transfers.push(next);
        self.transfer_retry = None;
        // Do not submit here. The ordinary queue's pause, lane identity and
        // concurrency rules control the new attempt's eventual dispatch.
        cx.notify();
    }

    fn cancel_transfer_retry(
        &mut self,
        id: usize,
        ticket: FileTicket,
        nonce: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.ticket_pane(ticket, window, cx).is_some()
            && self
                .transfer_retry
                .as_ref()
                .is_some_and(|prompt| prompt.matches(id, ticket, nonce))
        {
            self.transfer_retry = None;
            cx.notify();
        }
    }

    // Retirement is permanent for this receipt. A later same-path object
    // or reconnect cannot restore old retry authority (including ABA).
    pub(super) fn retire_stale_retry_specs(&mut self, panes: &[Entity<SshView>], cx: &App) -> bool {
        let mut changed = false;
        for row in &mut self.transfers {
            if !row.retry_available() {
                continue;
            }
            if !panes.iter().any(|pane| {
                pane.entity_id() == row.owner
                    && pane.read(cx).file_generation() == Some(row.generation)
            }) {
                row.retire_retry("原 SSH 连接代次已结束，请重新选择。".into());
                changed = true;
                continue;
            }
            if row.download
                && let Some(files) = self.files.get(&row.owner)
                && files.generation == Some(row.generation)
                && files.pending.is_none()
                && files.error.is_none()
                && let Some(after) = row.retry_after_listing
                && files.listing_version > after
                && let Some(listing) = &files.listing
                && listing.path == remote_parent(&row.directory)
                && !row
                    .retry_spec
                    .as_ref()
                    .and_then(|spec| spec.remote_stamp.as_ref())
                    .is_some_and(|stamp| stamp.matches_listing(listing))
            {
                row.retire_retry("已观察到远端文件属性或列表项变化，请重新选择。".into());
                changed = true;
            }
        }
        changed
    }

    pub(super) fn expire_transfer_retry(&mut self, window: &Window, cx: &App) -> bool {
        if self.transfer_retry.as_ref().is_some_and(|prompt| {
            !self.retry_action_live(prompt.attempt, prompt.ticket, window, cx)
        }) {
            self.transfer_retry = None;
            true
        } else {
            false
        }
    }

    pub(super) fn render_transfer_retry(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let prompt = self.transfer_retry.as_ref()?;
        let id = prompt.attempt;
        let ticket = prompt.ticket;
        let nonce = prompt.nonce;
        if self.retry_origin(id, cx) != Some(ticket) {
            return None;
        }
        let row = self.transfers.iter().find(|row| row.id == id)?;
        let spec = row.retry_spec.as_ref()?;
        let local = format!("{:?}", spec.local);
        let remote = if row.download {
            row.directory.clone()
        } else {
            // The initial accepted stamped job already validated this leaf.
            let leaf = spec.local.file_name()?.to_str()?;
            format!("{}/{}", row.directory.trim_end_matches('/'), leaf)
        };
        let (from, to) = if row.download {
            (delete_path_label(&remote), local)
        } else {
            (local, delete_path_label(&remote))
        };
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_1()
                .px_1()
                .border_t_1()
                .border_color(cx.theme().border)
                .child(div().text_xs().child(file_text(
                    cx,
                    FileText::RetryAttempt {
                        id,
                        owner: &row.owner_name,
                    },
                )))
                .child(div().text_xs().child(file_text(
                    cx,
                    FileText::RetryOriginalGeneration {
                        generation: ticket.generation,
                    },
                )))
                .child(
                    div()
                        .id(("retry-paths", nonce))
                        .max_h(px(90.))
                        .overflow_x_scroll()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .whitespace_nowrap()
                                .text_xs()
                                .child(format!("{}: {from}", tr(cx, M::Source))),
                        )
                        .child(
                            div()
                                .whitespace_nowrap()
                                .text_xs()
                                .child(format!("{}: {to}", tr(cx, M::Target))),
                        )
                        .children(spec.remote_stamp.as_ref().map(|stamp| {
                            let entry = stamp.entry();
                            div().whitespace_nowrap().text_xs().child(file_text(
                                cx,
                                FileText::RetryRemoteMetadata {
                                    size: entry.size.unwrap_or_default(),
                                    mtime: entry.modified.unwrap_or_default(),
                                },
                            ))
                        })),
                )
                .child(div().text_xs().child(tr(cx, M::RetryReviewPolicy)))
                .children(
                    prompt
                        .message
                        .as_ref()
                        .map(|message| div().text_xs().child(message.clone())),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .child(
                            Button::new(("retry-confirm", nonce))
                                .label(if prompt.checking {
                                    tr(cx, M::Checking)
                                } else {
                                    tr(cx, M::ConfirmEnqueueRetry)
                                })
                                .xsmall()
                                .disabled(prompt.checking)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_transfer_retry(id, ticket, nonce, window, cx)
                                })),
                        )
                        .child(
                            Button::new(("retry-cancel", nonce))
                                .label(tr(cx, M::Cancel))
                                .xsmall()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.cancel_transfer_retry(id, ticket, nonce, window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_files::{
        Direction, Transfer, TransferSpec, TransferWork, UploadState, drain_transfer_rows,
    };
    use session_core::sftp::{
        BatchDownloadSpec, LocalDestinationStamp, LocalSourceStamp, RemoteDownloadStamp,
        SftpOpenFailure,
    };
    use std::path::Path;

    fn ticket() -> FileTicket {
        FileTicket {
            owner: EntityId::from(12_u64),
            context: 4,
            generation: 7,
            revision: 9,
        }
    }

    fn failed_download(path: &Path, stamp: RemoteDownloadStamp) -> Transfer {
        let mut t = Transfer::waiting_download(
            ticket(),
            31,
            BatchDownloadSpec {
                remote: stamp.entry().path.clone(),
                local: path.to_path_buf(),
                tree: false,
            },
            LocalDestinationStamp::capture(path).unwrap(),
            Some(stamp),
            "fixture".into(),
        );
        let TransferWork::Waiting(spec) = std::mem::replace(&mut t.work, TransferWork::Settled)
        else {
            unreachable!()
        };
        t.retry_spec = Some(*spec);
        t.retry_after_listing = Some(2);
        t.state = UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused);
        t
    }

    fn remote_stamp() -> RemoteDownloadStamp {
        RemoteDownloadStamp::capture(&session_core::sftp::Entry {
            name: "file".into(),
            path: "/work/file".into(),
            is_dir: false,
            is_regular: true,
            size: Some(3),
            modified: Some(9),
        })
        .unwrap()
    }

    #[::core::prelude::v1::test]
    fn retry_confirmation_nonce_binds_exact_attempt_owner_context_generation_revision() {
        let origin = ticket();
        let prompt = TransferRetryPrompt {
            attempt: 11,
            ticket: origin,
            nonce: 5,
            checking: false,
            message: None,
        };
        assert!(prompt.matches(11, origin, 5));
        for stale in [
            FileTicket {
                owner: EntityId::from(13_u64),
                ..origin
            },
            FileTicket {
                context: 6,
                ..origin
            },
            FileTicket {
                generation: 8,
                ..origin
            },
            FileTicket {
                revision: 10,
                ..origin
            },
        ] {
            assert!(!prompt.matches(11, stale, 5));
        }
        assert!(!prompt.matches(12, origin, 5));
        assert!(!prompt.matches(11, origin, 6));
    }

    #[::core::prelude::v1::test]
    fn fresh_listing_success_and_original_remote_metadata_required_not_just_path() {
        let temp = tempfile::tempdir().unwrap();
        let stamp = remote_stamp();
        let mut row = failed_download(&temp.path().join("local"), stamp.clone());
        let listing = session_core::sftp::Listing {
            path: "/work".into(),
            entries: vec![stamp.entry().clone()],
            skipped: 0,
        };
        assert!(!listing_revalidated(&row, 2, &listing));
        assert!(listing_revalidated(&row, 3, &listing));
        let mut changed = listing.clone();
        changed.entries[0].modified = Some(10);
        assert!(!listing_revalidated(&row, 3, &changed));
        changed.entries[0] = stamp.entry().clone();
        changed.entries.push(stamp.entry().clone());
        assert!(!listing_revalidated(&row, 3, &changed));
        changed.entries.pop();
        changed.path = "/different".into();
        assert!(!listing_revalidated(&row, 3, &changed));
        row.retire_retry("observed changed attributes".into());
        assert!(!row.retry_available());
        assert_eq!(
            row.state.retry_before_write(),
            Some(SftpOpenFailure::SubsystemRefused)
        );
        assert!(row.needs_acknowledgement());
    }

    #[::core::prelude::v1::test]
    fn only_typed_failure_creates_one_new_attempt_and_old_receipt_stays_failed() {
        let temp = tempfile::tempdir().unwrap();
        let stamp = remote_stamp();
        let mut old = failed_download(&temp.path().join("local"), stamp.clone());
        for forbidden in [
            UploadState::Failed("服务器未启用 SFTP 或拒绝了请求。".into()),
            UploadState::Failed("未收到提交确认".into()),
            UploadState::FailedBeforeWrite(SftpOpenFailure::UnsupportedVersion),
            UploadState::Complete,
            UploadState::Cancelled,
            UploadState::Publishing,
        ] {
            old.state = forbidden;
            assert!(old.new_retry_attempt(32).is_none());
        }
        old.state = UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused);
        assert!(old.retry_available());
        assert!(old.new_retry_attempt(old.id).is_none());
        let new = old.new_retry_attempt(32).unwrap();
        assert_eq!(
            old.state,
            UploadState::FailedBeforeWrite(SftpOpenFailure::SubsystemRefused)
        );
        assert!(old.needs_acknowledgement());
        assert_eq!(old.retried_as, Some(32));
        assert_eq!(new.retry_of, Some(31));
        assert_eq!(new.owner, old.owner);
        assert_eq!(new.generation, old.generation);
        assert_eq!(new.directory, old.directory);
        assert_eq!(new.state, UploadState::Queued);
        assert!(old.new_retry_attempt(33).is_none());
        // Real queue reducer preserves pause and owner and doesn't resubmit
        // original settled receipt. No separate immediate dispatch path.
        let mut rows = vec![old, new];
        let mut calls = 0;
        let current = |lane: super::super::Lane<EntityId>| {
            lane.owner == ticket().owner && lane.generation == ticket().generation
        };
        let mut submit = |lane: super::super::Lane<EntityId>, remote: &str, spec: TransferSpec| {
            calls += 1;
            assert_eq!(lane.direction, Direction::Download);
            assert_eq!(remote, "/work/file");
            assert!(spec.retrying);
            assert_eq!(spec.remote_stamp, Some(stamp.clone()));
            assert!(spec.verify_retry_identity(lane.direction, remote).is_ok());
            Some(Err("test only".into()))
        };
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
        assert_eq!(calls, 1);
        assert!(rows[0].needs_acknowledgement());
        assert_eq!(rows[0].retried_as, Some(32));
        assert!(rows[1].needs_acknowledgement());
        assert!(!rows[1].retry_available());
    }

    #[::core::prelude::v1::test]
    fn retry_requires_original_local_file_stamp_and_no_tree_or_missing_remote_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        std::fs::write(&file, b"same").unwrap();
        let source = LocalSourceStamp::capture(&file, false).unwrap();
        let mut spec = TransferSpec {
            local: file.clone(),
            tree: false,
            source_stamp: Some(source),
            destination_stamp: None,
            remote_stamp: None,
            retrying: false,
        };
        assert!(
            spec.verify_retry_identity(Direction::Upload, "/work")
                .is_ok()
        );
        std::fs::rename(&file, temp.path().join("old")).unwrap();
        std::fs::write(&file, b"same").unwrap();
        assert!(
            spec.verify_retry_identity(Direction::Upload, "/work")
                .is_err()
        );
        spec.tree = true;
        assert!(!spec.retry_candidate(Direction::Upload, "/work"));
        let mut old = failed_download(&temp.path().join("dest"), remote_stamp());
        old.retry_spec.as_mut().unwrap().remote_stamp = None;
        assert!(old.new_retry_attempt(32).is_none());
    }
}
