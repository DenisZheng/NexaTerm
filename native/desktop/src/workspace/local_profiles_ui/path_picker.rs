//! Owned, inert native path chooser. The result can only fill the original
//! draft field; it never prepares/reviews/launches a program or writes a
//! template. The pending chooser is the only inactive-window exception.
use super::*;
use crate::localization::{UiMessage, active};
use std::path::{Component, PathBuf};

static PICKER_BUSY: AtomicBool = AtomicBool::new(false);
struct Permit;
impl Permit {
    fn acquire() -> Option<Self> {
        PICKER_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(Self)
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        PICKER_BUSY.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub(super) enum Target {
    SelectorExecutable,
    SelectorCwd,
    EditorExecutable(Rc<()>),
    EditorCwd(Rc<()>),
}
impl Target {
    fn executable(&self) -> bool {
        matches!(self, Self::SelectorExecutable | Self::EditorExecutable(_))
    }
}
#[derive(Clone, Eq, PartialEq)]
enum Selection {
    Chosen(String),
    Cancelled,
    Invalid,
}
fn chosen_path(paths: Option<Vec<PathBuf>>) -> Selection {
    let Some(mut paths) = paths else {
        return Selection::Cancelled;
    };
    if paths.len() != 1 {
        return Selection::Invalid;
    }
    let path = paths.remove(0);
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Selection::Invalid;
    }
    match path.into_os_string().into_string() {
        Ok(value)
            if !value.is_empty()
                && value.len() <= MAX_ARG_BYTES
                && !value.chars().any(char::is_control) =>
        {
            Selection::Chosen(value)
        }
        _ => Selection::Invalid,
    }
}
enum Stage {
    Waiting,
    Returned(Selection),
}
pub(super) struct Picker {
    ticket: Rc<()>,
    panel: Rc<()>,
    owner: Owner,
    target: Target,
    field: EntityId,
    before: String,
    choice: Option<Choice>,
    override_cwd: bool,
    stage: Stage,
}

fn exact_result(
    expected: &Rc<()>,
    supplied: &Rc<()>,
    field: EntityId,
    current: EntityId,
    before: &str,
    current_value: &str,
) -> bool {
    Rc::ptr_eq(expected, supplied) && field == current && before == current_value
}

impl LocalProfilesSetup {
    fn picker_field(&self, target: &Target) -> Option<Entity<InputState>> {
        match target {
            Target::SelectorExecutable
                if self.editor.is_none() && self.selected == Some(Choice::Custom) =>
            {
                Some(self.executable.clone())
            }
            Target::SelectorCwd
                if self.editor.is_none()
                    && (matches!(self.selected, Some(Choice::Custom | Choice::Detected(_)))
                        || matches!(self.selected, Some(Choice::Saved(_)))
                            && self.saved_cwd_override) =>
            {
                Some(self.cwd.clone())
            }
            Target::EditorExecutable(ticket) => self.editor.as_ref()?.picker_field(ticket, true),
            Target::EditorCwd(ticket) => self.editor.as_ref()?.picker_field(ticket, false),
            _ => None,
        }
    }
}

impl Workspace {
    fn picker_owned(&self, ticket: &Rc<()>, window: &Window, cx: &App) -> bool {
        let Some(p) = self.local_profiles_setup.as_ref() else {
            return false;
        };
        let Some(picker) = p.picker.as_ref() else {
            return false;
        };
        let Some(field) = p.picker_field(&picker.target) else {
            return false;
        };
        Rc::ptr_eq(&p.ticket, &picker.panel)
            && picker.owner == self.local_profiles_owner(window, cx)
            && picker.owner == p.owner
            && picker.choice == p.selected
            && picker.override_cwd == p.saved_cwd_override
            && self.local_template_commit.is_none()
            && self.local_profiles_surface_clear(cx)
            && !cx.has_active_drag()
            && exact_result(
                &picker.ticket,
                ticket,
                picker.field,
                field.entity_id(),
                &picker.before,
                &field.read(cx).value(),
            )
    }

    pub(super) fn open_local_path_picker(
        &mut self,
        panel: &Rc<()>,
        target: Target,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.local_profiles_live(panel, w, cx) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_ref() else {
            return;
        };
        if p.picker.is_some() {
            return;
        }
        let Some(field) = p.picker_field(&target) else {
            return;
        };
        let Some(permit) = Permit::acquire() else {
            if let Some(p) = self.local_profiles_setup.as_mut() {
                p.notice = Some(UiMessage::ShellPathPickerBusy.text(locale).into());
                cx.notify();
            }
            return;
        };
        // Before allowing native dialog deactivation, revoke every review and
        // explicitly erase one-time environment draft values. Only the inert
        // picker has a temporary authority to fill one field.
        p.scope.focus(w, cx);
        self.clear_local_environment_draft(w, cx);
        self.invalidate_local_profiles_review(cx);
        let owner = self.local_profiles_owner(w, cx);
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        let ticket = Rc::new(());
        let executable = target.executable();
        p.picker = Some(Picker {
            ticket: ticket.clone(),
            panel: panel.clone(),
            owner,
            target,
            field: field.entity_id(),
            before: field.read(cx).value().to_string(),
            choice: p.selected,
            override_cwd: p.saved_cwd_override,
            stage: Stage::Waiting,
        });
        p.notice = Some(UiMessage::ShellPathPickerWaiting.text(locale).into());
        let response = cx.prompt_for_paths(PathPromptOptions {
            files: executable,
            directories: !executable,
            multiple: false,
            prompt: Some(
                if executable {
                    UiMessage::ShellPathPickExecutable.text(locale)
                } else {
                    UiMessage::ShellPathPickWorkingDirectory.text(locale)
                }
                .into(),
            ),
        });
        cx.spawn_in(w, async move |this, cx| {
            let _permit = permit;
            let selection = match response.await {
                Ok(Ok(paths)) => chosen_path(paths),
                _ => Selection::Cancelled,
            };
            let _ = this.update_in(cx, |this, w, cx| {
                if !this
                    .local_profiles_setup
                    .as_ref()
                    .and_then(|p| p.picker.as_ref())
                    .is_some_and(|p| Rc::ptr_eq(&p.ticket, &ticket))
                {
                    return;
                }
                if !this.picker_owned(&ticket, w, cx) {
                    this.retire_local_profiles_setup(w, cx);
                    return;
                }
                if let Some(picker) = this
                    .local_profiles_setup
                    .as_mut()
                    .and_then(|p| p.picker.as_mut())
                    && matches!(&picker.stage, Stage::Waiting)
                {
                    picker.stage = Stage::Returned(selection);
                    cx.notify();
                }
                // The OS may report dismissal before reactivation. Keep
                // only this inert result until the same window is active.
                this.poll_local_path_picker(w, cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn poll_local_path_picker(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let Some(picker) = self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.picker.as_ref())
        else {
            return;
        };
        let ticket = picker.ticket.clone();
        if !self.picker_owned(&ticket, w, cx) {
            self.retire_local_profiles_setup(w, cx);
            return;
        }
        if !w.is_window_active() || w.has_active_dialog(cx) {
            return;
        }
        if matches!(&picker.stage, Stage::Waiting) {
            return;
        }
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        let Some(picker) = p.picker.take() else {
            return;
        };
        let Some(field) = p.picker_field(&picker.target) else {
            self.retire_local_profiles_setup(w, cx);
            return;
        };
        let Stage::Returned(selection) = picker.stage else {
            return;
        };
        p.scope.focus(w, cx);
        match selection {
            Selection::Chosen(value) => {
                // Resolving executable/cwd metadata is a later explicit
                // review. This action fills literal input only.
                field.update(cx, |input, cx| input.set_value(value, w, cx));
                if let Some(p) = self.local_profiles_setup.as_mut() {
                    p.notice = Some(UiMessage::ShellPathPickerFilled.text(locale).into());
                }
            }
            Selection::Cancelled => {
                p.notice = Some(UiMessage::ShellPathPickerCancelled.text(locale).into())
            }
            Selection::Invalid => {
                p.notice = Some(UiMessage::ShellPathPickerInvalid.text(locale).into())
            }
        }
        cx.notify();
    }

    pub(in crate::workspace) fn retire_local_profiles_on_deactivate(
        &mut self,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ticket) = self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.picker.as_ref())
            .map(|p| p.ticket.clone())
            && self.picker_owned(&ticket, w, cx)
        {
            // Do not treat the native chooser's focus transfer as a new
            // review. All old preparation and env authority was revoked.
            return;
        }
        self.retire_local_profiles_setup(w, cx);
    }

    pub(super) fn path_picker_button(
        &self,
        panel: &Rc<()>,
        target: Target,
        label: &'static str,
        cx: &Context<Self>,
    ) -> Button {
        let token = panel.clone();
        Button::new(match &target {
            Target::SelectorExecutable => "local-pick-executable",
            Target::SelectorCwd => "local-pick-cwd",
            Target::EditorExecutable(_) => "local-template-pick-executable",
            Target::EditorCwd(_) => "local-template-pick-cwd",
        })
        .small()
        .label(label)
        .on_click(cx.listener(move |this, _, w, cx| {
            this.open_local_path_picker(&token, target.clone(), w, cx)
        }))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn picker_accepts_only_one_displayable_absolute_path() {
        assert!(matches!(chosen_path(None), Selection::Cancelled));
        assert!(matches!(chosen_path(Some(vec![])), Selection::Invalid));
        let absolute = if cfg!(windows) {
            PathBuf::from(r"C:\synthetic path\fixture.exe")
        } else {
            PathBuf::from("/tmp/synthetic path/fixture")
        };
        assert!(
            matches!(chosen_path(Some(vec![absolute.clone()])),Selection::Chosen(value) if Path::new(&value)==absolute)
        );
        assert!(matches!(
            chosen_path(Some(vec![absolute.clone(), absolute.clone()])),
            Selection::Invalid
        ));
        assert!(matches!(
            chosen_path(Some(vec![PathBuf::from("relative")])),
            Selection::Invalid
        ));
        assert!(matches!(
            chosen_path(Some(vec![absolute.join("..").join("other")])),
            Selection::Invalid
        ));
        assert!(matches!(
            chosen_path(Some(vec![absolute.join("bad\nname")])),
            Selection::Invalid
        ));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let path = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/invalid\xff".to_vec()));
            assert!(matches!(chosen_path(Some(vec![path])), Selection::Invalid));
        }
    }
    #[::core::prelude::v1::test]
    fn stale_picker_nonce_or_field_or_field_value_never_fills_successor() {
        let nonce = Rc::new(());
        let one = EntityId::from(1_u64);
        let other = EntityId::from(2_u64);
        assert!(exact_result(&nonce, &nonce, one, one, "before", "before"));
        assert!(!exact_result(
            &nonce,
            &Rc::new(()),
            one,
            one,
            "before",
            "before"
        ));
        assert!(!exact_result(
            &nonce, &nonce, one, other, "before", "before"
        ));
        assert!(!exact_result(&nonce, &nonce, one, one, "before", "edited"));
    }
}
