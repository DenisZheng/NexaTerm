use super::{FileTicket, delete_prompt::DeletePrompt};
use crate::localization::UiMessage as M;
use session_core::profiles::ui_preferences::Locale;
use session_core::sftp::{
    ChangeTask, Entry, Listing,
    delete_batch::{Batch, Outcome, Receipt},
};

pub(super) struct BatchPrompt {
    pub(super) ticket: FileTicket,
    pub(super) id: u64,
    pub(super) directory: String,
    pub(super) entries: Vec<Entry>,
}

impl BatchPrompt {
    pub(super) fn new(
        ticket: FileTicket,
        id: u64,
        listing: &Listing,
        entries: Vec<Entry>,
    ) -> Option<Self> {
        if !(2..=16).contains(&entries.len()) {
            return None;
        }
        let mut unique = std::collections::HashSet::new();
        for entry in &entries {
            // Require stable advertised attributes in a destructive batch.
            if entry.modified.is_none()
                || (entry.is_regular && entry.size.is_none())
                || !unique.insert(&entry.path)
                || listing
                    .entries
                    .iter()
                    .filter(|row| row.path == entry.path)
                    .count()
                    != 1
                || DeletePrompt::new(ticket, id, listing, entry).is_none()
            {
                return None;
            }
        }
        Some(Self {
            ticket,
            id,
            directory: listing.path.clone(),
            entries,
        })
    }

    pub(super) fn matches(
        &self,
        ticket: FileTicket,
        id: u64,
        directory: &str,
        entries: &[Entry],
    ) -> bool {
        self.ticket == ticket
            && self.id == id
            && self.directory == directory
            && self.entries == entries
    }
}

pub(super) struct DeleteBatch {
    pub(super) ticket: FileTicket,
    pub(super) id: u64,
    pub(super) directory: String,
    pub(super) state: Batch<Entry, ChangeTask>,
    pub(super) deadline: std::time::Instant,
}

impl DeleteBatch {
    pub(super) fn new(prompt: BatchPrompt) -> Option<Self> {
        Some(Self {
            ticket: prompt.ticket,
            id: prompt.id,
            directory: prompt.directory,
            state: Batch::new(prompt.entries)?,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(180),
        })
    }

    pub(super) fn observe(task: &ChangeTask) -> Outcome {
        task.state().into()
    }

    pub(super) fn needs_review(&self) -> bool {
        self.state
            .receipts()
            .iter()
            .any(|receipt| *receipt != Receipt::Complete)
    }

    pub(super) fn any_completed(&self) -> bool {
        self.state.receipts().contains(&Receipt::Complete)
    }
}

pub(super) fn receipt_label(receipt: &Receipt, locale: Locale) -> String {
    match receipt {
        Receipt::Waiting => M::BatchWaiting.text(locale).into(),
        Receipt::Accepted => M::BatchAccepted.text(locale).into(),
        Receipt::Complete => M::ConfirmedSuccess.text(locale).into(),
        Receipt::Cancelled => M::CancelledBeforePublish.text(locale).into(),
        Receipt::Rejected(error) => format!("{}: {error}", M::Rejected.text(locale)),
        Receipt::Unknown => M::BatchUnknown.text(locale).into(),
        Receipt::NotSent(reason) => format!("{}: {reason}", M::NotSent.text(locale)),
    }
}

/// The report may belong to an old connection generation; UI authority is
/// display-context + exact pane identity, never the current SSH generation.
pub(super) fn receipt_action_live(
    visible: bool,
    current_context: u64,
    expected_context: u64,
    active: Option<gpui_kit::EntityId>,
    owner: gpui_kit::EntityId,
    sibling_focused: bool,
) -> bool {
    visible && current_context == expected_context && active == Some(owner) && !sibling_focused
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_buttons_require_current_visible_pane_context_even_after_disconnect() {
        let a = gpui_kit::EntityId::from(11_u64);
        let b = gpui_kit::EntityId::from(12_u64);
        assert!(receipt_action_live(true, 3, 3, Some(a), a, false));
        assert!(!receipt_action_live(false, 3, 3, Some(a), a, false));
        assert!(!receipt_action_live(true, 5, 3, Some(a), a, false)); // A→B→A
        assert!(!receipt_action_live(true, 3, 3, Some(b), a, false));
        assert!(!receipt_action_live(true, 3, 3, Some(a), a, true)); // before focus callback
        assert!(!receipt_action_live(true, 3, 3, None, a, false));
    }

    #[test]
    fn actual_prompt_rejects_stale_duplicate_unknown_attributes_and_wrong_directory() {
        let ticket = FileTicket {
            owner: gpui_kit::EntityId::from(17_u64),
            context: 5,
            generation: 2,
            revision: 7,
        };
        let file = Entry {
            name: "a".into(),
            path: "/work/a".into(),
            is_dir: false,
            is_regular: true,
            size: Some(2),
            modified: Some(9),
        };
        let dir = Entry {
            name: "d".into(),
            path: "/work/d".into(),
            is_dir: true,
            is_regular: false,
            size: None,
            modified: Some(9),
        };
        let listing = Listing {
            path: "/work".into(),
            entries: vec![file.clone(), dir.clone()],
            skipped: 0,
        };
        let prompt = BatchPrompt::new(ticket, 3, &listing, listing.entries.clone()).unwrap();
        assert!(prompt.matches(ticket, 3, "/work", &listing.entries));
        assert!(!prompt.matches(ticket, 4, "/work", &listing.entries));
        assert!(!prompt.matches(
            FileTicket {
                generation: 3,
                ..ticket
            },
            3,
            "/work",
            &listing.entries
        ));
        assert!(!prompt.matches(ticket, 3, "/other", &listing.entries));
        assert!(!prompt.matches(ticket, 3, "/work", &[dir.clone(), file.clone()]));
        assert!(BatchPrompt::new(ticket, 3, &listing, vec![file.clone(), file.clone()]).is_none());
        let mut duplicate = listing.clone();
        duplicate.entries.push(file.clone());
        assert!(BatchPrompt::new(ticket, 3, &duplicate, listing.entries.clone()).is_none());
        let mut no_stamp = listing.clone();
        no_stamp.entries[0].modified = None;
        assert!(BatchPrompt::new(ticket, 3, &no_stamp, no_stamp.entries.clone()).is_none());
        let mut not_child = listing.clone();
        not_child.entries[1].path = "/other/d".into();
        assert!(BatchPrompt::new(ticket, 3, &not_child, not_child.entries.clone()).is_none());
    }
}
