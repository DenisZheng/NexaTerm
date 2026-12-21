use session_core::sftp::{Entry, Listing};
use std::fmt::Write;

/// UI-only spelling: preserve natural Unicode, expose invisible formatting and spaces
/// at the edge of each path component, and bound the path with visible delimiters.
pub(crate) fn delete_path_label(path: &str) -> String {
    let mut label = String::from("「");
    for (index, component) in path.split('/').enumerate() {
        if index != 0 {
            label.push('/');
        }
        let leading_end = component.len() - component.trim_start_matches(' ').len();
        let trailing_start = component.trim_end_matches(' ').len();
        for (offset, ch) in component.char_indices() {
            let edge_space = ch == ' ' && (offset < leading_end || offset >= trailing_start);
            let hidden = ch.is_control()
                || (ch.is_whitespace() && ch != ' ')
                || matches!(
                    ch,
                    '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
                );
            if edge_space || hidden || matches!(ch, '「' | '」' | '\\') {
                write!(&mut label, "\\u{{{:04X}}}", u32::from(ch))
                    .expect("writing to String cannot fail");
            } else {
                label.push(ch);
            }
        }
    }
    label.push('」');
    label
}

pub(crate) struct DeletePrompt<Ticket> {
    pub(crate) ticket: Ticket,
    pub(crate) id: u64,
    pub(crate) directory: String,
    pub(crate) entry: Entry,
}

impl<Ticket: Eq> DeletePrompt<Ticket> {
    pub(crate) fn new(ticket: Ticket, id: u64, listing: &Listing, entry: &Entry) -> Option<Self> {
        if !entry.allows_delete()
            || !listing.entries.contains(entry)
            || entry.path != format!("{}/{}", listing.path.trim_end_matches('/'), entry.name)
        {
            return None;
        }
        Some(Self {
            ticket,
            id,
            directory: listing.path.clone(),
            entry: entry.clone(),
        })
    }

    fn matches(&self, ticket: Ticket, id: u64) -> bool {
        self.ticket == ticket && self.id == id
    }

    pub(crate) fn cancel(pending: &mut Option<Self>, ticket: Ticket, id: u64) -> bool {
        if pending
            .as_ref()
            .is_some_and(|prompt| prompt.matches(ticket, id))
        {
            pending.take();
            true
        } else {
            false
        }
    }

    pub(crate) fn take_confirmed(
        pending: &mut Option<Self>,
        ticket: Ticket,
        id: u64,
        listing: &Listing,
    ) -> Option<Self> {
        let prompt = pending.as_ref()?;
        if !prompt.matches(ticket, id)
            || prompt.directory != listing.path
            || !listing.entries.contains(&prompt.entry)
        {
            return None;
        }
        pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct FileTicket {
        owner: u64,
        context: u64,
        generation: u64,
        revision: u64,
    }

    #[test]
    fn delete_requires_one_exact_confirmation_of_the_same_listing_and_pane() {
        let ticket = FileTicket {
            owner: 7,
            context: 5,
            generation: 3,
            revision: 1,
        };
        let entry = Entry {
            name: "测试 name".into(),
            path: "/work/测试 name".into(),
            is_dir: false,
            is_regular: true,
            size: Some(3),
            modified: Some(8),
        };
        let listing = Listing {
            path: "/work".into(),
            entries: vec![entry.clone()],
            skipped: 0,
        };
        let mut prompt = DeletePrompt::new(ticket, 10, &listing, &entry);
        for stale in [
            FileTicket { owner: 8, ..ticket },
            FileTicket {
                context: 6,
                ..ticket
            },
            FileTicket {
                generation: 4,
                ..ticket
            },
            FileTicket {
                revision: 2,
                ..ticket
            },
        ] {
            assert!(DeletePrompt::take_confirmed(&mut prompt, stale, 10, &listing).is_none());
        }
        assert!(DeletePrompt::take_confirmed(&mut prompt, ticket, 9, &listing).is_none());
        let mut refreshed = listing.clone();
        refreshed.entries[0].size = Some(4);
        assert!(DeletePrompt::take_confirmed(&mut prompt, ticket, 10, &refreshed).is_none());
        refreshed.entries[0] = entry.clone();
        refreshed.path = "/other".into();
        assert!(DeletePrompt::take_confirmed(&mut prompt, ticket, 10, &refreshed).is_none());
        assert!(!DeletePrompt::cancel(&mut prompt, ticket, 9));
        assert!(DeletePrompt::cancel(&mut prompt, ticket, 10));
        assert!(DeletePrompt::take_confirmed(&mut prompt, ticket, 10, &listing).is_none());
        let mut prompt = DeletePrompt::new(ticket, 11, &listing, &entry);
        let confirmed = DeletePrompt::take_confirmed(&mut prompt, ticket, 11, &listing).unwrap();
        assert_eq!(confirmed.entry.path, "/work/测试 name");
        assert!(DeletePrompt::take_confirmed(&mut prompt, ticket, 11, &listing).is_none());
    }

    #[test]
    fn deletion_label_escapes_controls_and_edges_without_changing_confirmed_protocol_path() {
        let ticket = FileTicket {
            owner: 1,
            context: 0,
            generation: 2,
            revision: 9,
        };
        let name = " a\u{200B}\u{200D}\u{202E}\u{FEFF} 中 b ";
        let path = format!("/ work/{name}");
        let entry = Entry {
            name: name.into(),
            path: path.clone(),
            is_dir: false,
            is_regular: true,
            size: None,
            modified: None,
        };
        let list = Listing {
            path: "/ work".into(),
            entries: vec![entry.clone()],
            skipped: 0,
        };
        let mut prompt = DeletePrompt::new(ticket, 9, &list, &entry);
        let presented = delete_path_label(&prompt.as_ref().unwrap().entry.path);
        assert_eq!(
            presented,
            r"「/\u{0020}work/\u{0020}a\u{200B}\u{200D}\u{202E}\u{FEFF} 中 b\u{0020}」"
        );
        let committed = DeletePrompt::take_confirmed(&mut prompt, ticket, 9, &list).unwrap();
        assert_eq!(committed.entry.path.as_bytes(), path.as_bytes());
    }
}
