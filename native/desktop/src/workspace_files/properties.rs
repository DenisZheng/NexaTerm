use super::{FileState, FileTicket, delete_path_label};
use crate::localization::{self as i18n, UiMessage as M, tr};
use crate::{ssh_view::SshView, workspace::Workspace};
use gpui_kit::{
    component::{
        ActiveTheme, Sizable,
        button::{Button, ButtonVariants},
    },
    *,
};
use session_core::profiles::ui_preferences::Locale;
use session_core::sftp::{FileKind, FileProperties, PropertiesTask};

enum PropertyState<Work> {
    Reading(Work),
    Ready(FileProperties),
    Failed(String),
}

// The response channel belongs to this prompt alone. Replacing/closing it
// drops the old receiver; even a late reply to the same path cannot populate
// a new prompt. The nonce also prevents an old close button from closing it.
pub(super) struct PropertiesPrompt<Ticket, Work = PropertiesTask> {
    ticket: Ticket,
    id: u64,
    path: String,
    state: PropertyState<Work>,
}

impl<Ticket: Copy + Eq, Work> PropertiesPrompt<Ticket, Work> {
    fn new(ticket: Ticket, id: u64, path: String, work: Result<Work, String>) -> Self {
        Self {
            ticket,
            id,
            path,
            state: match work {
                Ok(work) => PropertyState::Reading(work),
                Err(error) => PropertyState::Failed(error),
            },
        }
    }

    fn cancel(current: &mut Option<Self>, ticket: Ticket, id: u64) -> bool {
        if current
            .as_ref()
            .is_some_and(|p| p.ticket == ticket && p.id == id)
        {
            *current = None;
            true
        } else {
            false
        }
    }

    fn poll(
        &mut self,
        read: impl FnOnce(&mut Work) -> Option<Result<FileProperties, String>>,
    ) -> bool {
        let PropertyState::Reading(work) = &mut self.state else {
            return false;
        };
        let Some(result) = read(work) else {
            return false;
        };
        self.state = match result {
            Ok(properties) if properties.path == self.path => PropertyState::Ready(properties),
            Ok(_) => PropertyState::Failed("属性响应路径不匹配，请重试。".into()),
            Err(error) => PropertyState::Failed(error),
        };
        true
    }
}

fn display_kind(kind: Option<FileKind>, locale: Locale) -> &'static str {
    match kind {
        Some(FileKind::Regular) => M::RegularFile.text(locale),
        Some(FileKind::Directory) => M::Directory.text(locale),
        Some(FileKind::Symlink) => M::SymlinkSelf.text(locale),
        Some(FileKind::BlockDevice) => M::BlockDevice.text(locale),
        Some(FileKind::CharacterDevice) => M::CharacterDevice.text(locale),
        Some(FileKind::Fifo) => "FIFO",
        Some(FileKind::Socket) => "Socket",
        Some(FileKind::Other) => M::Other.text(locale),
        None => M::Unknown.text(locale),
    }
}
fn display_number<T: ToString>(value: Option<T>, locale: Locale) -> String {
    value.map_or_else(|| M::Unknown.text(locale).into(), |value| value.to_string())
}
fn display_time(seconds: Option<u32>, locale: Locale) -> String {
    seconds
        .and_then(|seconds| chrono::DateTime::from_timestamp(i64::from(seconds), 0))
        .map_or_else(
            || M::Unknown.text(locale).into(),
            |time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        )
}
#[cfg(test)]
fn property_lines(properties: &FileProperties) -> Vec<String> {
    property_lines_for(properties, Locale::SimplifiedChinese)
}
fn property_lines_for(properties: &FileProperties, locale: Locale) -> Vec<String> {
    let colon = match locale {
        Locale::English => ": ",
        Locale::SimplifiedChinese => "：",
    };
    vec![
        format!(
            "{}{colon}{}",
            M::Type.text(locale),
            display_kind(properties.kind, locale)
        ),
        format!(
            "{}{colon}{}",
            M::SizeBytes.text(locale),
            display_number(properties.size, locale)
        ),
        format!(
            "{}{colon}{}",
            M::PermissionsOctal.text(locale),
            properties.permissions.map_or_else(
                || M::Unknown.text(locale).into(),
                |mode| format!("{mode:04o}")
            )
        ),
        format!(
            "UID{colon}{}  GID{colon}{}",
            display_number(properties.uid, locale),
            display_number(properties.gid, locale)
        ),
        format!(
            "{}{colon}{}",
            M::ModifiedTime.text(locale),
            display_time(properties.modified, locale)
        ),
        format!(
            "{}{colon}{}",
            M::AccessedTime.text(locale),
            display_time(properties.accessed, locale)
        ),
    ]
}
impl Workspace {
    pub(super) fn open_file_properties(
        &mut self,
        ticket: FileTicket,
        path: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.ticket_pane(ticket, window, cx) else {
            return;
        };
        let Some(files) = self.files.get_mut(&ticket.owner) else {
            return;
        };
        if files.pending.is_some()
            || !files
                .listing
                .as_ref()
                .is_some_and(|listing| listing.entries.iter().any(|entry| entry.path == path))
        {
            return;
        }
        let id = files.next_properties_id;
        files.next_properties_id = id.checked_add(1).expect("file properties ID exhausted");
        files.properties = Some(PropertiesPrompt::new(
            ticket,
            id,
            path.to_owned(),
            pane.read(cx).file_properties(path),
        ));
        cx.notify();
    }

    pub(super) fn poll_file_properties(
        &mut self,
        panes: &[Entity<SshView>],
        active: Option<EntityId>,
        window: &Window,
        cx: &App,
    ) -> bool {
        let mut changed = false;
        for pane in panes {
            let owner = pane.entity_id();
            let Some(ticket) = self
                .files
                .get(&owner)
                .and_then(|files| files.properties.as_ref())
                .map(|prompt| prompt.ticket)
            else {
                continue;
            };
            // The same ticket gate used by Files actions validates the active
            // entity, focus, generation, listing revision and context epoch.
            let valid = active == Some(owner) && self.ticket_pane(ticket, window, cx).is_some();
            if let Some(files) = self.files.get_mut(&owner) {
                if !valid {
                    changed |= files.properties.take().is_some();
                } else if let Some(prompt) = &mut files.properties {
                    changed |= prompt.poll(PropertiesTask::poll);
                }
            }
        }
        changed
    }

    pub(super) fn render_file_properties(
        &self,
        ticket: FileTicket,
        files: &FileState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let prompt = files
            .properties
            .as_ref()
            .filter(|prompt| prompt.ticket == ticket)?;
        let id = prompt.id;
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_1()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().text_sm().child(tr(cx, M::RemoteProperties)))
                    .child(
                        Button::new("remote-properties-close")
                            .label(tr(cx, M::CloseDialog))
                            .xsmall()
                            .ghost()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(files) = this.files.get_mut(&ticket.owner)
                                    && PropertiesPrompt::cancel(&mut files.properties, ticket, id)
                                {
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(
                div()
                    .id("remote-properties-path")
                    .w_full()
                    .flex()
                    .overflow_x_scroll()
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_xs()
                            .child(delete_path_label(&prompt.path)),
                    ),
            );
        panel = match &prompt.state {
            PropertyState::Reading(_) => {
                panel.child(div().text_xs().child(tr(cx, M::ReadingProperties)))
            }
            PropertyState::Ready(properties) => panel.children(
                property_lines_for(properties, i18n::active(cx).effective)
                    .into_iter()
                    .map(|line| div().text_xs().child(line)),
            ),
            PropertyState::Failed(error) => panel.child(div().text_xs().child(error.clone())),
        };
        Some(panel.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::{FileKind, FileProperties, PropertiesPrompt, PropertyState, property_lines};

    fn metadata(path: &str) -> FileProperties {
        FileProperties {
            path: path.into(),
            kind: Some(FileKind::Symlink),
            size: Some(0),
            permissions: Some(0),
            uid: Some(0),
            gid: None,
            modified: Some(0),
            accessed: None,
        }
    }

    #[test]
    fn late_close_cannot_close_reopened_same_path_and_old_response_is_not_polled() {
        let first = PropertiesPrompt::new((1, 4), 1, "/same".into(), Ok(1u32));
        let mut shown = Some(first);
        assert!(PropertiesPrompt::cancel(&mut shown, (1, 4), 1));
        shown = Some(PropertiesPrompt::new((1, 4), 2, "/same".into(), Ok(2u32)));
        assert!(!PropertiesPrompt::cancel(&mut shown, (1, 4), 1));
        assert!(!PropertiesPrompt::cancel(&mut shown, (2, 4), 2));
        let current = shown.as_mut().unwrap();
        assert!(current.poll(|work| {
            assert_eq!(*work, 2);
            Some(Ok(metadata("/same")))
        }));
        assert!(matches!(current.state, PropertyState::Ready(_)));
    }

    #[test]
    fn mismatch_and_failure_do_not_present_attributes_and_unknown_is_not_zero() {
        let mut shown = PropertiesPrompt::new(1, 1, "/right".into(), Ok(()));
        assert!(!shown.poll(|_| None));
        assert!(shown.poll(|_| Some(Ok(metadata("/wrong")))));
        assert!(matches!(shown.state, PropertyState::Failed(_)));
        assert!(!shown.poll(|_| panic!("completed response must not be polled again")));
        let lines = property_lines(&metadata("/right"));
        assert!(lines.iter().any(|line| line == "权限（八进制）：0000"));
        assert!(lines.iter().any(|line| line == "UID：0  GID：未知"));
        assert!(
            lines
                .iter()
                .any(|line| line == "修改时间：1970-01-01 00:00:00 UTC")
        );
        assert!(lines.iter().any(|line| line == "访问时间：未知"));
    }
}
