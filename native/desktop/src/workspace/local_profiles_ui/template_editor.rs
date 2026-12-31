//! Device-local template management. All writes are explicit, exact-catalog
//! CAS; accepted write receipts outlive selector focus/closure and no action
//! in this module starts a terminal or modifies an executable.
use super::*;
use crate::localization::{ShellTemplateText, UiMessage, active};
use session_core::profiles::ui_preferences::Locale;
use session_core::{
    local_profiles::ShellKind,
    profiles::local_shell_templates::{ArgumentPersistence, TemplateInput},
};
use std::io::ErrorKind;

#[derive(Clone)]
enum Mode {
    Create,
    Edit(Template),
    Duplicate(Template),
}
impl Mode {
    fn action(&self, locale: Locale) -> &'static str {
        match self {
            Self::Create => UiMessage::ShellTemplateCreate.text(locale),
            Self::Edit(_) => UiMessage::ShellTemplateEdit.text(locale),
            Self::Duplicate(_) => UiMessage::ShellTemplateDuplicate.text(locale),
        }
    }

    fn prior(&self) -> Option<&Template> {
        match self {
            Self::Create => None,
            Self::Edit(row) | Self::Duplicate(row) => Some(row),
        }
    }

    fn mutation(&self, input: TemplateInput) -> Mutation {
        match self {
            Self::Edit(row) => Mutation::Replace(row.clone(), input),
            Self::Create | Self::Duplicate(_) => Mutation::Create(input),
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct Draft {
    label: String,
    kind: ShellKind,
    source: String,
    cwd: String,
    argv: Vec<String>,
}
impl Draft {
    fn valid(&self) -> bool {
        !self.label.trim().is_empty()
            && self.label.chars().count()
                <= session_core::profiles::local_shell_templates::MAX_LABEL_CHARS
            && !self.label.chars().any(char::is_control)
            && self.source.len() <= MAX_ARG_BYTES
            && self.cwd.len() <= MAX_ARG_BYTES
            && self.argv.len() <= MAX_ARGS
            && self
                .argv
                .iter()
                .all(|arg| arg.len() <= MAX_ARG_BYTES && !arg.chars().any(char::is_control))
            && self.argv.iter().map(String::len).sum::<usize>() <= MAX_ARG_TOTAL
            && (self.kind == ShellKind::Custom || self.argv.is_empty())
    }

    fn prepare(&self, locale: Locale) -> Result<ShellReview, String> {
        if !self.valid() {
            return Err(UiMessage::ShellTemplateInvalidFields.text(locale).into());
        }
        if self.kind == ShellKind::Custom {
            ShellReview::custom(
                Path::new(&self.source),
                self.argv.clone(),
                Path::new(&self.cwd),
            )
        } else {
            ShellReview::known_preset(self.kind, Path::new(&self.source), Path::new(&self.cwd))
        }
        .map_err(|error| error.to_string())
    }
}

struct EditorPreparing {
    draft: Draft,
    receiver: Receiver<Result<ShellReview, String>>,
}
struct EditorReview {
    ticket: Rc<()>,
    draft: Draft,
    review: ShellReview,
}
fn exact_review(
    ticket: &Rc<()>,
    actual: &Rc<()>,
    before: &Draft,
    current: &Draft,
    composing: bool,
) -> bool {
    !composing && Rc::ptr_eq(ticket, actual) && before == current
}
pub(super) struct Form {
    ticket: Rc<()>,
    mode: Mode,
    kind: ShellKind,
    label: Entity<InputState>,
    source: Entity<InputState>,
    cwd: Entity<InputState>,
    args: Vec<ArgField>,
    next_arg: u64,
    loaded_prior: bool,
    preparing: Option<EditorPreparing>,
    review: Option<EditorReview>,
    notice: Option<String>,
    _subscriptions: Vec<Subscription>,
}
impl Form {
    fn draft(&self, cx: &App) -> Draft {
        Draft {
            label: self.label.read(cx).value().to_string(),
            kind: self.kind,
            source: self.source.read(cx).value().to_string(),
            cwd: self.cwd.read(cx).value().to_string(),
            argv: self
                .args
                .iter()
                .map(|arg| arg.input.read(cx).value().to_string())
                .collect(),
        }
    }
    fn composing(&self, cx: &App) -> bool {
        self.label.read(cx).is_composing()
            || self.source.read(cx).is_composing()
            || self.cwd.read(cx).is_composing()
            || self
                .args
                .iter()
                .any(|arg| arg.input.read(cx).is_composing())
    }
    fn invalidate(&mut self, locale: Locale) -> bool {
        let review = self.review.take().is_some();
        let preparing = self.preparing.take().is_some();
        if review || preparing {
            self.notice = Some(UiMessage::ShellTemplateReviewRevoked.text(locale).into());
        }
        review || preparing
    }
}
pub(super) struct Delete {
    ticket: Rc<()>,
    row: Template,
}
pub(super) enum TemplateEditor {
    Form(Box<Form>),
    Delete(Delete),
}
impl TemplateEditor {
    pub(super) fn composing(&self, cx: &App) -> bool {
        matches!(self, Self::Form(form) if form.composing(cx))
    }
    pub(super) fn picker_field(
        &self,
        ticket: &Rc<()>,
        executable: bool,
    ) -> Option<Entity<InputState>> {
        let Self::Form(form) = self else { return None };
        if !Rc::ptr_eq(&form.ticket, ticket) {
            return None;
        }
        Some(if executable {
            form.source.clone()
        } else {
            form.cwd.clone()
        })
    }
    fn ticket(&self) -> &Rc<()> {
        match self {
            Self::Form(form) => &form.ticket,
            Self::Delete(delete) => &delete.ticket,
        }
    }
}

enum Mutation {
    Create(TemplateInput),
    Replace(Template, TemplateInput),
    Remove(Template),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Saved,
    Stale,
    FailedOrUnknown,
    NotStarted,
}
impl Outcome {
    fn text(self, locale: Locale) -> &'static str {
        match self {
            Self::Saved => UiMessage::ShellTemplateSaved.text(locale),
            Self::Stale => UiMessage::ShellTemplateStale.text(locale),
            Self::FailedOrUnknown => UiMessage::ShellTemplateUnknown.text(locale),
            Self::NotStarted => UiMessage::ShellTemplateNotStarted.text(locale),
        }
    }
}
impl Mutation {
    fn apply(self, store: &mut TemplateStore) -> Outcome {
        let result = match self {
            Self::Create(input) => store.create(input).map(|_| ()),
            Self::Replace(row, input) => store.replace(&row, input).map(|_| ()),
            Self::Remove(row) => store.remove(&row),
        };
        match result {
            Ok(()) => Outcome::Saved,
            Err(error) if error.kind() == ErrorKind::WouldBlock => Outcome::Stale,
            Err(_) => Outcome::FailedOrUnknown,
        }
    }
}

/// Exact review-only display. Never render stored or draft values in the
/// ordinary template list or a mutation receipt.
fn template_preview(review: &ShellReview, locale: Locale) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs()
        .child(ShellTemplateText::Source([review.source().display().to_string()]).text(locale))
        .child(
            ShellTemplateText::Executable([review.executable().display().to_string()]).text(locale),
        )
        .child(ShellTemplateText::Cwd([review.cwd().display().to_string()]).text(locale))
        .child(ShellTemplateText::ArgCount([review.args().len().to_string()]).text(locale))
        .children(
            review
                .args()
                .iter()
                .enumerate()
                .map(|(i, arg)| div().child(format!("[{}] {:?}", i + 1, arg))),
        )
}

/// One accepted local write, separate from the selector's lifetime. Receiver
/// owns no UI entity; terminal receipt remains until exact acknowledge.
pub(in crate::workspace) struct TemplateCommit {
    ticket: Rc<()>,
    selector: Rc<()>,
    owner: Owner,
    description: String,
    pending: Option<Receiver<(TemplateStore, Outcome)>>,
    outcome: Option<Outcome>,
}
impl TemplateCommit {
    fn acknowledgeable(&self, ticket: &Rc<()>) -> bool {
        Rc::ptr_eq(&self.ticket, ticket) && self.pending.is_none() && self.outcome.is_some()
    }
}

impl Workspace {
    fn editor_current(
        &self,
        panel: &Rc<()>,
        ticket: &Rc<()>,
        w: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.local_template_commit.is_none()
            && self.local_profiles_live(panel, w, cx)
            && self.local_profiles_setup.as_ref().is_some_and(|p| {
                p.template_store.is_some()
                    && p.editor
                        .as_ref()
                        .is_some_and(|e| Rc::ptr_eq(e.ticket(), ticket))
            })
    }
    fn editor_matches(&self, panel: &Rc<()>, editor: &Rc<()>) -> bool {
        self.local_profiles_setup.as_ref().is_some_and(|p| {
            Rc::ptr_eq(&p.ticket, panel)
                && p.editor
                    .as_ref()
                    .is_some_and(|e| Rc::ptr_eq(e.ticket(), editor))
        })
    }
    pub(super) fn invalidate_template_editor_review(&mut self, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        let changed = match p.editor.as_mut() {
            Some(TemplateEditor::Form(form)) => form.invalidate(locale),
            Some(TemplateEditor::Delete(_)) => {
                p.editor = None;
                true
            }
            None => false,
        };
        if changed {
            cx.notify();
        }
    }

    fn open_template_form(
        &mut self,
        panel: &Rc<()>,
        mode: Mode,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.local_profiles_live(panel, w, cx) || self.local_template_commit.is_some() {
            return;
        }
        let Some(p) = self
            .local_profiles_setup
            .as_ref()
            .filter(|p| p.template_store.is_some() && p.editor.is_none())
        else {
            return;
        };
        let (label, kind, source, cwd) = match &mode {
            Mode::Edit(row) | Mode::Duplicate(row) => {
                // Capture and check exact full row, not a reused list index.
                if !p.templates.contains(row) {
                    return;
                }
                let label = if matches!(&mode, Mode::Duplicate(_)) {
                    format!("{} 副本", row.label())
                } else {
                    row.label().to_owned()
                };
                (
                    label,
                    row.kind(),
                    row.executable_source().to_string_lossy().into_owned(),
                    row.cwd_source().to_string_lossy().into_owned(),
                )
            }
            Mode::Create => match p.selected {
                Some(Choice::Detected(i)) if p.detected.get(i).is_some() => {
                    let row = &p.detected[i];
                    (
                        row.kind().label().to_owned(),
                        row.kind(),
                        row.source().to_string_lossy().into_owned(),
                        p.cwd.read(cx).value().to_string(),
                    )
                }
                Some(Choice::Custom) => (
                    String::new(),
                    ShellKind::Custom,
                    p.executable.read(cx).value().to_string(),
                    p.cwd.read(cx).value().to_string(),
                ),
                _ => (
                    String::new(),
                    ShellKind::Custom,
                    String::new(),
                    p.cwd.read(cx).value().to_string(),
                ),
            },
        };
        if let Some(p) = self.local_profiles_setup.as_ref() {
            p.scope.focus(w, cx);
        }
        self.clear_local_environment_draft(w, cx);
        self.invalidate_local_profiles_review(cx);
        let ticket = Rc::new(());
        let label = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(UiMessage::ShellTemplateLabelPlaceholder.text(locale))
                .default_value(label)
        });
        let source = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(UiMessage::ShellTemplateExecutablePlaceholder.text(locale))
                .default_value(source)
        });
        let cwd = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(UiMessage::ShellTemplateCwdPlaceholder.text(locale))
                .default_value(cwd)
        });
        let mut subs = Vec::new();
        for input in [&label, &source, &cwd] {
            let panel = panel.clone();
            let editor = ticket.clone();
            subs.push(cx.subscribe(input, move |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) && this.editor_matches(&panel, &editor) {
                    this.invalidate_template_editor_review(cx);
                }
            }));
        }
        let p = self.local_profiles_setup.as_mut().unwrap();
        p.editor = Some(TemplateEditor::Form(Box::new(Form {
            ticket,
            mode,
            kind,
            label,
            source,
            cwd,
            args: Vec::new(),
            next_arg: 0,
            loaded_prior: false,
            preparing: None,
            review: None,
            notice: None,
            _subscriptions: subs,
        })));
        p.scope.focus(w, cx);
        cx.notify();
    }

    fn open_template_delete(
        &mut self,
        panel: &Rc<()>,
        row: Template,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.local_profiles_live(panel, w, cx) || self.local_template_commit.is_some() {
            return;
        }
        if self.local_profiles_setup.as_ref().is_none_or(|p| {
            p.template_store.is_none() || p.editor.is_some() || !p.templates.contains(&row)
        }) {
            return;
        }
        if let Some(p) = self.local_profiles_setup.as_ref() {
            p.scope.focus(w, cx);
        }
        self.clear_local_environment_draft(w, cx);
        self.invalidate_local_profiles_review(cx);
        let p = self.local_profiles_setup.as_mut().unwrap();
        p.editor = Some(TemplateEditor::Delete(Delete {
            ticket: Rc::new(()),
            row,
        }));
        p.scope.focus(w, cx);
        cx.notify();
    }

    fn make_editor_arg(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        value: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<ArgField> {
        let locale = active(cx).effective;
        let Some(TemplateEditor::Form(form)) = self.local_profiles_setup.as_mut()?.editor.as_mut()
        else {
            return None;
        };
        let id = form.next_arg;
        form.next_arg = id.checked_add(1)?;
        let input = cx.new(|cx| {
            InputState::new(w, cx)
                .placeholder(UiMessage::ShellTemplateArgPlaceholder.text(locale))
                .default_value(value)
        });
        let panel = panel.clone();
        let editor = editor.clone();
        let sub=cx.subscribe(&input,move |this,_,event:&InputEvent,cx|{
            if matches!(event,InputEvent::Change) && this.editor_matches(&panel,&editor)
                && this.local_profiles_setup.as_ref().and_then(|p|p.editor.as_ref()).is_some_and(|e|matches!(e,TemplateEditor::Form(f) if f.args.iter().any(|arg|arg.id==id)))
            {this.invalidate_template_editor_review(cx);}
        });
        Some(ArgField {
            id,
            input,
            _subscription: sub,
        })
    }
    fn add_template_arg(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        if !self.local_profiles_setup.as_ref().and_then(|p|p.editor.as_ref()).is_some_and(|e|matches!(e,TemplateEditor::Form(f) if f.kind==ShellKind::Custom && f.args.len()<MAX_ARGS)){return;}
        let Some(field) = self.make_editor_arg(panel, editor, String::new(), w, cx) else {
            return;
        };
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_mut()
            .and_then(|p| p.editor.as_mut())
        else {
            return;
        };
        form.args.push(field);
        form.invalidate(locale);
        cx.notify();
    }
    fn remove_template_arg(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        id: u64,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_mut()
            .and_then(|p| p.editor.as_mut())
        else {
            return;
        };
        if let Some(i) = form.args.iter().position(|arg| arg.id == id) {
            form.args.remove(i);
            form.invalidate(locale);
            cx.notify();
        }
    }

    fn reveal_template_args(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.editor.as_ref())
        else {
            return;
        };
        if form.loaded_prior || !form.args.is_empty() || form.kind != ShellKind::Custom {
            return;
        }
        let Some(values) = form
            .mode
            .prior()
            .and_then(Template::stored_args)
            .map(<[String]>::to_vec)
        else {
            return;
        };
        let mut fields = Vec::new();
        for value in values {
            let Some(field) = self.make_editor_arg(panel, editor, value, w, cx) else {
                return;
            };
            fields.push(field);
        }
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_mut()
            .and_then(|p| p.editor.as_mut())
        else {
            return;
        };
        form.loaded_prior = true;
        form.args = fields;
        form.invalidate(locale);
        cx.notify();
    }

    fn prepare_template_form(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_mut()
            .and_then(|p| p.editor.as_mut())
        else {
            return;
        };
        if form.preparing.is_some() || form.review.is_some() {
            return;
        }
        let draft = form.draft(cx);
        if !draft.valid() {
            form.notice = Some(UiMessage::ShellTemplateInvalidFields.text(locale).into());
            cx.notify();
            return;
        }
        let snapshot = draft.clone();
        match background_job(move || snapshot.prepare(locale)) {
            Some(receiver) => {
                form.preparing = Some(EditorPreparing { draft, receiver });
                form.notice = None;
            }
            None => {
                form.notice = Some(UiMessage::ShellTemplateOtherProbeBusy.text(locale).into());
            }
        }
        cx.notify();
    }

    pub(super) fn poll_template_editor(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let locale = active(cx).effective;
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        let Some(TemplateEditor::Form(form)) = p.editor.as_mut() else {
            return;
        };
        let Some(preparing) = form.preparing.as_ref() else {
            return;
        };
        let result = match preparing.receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => {
                Err(UiMessage::ShellTemplateProbeIncomplete.text(locale).into())
            }
            Err(TryRecvError::Empty) => return,
        };
        let draft = form
            .preparing
            .take()
            .expect("current editor preparation")
            .draft;
        if form.draft(cx) != draft || form.composing(cx) || !p.scope.contains_focused(w, cx) {
            form.notice = Some(UiMessage::ShellTemplateReviewExpired.text(locale).into());
        } else {
            match result {
                Ok(review) => {
                    form.review = Some(EditorReview {
                        ticket: Rc::new(()),
                        draft,
                        review,
                    });
                    form.notice = None;
                }
                Err(error) => form.notice = Some(error),
            }
        }
        cx.notify();
    }

    fn save_template_form(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        review: &Rc<()>,
        policy: ArgumentPersistence,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        let Some(TemplateEditor::Form(form)) = self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.editor.as_ref())
        else {
            return;
        };
        let Some(prepared) = form.review.as_ref() else {
            return;
        };
        if !Rc::ptr_eq(review, &prepared.ticket) {
            return;
        }
        if !exact_review(
            review,
            &prepared.ticket,
            &prepared.draft,
            &form.draft(cx),
            form.composing(cx),
        ) {
            self.invalidate_template_editor_review(cx);
            return;
        }
        if policy == ArgumentPersistence::ExplicitPlaintext && form.kind != ShellKind::Custom {
            return;
        }
        let input =
            match TemplateInput::from_review(&prepared.draft.label, &prepared.review, policy) {
                Ok(input) => input,
                Err(_) => {
                    if let Some(TemplateEditor::Form(form)) = self
                        .local_profiles_setup
                        .as_mut()
                        .and_then(|p| p.editor.as_mut())
                    {
                        form.notice = Some(UiMessage::ShellTemplateNameInvalid.text(locale).into());
                        cx.notify();
                    }
                    return;
                }
            };
        let description = ShellTemplateText::CommitDescription([
            form.mode.action(locale).to_string(),
            prepared.draft.label.trim().to_string(),
        ])
        .text(locale);
        let mutation = form.mode.mutation(input);
        self.start_template_commit(panel, description, mutation, w, cx);
    }
    fn confirm_template_delete(
        &mut self,
        panel: &Rc<()>,
        editor: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if !self.editor_current(panel, editor, w, cx) {
            return;
        }
        let Some(TemplateEditor::Delete(delete)) = self
            .local_profiles_setup
            .as_ref()
            .and_then(|p| p.editor.as_ref())
        else {
            return;
        };
        let description =
            ShellTemplateText::DeleteDescription([delete.row.label().to_string()]).text(locale);
        let mutation = Mutation::Remove(delete.row.clone());
        self.start_template_commit(panel, description, mutation, w, cx);
    }
    fn start_template_commit(
        &mut self,
        panel: &Rc<()>,
        description: String,
        mutation: Mutation,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        if self.local_template_commit.is_some() || !self.local_profiles_matches(panel) {
            return;
        }
        // Acquire before taking the exact store snapshot. A busy worker must
        // not consume the current draft or silently reopen a newer catalog.
        if PROFILE_JOB_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            if let Some(p) = self.local_profiles_setup.as_mut() {
                p.notice = Some(UiMessage::ShellTemplatePreviousProbe.text(locale).into());
            }
            cx.notify();
            return;
        }
        let guard = JobGuard;
        let owner = self.local_profiles_owner(w, cx);
        let Some(p) = self.local_profiles_setup.as_mut() else {
            return;
        };
        let Some(mut store) = p.template_store.take() else {
            return;
        };
        p.editor = None;
        p.review = None;
        p.preparing = None;
        p.arguments.clear();
        p.selected = None;
        p.templates.clear();
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("nexaterm-local-template-write".into())
            .spawn(move || {
                let _guard = guard;
                let outcome = mutation.apply(&mut store);
                let _ = tx.send((store, outcome));
            })
            .is_ok();
        self.local_template_commit = Some(TemplateCommit {
            ticket: Rc::new(()),
            selector: panel.clone(),
            owner,
            description,
            pending: started.then_some(rx),
            outcome: (!started).then_some(Outcome::NotStarted),
        });
        cx.notify();
    }
    pub(in crate::workspace) fn poll_local_template_commit(
        &mut self,
        w: &Window,
        cx: &mut Context<Self>,
    ) {
        let locale = active(cx).effective;
        let Some(commit) = self.local_template_commit.as_mut() else {
            return;
        };
        let Some(pending) = commit.pending.as_ref() else {
            return;
        };
        let (store, outcome) = match pending.try_recv() {
            Ok((store, outcome)) => (Some(store), outcome),
            Err(TryRecvError::Disconnected) => (None, Outcome::FailedOrUnknown),
            Err(TryRecvError::Empty) => return,
        };
        commit.pending = None;
        commit.outcome = Some(outcome);
        let selector = commit.selector.clone();
        let owner = commit.owner;
        // Only restore the matching still-current selector. An admitted
        // receipt is independent and is never routed to a newer panel.
        if self.local_profiles_matches(&selector)
            && owner == self.local_profiles_owner(w, cx)
            && let Some(p) = self.local_profiles_setup.as_mut()
        {
            if outcome == Outcome::Saved {
                if let Some(store) = store {
                    p.templates = store.templates().to_vec();
                    p.template_store = Some(store);
                }
            } else {
                p.template_store = None;
                p.template_notice = Some(UiMessage::ShellTemplateReload.text(locale).into());
            }
        }
        cx.notify();
    }

    pub(in crate::workspace) fn guard_local_template_commit_close(
        &mut self,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.local_template_commit.is_some() {
            cx.notify();
            return false;
        }
        true
    }
    pub(in crate::workspace) fn render_local_template_commit(
        &self,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let commit = self.local_template_commit.as_ref()?;
        let ticket = commit.ticket.clone();
        Some(
            div()
                .id("local-template-write-receipt")
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .text_xs()
                .child(commit.description.clone())
                .child(
                    commit
                        .outcome
                        .map_or(UiMessage::ShellTemplateWriting.text(locale), |outcome| {
                            outcome.text(locale)
                        }),
                )
                .children(commit.outcome.map(|_| {
                    Button::new("local-template-write-ack")
                        .small()
                        .label(UiMessage::ShellTemplateAcknowledge.text(locale))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this
                                .local_template_commit
                                .as_ref()
                                .is_some_and(|c| c.acknowledgeable(&ticket))
                            {
                                this.local_template_commit = None;
                                cx.notify();
                            }
                        }))
                }))
                .into_any_element(),
        )
    }

    pub(super) fn template_management_controls(
        &self,
        p: &LocalProfilesSetup,
        cx: &Context<Self>,
    ) -> Div {
        let locale = active(cx).effective;
        let panel = p.ticket.clone();
        let enabled = p.template_store.is_some() && self.local_template_commit.is_none();
        let mut d = div().flex().flex_wrap().gap_1().child(
            Button::new("local-template-new")
                .small()
                .label(UiMessage::ShellTemplateCreateButton.text(locale))
                .disabled(!enabled)
                .on_click({
                    let panel = panel.clone();
                    cx.listener(move |this, _, w, cx| {
                        this.open_template_form(&panel, Mode::Create, w, cx)
                    })
                }),
        );
        if let Some(Choice::Saved(i)) = p.selected
            && let Some(row) = p.templates.get(i)
        {
            let edit = row.clone();
            let duplicate = row.clone();
            let delete = row.clone();
            d = d
                .child(
                    Button::new("local-template-edit")
                        .small()
                        .label(UiMessage::ShellTemplateEditButton.text(locale))
                        .disabled(!enabled)
                        .on_click({
                            let token = panel.clone();
                            cx.listener(move |this, _, w, cx| {
                                this.open_template_form(&token, Mode::Edit(edit.clone()), w, cx)
                            })
                        }),
                )
                .child(
                    Button::new("local-template-duplicate")
                        .small()
                        .label(UiMessage::ShellTemplateDuplicateButton.text(locale))
                        .disabled(!enabled)
                        .on_click({
                            let token = panel.clone();
                            cx.listener(move |this, _, w, cx| {
                                this.open_template_form(
                                    &token,
                                    Mode::Duplicate(duplicate.clone()),
                                    w,
                                    cx,
                                )
                            })
                        }),
                )
                .child(
                    Button::new("local-template-delete")
                        .small()
                        .label(UiMessage::ShellTemplateDeleteButton.text(locale))
                        .disabled(!enabled)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_template_delete(&panel, delete.clone(), w, cx)
                        })),
                );
        }
        d
    }
    pub(super) fn render_template_editor(
        &self,
        p: &LocalProfilesSetup,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let locale = active(cx).effective;
        let editor = p.editor.as_ref()?;
        let panel = p.ticket.clone();
        let ticket = editor.ticket().clone();
        let mut d = div()
            .id("local-template-editor")
            .min_h(px(0.))
            .flex_1()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&p.scope)
            .children(p.notice.as_ref().map(|n| div().text_xs().child(n.clone())));
        match editor {
            TemplateEditor::Delete(delete) => {
                let row = &delete.row;
                d = d
                    .child(
                        div()
                            .text_sm()
                            .child(UiMessage::ShellTemplateDeleteReviewTitle.text(locale)),
                    )
                    .child(format!("{} · {}", row.label(), row.kind().label()))
                    .child(
                        ShellTemplateText::ReviewExecutable([row
                            .executable_expected()
                            .display()
                            .to_string()])
                        .text(locale),
                    )
                    .child(
                        ShellTemplateText::ReviewCwd([row.cwd_expected().display().to_string()])
                            .text(locale),
                    )
                    .child(UiMessage::ShellTemplateDeleteWarning.text(locale))
                    .child(
                        Button::new("local-delete-confirm")
                            .small()
                            .primary()
                            .label(UiMessage::ShellTemplateConfirmDelete.text(locale))
                            .on_click({
                                let panel = panel.clone();
                                let ticket = ticket.clone();
                                cx.listener(move |this, _, w, cx| {
                                    this.confirm_template_delete(&panel, &ticket, w, cx)
                                })
                            }),
                    );
            }
            TemplateEditor::Form(form) => {
                d = d
                    .child(
                        div().text_sm().child(
                            ShellTemplateText::FormTitle([form.mode.action(locale).to_string()])
                                .text(locale),
                        ),
                    )
                    .child(div().text_xs().child(
                        ShellTemplateText::ReviewType([form.kind.label().to_string()]).text(locale),
                    ))
                    .children(
                        form.notice
                            .as_ref()
                            .map(|n| div().text_xs().child(n.clone())),
                    );
                if let Some(review) = &form.review {
                    d = d
                        .child(
                            ShellTemplateText::ReviewName([review.draft.label.trim().to_string()])
                                .text(locale),
                        )
                        .child(template_preview(&review.review, locale))
                        .child(
                            Button::new("local-template-save-no-argv")
                                .small()
                                .primary()
                                .label(if form.kind == ShellKind::Custom {
                                    UiMessage::ShellTemplateSaveWithoutArgs.text(locale)
                                } else {
                                    UiMessage::ShellTemplateSaveFixedArgs.text(locale)
                                })
                                .on_click({
                                    let panel = panel.clone();
                                    let ticket = ticket.clone();
                                    let exact = review.ticket.clone();
                                    cx.listener(move |this, _, w, cx| {
                                        this.save_template_form(
                                            &panel,
                                            &ticket,
                                            &exact,
                                            ArgumentPersistence::OneTimeOnly,
                                            w,
                                            cx,
                                        )
                                    })
                                }),
                        );
                    if form.kind == ShellKind::Custom {
                        d = d
                            .child(
                                div()
                                    .text_xs()
                                    .child(UiMessage::ShellTemplatePlaintextWarning.text(locale)),
                            )
                            .child(
                                Button::new("local-template-save-plaintext-argv")
                                    .small()
                                    .label(UiMessage::ShellTemplateConfirmPlaintext.text(locale))
                                    .on_click({
                                        let panel = panel.clone();
                                        let ticket = ticket.clone();
                                        let exact = review.ticket.clone();
                                        cx.listener(move |this, _, w, cx| {
                                            this.save_template_form(
                                                &panel,
                                                &ticket,
                                                &exact,
                                                ArgumentPersistence::ExplicitPlaintext,
                                                w,
                                                cx,
                                            )
                                        })
                                    }),
                            );
                    }
                    d = d.child(
                        Button::new("local-template-return-draft")
                            .small()
                            .label(UiMessage::ShellTemplateBackEdit.text(locale))
                            .on_click({
                                let panel = panel.clone();
                                let ticket = ticket.clone();
                                cx.listener(move |this, _, _, cx| {
                                    if this.editor_matches(&panel, &ticket) {
                                        this.invalidate_template_editor_review(cx);
                                    }
                                })
                            }),
                    );
                } else {
                    d = d
                        .child(UiMessage::ShellTemplateFieldName.text(locale))
                        .child(Input::new(&form.label))
                        .child(UiMessage::ShellTemplateExecutablePlaceholder.text(locale))
                        .child(Input::new(&form.source))
                        .child(self.path_picker_button(
                            &panel,
                            PickerTarget::EditorExecutable(ticket.clone()),
                            UiMessage::ShellTemplateChooseExecutable.text(locale),
                            cx,
                        ))
                        .child(UiMessage::ShellTemplateCwdPlaceholder.text(locale))
                        .child(Input::new(&form.cwd))
                        .child(self.path_picker_button(
                            &panel,
                            PickerTarget::EditorCwd(ticket.clone()),
                            UiMessage::ShellTemplateChooseCwd.text(locale),
                            cx,
                        ));
                    if form.kind == ShellKind::Custom {
                        if form.mode.prior().and_then(Template::stored_args).is_some()
                            && !form.loaded_prior
                            && form.args.is_empty()
                        {
                            d = d
                                .child(UiMessage::ShellTemplatePriorPlaintextWarning.text(locale))
                                .child(
                                    Button::new("local-template-reveal-old-args")
                                        .small()
                                        .label(UiMessage::ShellTemplateRevealPrior.text(locale))
                                        .on_click({
                                            let panel = panel.clone();
                                            let ticket = ticket.clone();
                                            cx.listener(move |this, _, w, cx| {
                                                this.reveal_template_args(&panel, &ticket, w, cx)
                                            })
                                        }),
                                );
                        }
                        d = d
                            .child(UiMessage::ShellTemplateArgWarning.text(locale))
                            .children(form.args.iter().map(|arg| {
                                let panel = panel.clone();
                                let ticket = ticket.clone();
                                let id = arg.id;
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div().min_w(px(0.)).flex_1().child(Input::new(&arg.input)),
                                    )
                                    .child(
                                        Button::new(("local-template-remove-arg", id))
                                            .small()
                                            .label(UiMessage::ShellTemplateRemove.text(locale))
                                            .on_click(cx.listener(move |this, _, w, cx| {
                                                this.remove_template_arg(&panel, &ticket, id, w, cx)
                                            })),
                                    )
                            }))
                            .child(
                                Button::new("local-template-add-arg")
                                    .small()
                                    .label(UiMessage::ShellTemplateAddArg.text(locale))
                                    .disabled(form.args.len() >= MAX_ARGS)
                                    .on_click({
                                        let panel = panel.clone();
                                        let ticket = ticket.clone();
                                        cx.listener(move |this, _, w, cx| {
                                            this.add_template_arg(&panel, &ticket, w, cx)
                                        })
                                    }),
                            );
                    }
                    d = d.child(
                        Button::new("local-template-prepare")
                            .small()
                            .primary()
                            .label(if form.preparing.is_some() {
                                UiMessage::ShellTemplateCheckingPath.text(locale)
                            } else {
                                UiMessage::ShellTemplateReviewTemplate.text(locale)
                            })
                            .disabled(form.preparing.is_some())
                            .on_click({
                                let panel = panel.clone();
                                let ticket = ticket.clone();
                                cx.listener(move |this, _, w, cx| {
                                    this.prepare_template_form(&panel, &ticket, w, cx)
                                })
                            }),
                    );
                }
            }
        }
        Some(
            d.child(
                Button::new("local-template-cancel-edit")
                    .small()
                    .label(UiMessage::ShellTemplateCancel.text(locale))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.editor_matches(&panel, &ticket) {
                            if let Some(p) = this.local_profiles_setup.as_mut() {
                                p.editor = None;
                            }
                            cx.notify();
                        }
                    })),
            )
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn draft() -> Draft {
        Draft {
            label: "template".into(),
            kind: ShellKind::Custom,
            source: "synthetic".into(),
            cwd: "cwd".into(),
            argv: vec!["a b".into(), "".into()],
        }
    }
    #[::core::prelude::v1::test]
    fn template_localization_preserves_distinct_write_outcomes_and_exact_label() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let saved = Outcome::Saved.text(locale);
            let unknown = Outcome::FailedOrUnknown.text(locale);
            let stale = Outcome::Stale.text(locale);
            let not_started = Outcome::NotStarted.text(locale);
            assert_ne!(saved, unknown);
            assert_ne!(stale, unknown);
            assert_ne!(not_started, unknown);
            let marker = "template:[label] 雪";
            let description = ShellTemplateText::CommitDescription([
                Mode::Create.action(locale).to_owned(),
                marker.into(),
            ])
            .text(locale);
            assert!(description.contains(marker));
        }
        assert!(
            Outcome::FailedOrUnknown
                .text(Locale::English)
                .contains("may have been written")
        );
        assert!(
            Outcome::NotStarted
                .text(Locale::English)
                .contains("nothing written")
        );
    }
    #[::core::prelude::v1::test]
    fn editor_review_exact_draft_and_ticket() {
        let ticket = Rc::new(());
        let a = draft();
        assert!(exact_review(&ticket, &ticket, &a, &a, false));
        assert!(!exact_review(&ticket, &ticket, &a, &a, true));
        assert!(!exact_review(&ticket, &Rc::new(()), &a, &a, false));
        let mut b = a.clone();
        b.argv.pop();
        assert!(!exact_review(&ticket, &ticket, &a, &b, false));
        let mut b = a.clone();
        b.label.push('x');
        assert!(!exact_review(&ticket, &ticket, &a, &b, false));
        let mut b = a.clone();
        b.cwd.push('x');
        assert!(!exact_review(&ticket, &ticket, &a, &b, false));
        let mut b = a.clone();
        b.source.push('x');
        assert!(!exact_review(&ticket, &ticket, &a, &b, false));
    }
    #[::core::prelude::v1::test]
    fn known_kind_cannot_smuggle_custom_argv_and_label_is_bounded() {
        let mut value = draft();
        assert!(value.valid());
        value.kind = ShellKind::PowerShell;
        assert!(!value.valid());
        value.argv.clear();
        assert!(value.valid());
        value.label = " ".into();
        assert!(!value.valid());
        value.label =
            "x".repeat(session_core::profiles::local_shell_templates::MAX_LABEL_CHARS + 1);
        assert!(!value.valid());
    }
    #[::core::prelude::v1::test]
    fn duplicate_edit_delete_actual_metadata_cas_never_copy_argv_or_delete_program() {
        let temp = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        let executable = temp.path().join(name);
        std::fs::write(&executable, b"synthetic program, never execute").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let file = temp.path().join("local-shell-templates.json");
        let mut store = TemplateStore::at(file.clone()).unwrap();
        let source =
            ShellReview::custom(&executable, vec!["old plaintext".into()], temp.path()).unwrap();
        let original = store
            .create(
                TemplateInput::from_review(
                    "original",
                    &source,
                    ArgumentPersistence::ExplicitPlaintext,
                )
                .unwrap(),
            )
            .unwrap();
        let empty = ShellReview::custom(&executable, vec![], temp.path()).unwrap();
        let duplicate = Mode::Duplicate(original.clone()).mutation(
            TemplateInput::from_review("duplicate", &empty, ArgumentPersistence::OneTimeOnly)
                .unwrap(),
        );
        assert_eq!(duplicate.apply(&mut store), Outcome::Saved);
        assert_eq!(store.templates().len(), 2);
        let copy = store.templates()[1].clone();
        assert_ne!(original.id(), copy.id());
        assert!(copy.stored_args().is_none() && copy.requires_one_time_args());
        assert_eq!(
            store.templates()[0].stored_args().unwrap(),
            ["old plaintext"]
        );
        let mut stale = TemplateStore::at(file.clone()).unwrap();
        let edit = Mode::Edit(copy.clone()).mutation(
            TemplateInput::from_review("edited", &empty, ArgumentPersistence::OneTimeOnly).unwrap(),
        );
        assert_eq!(edit.apply(&mut store), Outcome::Saved);
        let edited = store.templates()[1].clone();
        assert_eq!(copy.id(), edited.id());
        assert_eq!(edited.label(), "edited");
        assert_eq!(
            Mutation::Remove(copy.clone()).apply(&mut stale),
            Outcome::Stale
        );
        assert_eq!(store.templates().len(), 2);
        assert_eq!(Mutation::Remove(edited).apply(&mut store), Outcome::Saved);
        assert_eq!(store.templates().len(), 1);
        assert_eq!(store.templates()[0].id(), original.id());
        assert_eq!(
            std::fs::read(&executable).unwrap(),
            b"synthetic program, never execute"
        );
    }

    #[::core::prelude::v1::test]
    fn accepted_receipt_survives_selector_and_requires_exact_terminal_ticket() {
        let selector = Rc::new(());
        let ticket = Rc::new(());
        let (_, rx) = mpsc::channel();
        let mut commit = TemplateCommit {
            ticket: ticket.clone(),
            selector: selector.clone(),
            owner: Owner {
                tab: None,
                pane: None,
                context: 1,
                close_epoch: 2,
                window: WindowId::from(1),
            },
            description: "synthetic metadata mutation".into(),
            pending: Some(rx),
            outcome: None,
        };
        drop(selector);
        assert!(!commit.acknowledgeable(&ticket));
        assert!(!commit.acknowledgeable(&Rc::new(())));
        commit.pending = None;
        commit.outcome = Some(Outcome::FailedOrUnknown);
        assert!(!commit.acknowledgeable(&Rc::new(())));
        assert!(commit.acknowledgeable(&ticket));
    }
}
