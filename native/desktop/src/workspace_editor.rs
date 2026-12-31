//! SSH 连接、远端路径与编辑稿的独立生命周期。
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
        input::{Editor, EditorState, Input, InputEvent, InputState, Rope},
    },
    prelude::FluentBuilder,
    *,
};
use session_core::editor_format::{FormatError, format_json};
use session_core::sftp::{
    TEXT_MAX_BYTES, TextBaseline, TextSnapshot, TextTask, UploadState, UploadTask,
};

use crate::{
    localization::{EditorText, UiMessage as M, editor_text, tr},
    ssh_view::SshView,
    workspace::Workspace,
};

#[derive(Clone, Copy)]
struct Format {
    bom: bool,
    crlf: bool,
}

/// Typed local validation error. A translated label is presentation only,
/// never used for action identity, validation, or remote error classification.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum EditorValidationError {
    Nul,
    Newlines,
    UnsupportedText,
    EncodedLimit,
    StrictJson,
    FormatSize,
    InvalidJson,
    FormatLimit,
    DraftSize,
}
impl EditorValidationError {
    fn message(self) -> M {
        match self {
            Self::Nul => M::EditorNul,
            Self::Newlines => M::EditorNewlinesUnsupported,
            Self::UnsupportedText => M::EditorUnsupportedText,
            Self::EncodedLimit => M::EditorEncodedSizeLimit,
            Self::StrictJson => M::EditorStrictJsonOnly,
            Self::FormatSize => M::EditorDraftTooLargeFormat,
            Self::InvalidJson => M::EditorInvalidJson,
            Self::FormatLimit => M::EditorFormatLimit,
            Self::DraftSize => M::EditorDraftTooLarge,
        }
    }
}
impl Format {
    fn decode(bytes: String) -> Result<(Self, String), EditorValidationError> {
        let body = bytes.strip_prefix('\u{feff}').unwrap_or(&bytes);
        let crlf = body.contains("\r\n");
        let normalized = body.replace("\r\n", "\n");
        if normalized.contains('\0') {
            return Err(EditorValidationError::Nul);
        }
        if normalized.contains('\r')
            || (crlf
                && body.bytes().filter(|b| *b == b'\n').count() != body.matches("\r\n").count())
        {
            return Err(EditorValidationError::Newlines);
        }
        Ok((
            Self {
                bom: body.len() != bytes.len(),
                crlf,
            },
            normalized,
        ))
    }

    fn encode(self, text: &str) -> Result<String, EditorValidationError> {
        if text.len() > TEXT_MAX_BYTES || text.contains(['\r', '\0']) {
            return Err(EditorValidationError::UnsupportedText);
        }
        let length = text.len()
            + usize::from(self.bom) * 3
            + if self.crlf {
                text.bytes().filter(|b| *b == b'\n').count()
            } else {
                0
            };
        if length > TEXT_MAX_BYTES {
            return Err(EditorValidationError::EncodedLimit);
        }
        let mut output = String::with_capacity(length);
        if self.bom {
            output.push('\u{feff}');
        }
        if self.crlf {
            for (index, line) in text.split('\n').enumerate() {
                if index > 0 {
                    output.push_str("\r\n");
                }
                output.push_str(line);
            }
        } else {
            output.push_str(text);
        }
        Ok(output)
    }
}

fn strict_json_path(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .and_then(|leaf| leaf.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("json"))
}
fn prepare_json_format(
    path: &str,
    format: Format,
    text: &Rope,
) -> Result<Option<String>, EditorValidationError> {
    if !strict_json_path(path) {
        return Err(EditorValidationError::StrictJson);
    }
    if text.len() > TEXT_MAX_BYTES {
        return Err(EditorValidationError::FormatSize);
    }
    let draft = text.to_string();
    let formatted = format_json(&draft).map_err(|error| match error {
        FormatError::InvalidJson => EditorValidationError::InvalidJson,
        FormatError::Limit => EditorValidationError::FormatLimit,
    })?;
    if let Some(text) = &formatted {
        // Verify the original on-wire BOM/newline convention fits before
        // offering a draft change. This only creates a bounded buffer.
        format.encode(text)?;
    }
    Ok(formatted)
}

fn sibling(path: &str, name: &str) -> Option<String> {
    if name.is_empty()
        || name.trim() != name
        || matches!(name, "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    let (dir, _) = path.rsplit_once('/')?;
    let candidate = format!("{dir}/{name}");
    (candidate != path).then_some(candidate)
}

struct FileVersion {
    generation: u64,
    path: String,
    saved: String,
}

impl FileVersion {
    fn acknowledge_save(&mut self, current: Option<u64>, path: String, submitted: String) -> bool {
        if current != Some(self.generation) {
            return false;
        }
        self.path = path;
        self.saved = submitted;
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveKind {
    Copy,
    Replace,
}

struct Save {
    kind: SaveKind,
    path: String,
    text: String,
    wire: String,
    work: UploadTask,
    observed: UploadState,
}

fn matching_baseline(expected: &str, observed: Option<TextSnapshot>) -> Option<TextBaseline> {
    observed
        .filter(|snapshot| snapshot.text == expected)
        .and_then(|snapshot| snapshot.baseline)
}

/// A destructive *local* draft action is bound to the displayed document,
/// its transport generation, and the exact editor revision (not only text).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DraftAction {
    Reload,
    Discard,
    FormatJson,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DraftBinding {
    owner: EntityId,
    generation: u64,
    observed_generation: Option<u64>,
    path: String,
    presentation: u64,
    revision: u64,
}

struct DraftTicket {
    nonce: u64,
    binding: DraftBinding,
    text: Rope,
}

impl DraftTicket {
    fn matches(&self, nonce: u64, binding: Option<&DraftBinding>, text: &Rope) -> bool {
        self.nonce == nonce && binding == Some(&self.binding) && self.text == *text
    }
}

struct DraftConfirmation {
    action: DraftAction,
    ticket: DraftTicket,
    formatted: Option<String>,
}

struct Reload {
    ticket: DraftTicket,
    work: TextTask,
}

/// Both the new editable text and the matching remote baseline are prepared
/// before replacing any part of the old document. An invalid snapshot leaves
/// every part of the old draft, format and baseline unchanged.
struct Reloaded {
    format: Format,
    saved: String,
    baseline: Option<TextBaseline>,
}

impl Reloaded {
    fn decode(snapshot: TextSnapshot) -> Result<Self, EditorValidationError> {
        let (format, saved) = Format::decode(snapshot.text)?;
        Ok(Self {
            format,
            saved,
            baseline: snapshot.baseline,
        })
    }
}

struct Comparison {
    remote: Entity<EditorState>,
    draft: Entity<EditorState>,
    first_difference: Option<usize>,
}

fn first_difference(remote: &str, draft: &str) -> Option<usize> {
    // split 保留结尾空行，方便指出只相差末尾换行的文件。
    let mut remote = remote.split('\n');
    let mut draft = draft.split('\n');
    for line in 1.. {
        match (remote.next(), draft.next()) {
            (None, None) => return None,
            (Some(left), Some(right)) if left == right => {}
            _ => return Some(line),
        }
    }
    unreachable!()
}

pub(crate) struct Document {
    owner: WeakEntity<SshView>,
    workspace: WeakEntity<Workspace>,
    version: FileVersion,
    format: Format,
    editor: Entity<EditorState>,
    focus: FocusHandle,
    naming: Option<Entity<InputState>>,
    confirm_replace: bool,
    baseline: Option<TextBaseline>,
    recheck: Option<(String, TextTask)>,
    saving: Option<Save>,
    compare_read: Option<(String, TextTask)>,
    compared: Option<Comparison>,
    presentation: Option<u64>,
    draft_revision: u64,
    draft_nonce: u64,
    draft_confirmation: Option<DraftConfirmation>,
    reloading: Option<Reload>,
    notice: String,
    _changes: Subscription,
}

impl Document {
    pub(crate) fn open(
        owner: &Entity<SshView>,
        workspace: WeakEntity<Workspace>,
        generation: u64,
        path: String,
        snapshot: TextSnapshot,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>, &'static str> {
        let (format, saved) =
            Format::decode(snapshot.text).map_err(|error| tr(cx, error.message()))?;
        Ok(cx.new(|cx| {
            let editor = cx.new(|cx| EditorState::new(window, cx).default_value(saved.as_str()));
            let changes = cx.subscribe(&editor, Self::on_editor_change);
            Self {
                owner: owner.downgrade(),
                workspace,
                version: FileVersion {
                    generation,
                    path,
                    saved,
                },
                format,
                editor,
                focus: cx.focus_handle(),
                naming: None,
                confirm_replace: false,
                baseline: snapshot.baseline,
                recheck: None,
                saving: None,
                compare_read: None,
                compared: None,
                presentation: None,
                draft_revision: 0,
                draft_nonce: 0,
                draft_confirmation: None,
                reloading: None,
                notice: String::new(),
                _changes: changes,
            }
        }))
    }

    pub(crate) fn path(&self) -> &str {
        &self.version.path
    }

    pub(crate) fn generation(&self) -> u64 {
        self.version.generation
    }

    pub(crate) fn buffer(&self, cx: &App) -> SharedString {
        self.editor.read(cx).value()
    }

    fn capture_draft(&self, cx: &App) -> Result<SharedString, EditorValidationError> {
        let editor = self.editor.read(cx);
        if editor.text().len() > TEXT_MAX_BYTES {
            return Err(EditorValidationError::DraftSize);
        }
        Ok(editor.value())
    }

    pub(crate) fn dirty(&self, cx: &App) -> bool {
        !self.editor.read(cx).text().eq(self.version.saved.as_str())
    }

    pub(crate) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self
            .compared
            .as_ref()
            .map_or(&self.editor, |comparison| &comparison.remote);
        editor.update(cx, |state, cx| state.focus(window, cx));
    }

    fn current_owner(&self, cx: &App) -> Option<Entity<SshView>> {
        self.owner
            .upgrade()
            .filter(|pane| pane.read(cx).file_generation() == Some(self.version.generation))
    }

    fn idle(&self) -> bool {
        !self.saving()
            && self.naming.is_none()
            && !self.confirm_replace
            && self.recheck.is_none()
            && self.compare_read.is_none()
            && self.compared.is_none()
            && self.draft_confirmation.is_none()
            && self.reloading.is_none()
    }

    /// A repeat display of the same context merely restores focus. Changing
    /// the context or hiding the document retires outstanding confirmation and
    /// read results; an old request cannot survive a hide/show or A→B→A.
    pub(crate) fn present(
        &mut self,
        presentation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_presentation(Some(presentation), cx);
        self.focus(window, cx);
    }

    fn set_presentation(&mut self, current: Option<u64>, cx: &mut Context<Self>) {
        if self.presentation != current {
            self.presentation = current;
            self.invalidate_draft_action(tr(cx, M::EditorPresentationChanged), cx);
        }
    }

    fn invalidate_draft_action(&mut self, message: &str, cx: &mut Context<Self>) {
        // Always retire a captured nonce, even if its request was just taken
        // out of the current slot.
        self.draft_nonce += 1;
        let interrupted =
            self.draft_confirmation.take().is_some() | self.reloading.take().is_some();
        if interrupted {
            self.notice = message.to_owned();
            cx.notify();
        }
    }

    fn binding(&self, cx: &App) -> Option<DraftBinding> {
        let owner = self.owner.upgrade()?;
        Some(DraftBinding {
            owner: owner.entity_id(),
            generation: self.version.generation,
            observed_generation: owner.read(cx).file_generation(),
            path: self.version.path.clone(),
            presentation: self.presentation?,
            revision: self.draft_revision,
        })
    }

    fn ticket_is_current(&self, ticket: &DraftTicket, cx: &App) -> bool {
        ticket.matches(
            self.draft_nonce,
            self.binding(cx).as_ref(),
            self.editor.read(cx).text(),
        )
    }

    fn on_editor_change(
        &mut self,
        source: Entity<EditorState>,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        if source.entity_id() == self.editor.entity_id() && matches!(event, InputEvent::Change) {
            // Every committed edit counts, including undo or a change
            // returning to the previous text (text-only ABA).
            self.draft_revision += 1;
            self.cancel_stale_draft_action(cx);
            cx.notify();
        }
    }

    fn cancel_stale_draft_action(&mut self, cx: &mut Context<Self>) {
        if self
            .draft_confirmation
            .as_ref()
            .is_some_and(|pending| !self.ticket_is_current(&pending.ticket, cx))
            || self
                .reloading
                .as_ref()
                .is_some_and(|pending| !self.ticket_is_current(&pending.ticket, cx))
        {
            self.invalidate_draft_action(tr(cx, M::EditorDraftOrConnectionChanged), cx);
        }
    }

    fn composing(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.editor.update(cx, |state, cx| {
            EntityInputHandler::marked_text_range(state, window, cx).is_some()
        })
    }

    /// Direct UI callbacks are not dispatched by Workspace's polling update.
    /// Read the live workspace authority here, rather than waiting for the
    /// next poll to synchronize a hide, close or tab/pane switch.
    fn authority_is_current(&self, cx: &Context<Self>) -> bool {
        let Some(presentation) = self.presentation else {
            return false;
        };
        let Some(owner) = self.owner.upgrade() else {
            return false;
        };
        self.workspace.upgrade().is_some_and(|workspace| {
            workspace
                .read(cx)
                .editor_presentation_for_document(owner.entity_id(), cx.entity_id())
                == Some(presentation)
        })
    }

    fn begin_draft_action(
        &mut self,
        action: DraftAction,
        captured_presentation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if captured_presentation.is_none()
            || captured_presentation != self.presentation
            || !self.authority_is_current(cx)
            || !self.idle()
            || (action == DraftAction::Reload && self.current_owner(cx).is_none())
            || (action == DraftAction::Discard && !self.dirty(cx))
            || (action == DraftAction::FormatJson && !strict_json_path(&self.version.path))
        {
            return;
        }
        if self.composing(window, cx) {
            self.notice = tr(cx, M::EditorFinishIme).into();
            cx.notify();
            return;
        }
        // Do not require the user to shorten a too-large draft just to
        // discard it. The ticket retains a shared Rope rather than an
        // unbounded String; remote reads and writes remain bounded.
        let Some(binding) = self.binding(cx) else {
            return;
        };
        self.draft_nonce += 1;
        let ticket = DraftTicket {
            nonce: self.draft_nonce,
            binding,
            // Shared Rope clone avoids materializing the draft. Exact
            // equality also covers an uncommitted preedit or a queued Change
            // notification not yet delivered.
            text: self.editor.read(cx).text().clone(),
        };
        if action == DraftAction::FormatJson {
            match prepare_json_format(&self.version.path, self.format, &ticket.text) {
                Ok(Some(formatted)) => {
                    self.draft_confirmation = Some(DraftConfirmation {
                        action,
                        ticket,
                        formatted: Some(formatted),
                    });
                    self.notice.clear();
                }
                Ok(None) => self.notice = tr(cx, M::EditorAlreadyFormatted).into(),
                Err(reason) => self.notice = tr(cx, reason.message()).into(),
            }
            cx.notify();
            return;
        }
        if self.dirty(cx) {
            self.draft_confirmation = Some(DraftConfirmation {
                action,
                ticket,
                formatted: None,
            });
            self.notice.clear();
            cx.notify();
        } else {
            self.run_draft_action(action, ticket, None, window, cx);
        }
    }

    fn confirm_draft_action(&mut self, nonce: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.authority_is_current(cx)
            || self
                .draft_confirmation
                .as_ref()
                .is_none_or(|pending| pending.ticket.nonce != nonce)
        {
            return;
        }
        let Some(pending) = self.draft_confirmation.take() else {
            return;
        };
        self.run_draft_action(
            pending.action,
            pending.ticket,
            pending.formatted,
            window,
            cx,
        );
    }

    fn cancel_draft_action(&mut self, nonce: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.authority_is_current(cx) {
            return;
        }
        if self
            .draft_confirmation
            .as_ref()
            .is_some_and(|pending| pending.ticket.nonce == nonce)
            || self
                .reloading
                .as_ref()
                .is_some_and(|pending| pending.ticket.nonce == nonce)
        {
            self.invalidate_draft_action(tr(cx, M::EditorActionCancelled), cx);
            if self.focus.contains_focused(window, cx) {
                self.focus(window, cx);
            }
        }
    }

    fn run_draft_action(
        &mut self,
        action: DraftAction,
        ticket: DraftTicket,
        formatted: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.authority_is_current(cx)
            || !self.ticket_is_current(&ticket, cx)
            || !self.idle()
            || self.composing(window, cx)
        {
            self.notice = tr(cx, M::EditorActionStale).into();
            cx.notify();
            return;
        }
        match action {
            DraftAction::FormatJson => {
                let Some(formatted) = formatted.filter(|_| strict_json_path(&self.version.path))
                else {
                    self.notice = tr(cx, M::EditorFormatPlanStale).into();
                    cx.notify();
                    return;
                };
                if self.format.encode(&formatted).is_err() {
                    self.notice = tr(cx, M::EditorFormatWireLimit).into();
                    cx.notify();
                    return;
                }
                // Retire the confirmation before applying exactly one local
                // undoable replace. This preserves the existing editor entity,
                // saved version, baseline, BOM/CRLF and all remote state.
                self.draft_nonce += 1;
                self.editor
                    .update(cx, |state, cx| state.replace_all(formatted, window, cx));
                self.notice = tr(cx, M::EditorFormattedDraft).into();
                cx.notify();
            }
            DraftAction::Discard => {
                // Deliberately local: do not perform an SFTP request, change
                // the remote baseline, or make an unavailable baseline valid.
                let saved = self.version.saved.clone();
                self.install_draft(saved, window, cx);
                self.notice = tr(cx, M::EditorDiscardedLocal).into();
            }
            DraftAction::Reload => {
                let Some(owner) = self.current_owner(cx) else {
                    self.notice = tr(cx, M::EditorRemoteEndedBeforeReload).into();
                    cx.notify();
                    return;
                };
                match owner.read(cx).read_text(&ticket.binding.path) {
                    Ok(work) => {
                        self.reloading = Some(Reload { ticket, work });
                        self.notice = tr(cx, M::EditorReloading).into();
                    }
                    Err(error) => {
                        self.notice = format!("{error} {}", tr(cx, M::EditorDraftRetained))
                    }
                }
            }
        }
        cx.notify();
    }

    fn install_draft(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        // Successful replacement retires the prior editor entity (and any
        // late native input addressed to it). A new editor has a clean undo
        // stack, no stale composition, and a freshly bound Change observer.
        let should_focus = self.focus.contains_focused(window, cx);
        let editor = cx.new(|cx| EditorState::new(window, cx).default_value(text));
        self._changes = cx.subscribe(&editor, Self::on_editor_change);
        self.editor = editor;
        self.draft_revision += 1;
        if should_focus {
            self.focus(window, cx);
        }
    }

    fn poll_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_stale_draft_action(cx);
        let Some(result) = self
            .reloading
            .as_mut()
            .and_then(|pending| pending.work.poll_snapshot())
        else {
            return;
        };
        let pending = self.reloading.take().unwrap();
        if !self.ticket_is_current(&pending.ticket, cx)
            || self.current_owner(cx).is_none()
            || self.composing(window, cx)
        {
            self.notice = tr(cx, M::EditorReloadStale).into();
            cx.notify();
            return;
        }
        match result.and_then(|snapshot| {
            Reloaded::decode(snapshot).map_err(|error| tr(cx, error.message()).to_owned())
        }) {
            Ok(reloaded) => {
                self.format = reloaded.format;
                self.version.saved = reloaded.saved.clone();
                self.baseline = reloaded.baseline;
                self.install_draft(reloaded.saved, window, cx);
                self.notice = if self.baseline.is_some() {
                    tr(cx, M::EditorReloaded).into()
                } else {
                    tr(cx, M::EditorReloadedNoBaseline).into()
                };
            }
            Err(error) => {
                self.notice = format!("{error} {}", tr(cx, M::EditorOriginalDraftRetained))
            }
        }
        cx.notify();
    }

    fn prepare_replace(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.idle()
            && self.baseline.is_some()
            && self.current_owner(cx).is_some()
            && self.dirty(cx)
        {
            self.confirm_replace = true;
            cx.notify();
        }
    }

    fn submit_replace(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.confirm_replace || !self.dirty(cx) {
            self.confirm_replace = false;
            cx.notify();
            return;
        }
        let path = self.version.path.clone();
        self.enqueue_save(SaveKind::Replace, path, window, cx);
    }

    fn begin_save_as(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.idle() || self.current_owner(cx).is_none() {
            return;
        }
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(tr(cx, M::EditorNewFilename)));
        input.update(cx, |state, cx| state.focus(window, cx));
        self.naming = Some(input);
        self.notice.clear();
        cx.notify();
    }

    fn submit_as(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = &self.naming else { return };
        let Some(path) = sibling(&self.version.path, &input.read(cx).value()) else {
            self.notice = tr(cx, M::EditorInvalidSibling).into();
            cx.notify();
            return;
        };
        self.enqueue_save(SaveKind::Copy, path, window, cx);
    }

    fn enqueue_save(
        &mut self,
        kind: SaveKind,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(owner) = self.current_owner(cx) else {
            return;
        };
        if self.saving()
            || self.recheck.is_some()
            || self.compare_read.is_some()
            || self.compared.is_some()
            || self.draft_confirmation.is_some()
            || self.reloading.is_some()
        {
            return;
        }
        // GPUI 粘贴可带 CRLF；先规范化，再按文档格式写回。
        let submitted = match self.capture_draft(cx) {
            Ok(text) => text,
            Err(error) => {
                self.notice = tr(cx, error.message()).into();
                cx.notify();
                return;
            }
        };
        let text = submitted.replace("\r\n", "\n");
        let wire = match self.format.encode(&text) {
            Ok(wire) => wire,
            Err(error) => {
                self.notice = tr(cx, error.message()).into();
                cx.notify();
                return;
            }
        };
        let result = match kind {
            SaveKind::Copy => owner.read(cx).save_text_as(&path, wire.clone()),
            SaveKind::Replace => self
                .baseline
                .as_ref()
                .ok_or_else(|| tr(cx, M::EditorNoVerifiableBaseline).to_owned())
                .and_then(|baseline| owner.read(cx).save_text(&path, baseline, wire.clone())),
        };
        match result {
            Ok(work) => {
                self.naming = None;
                self.confirm_replace = false;
                self.saving = Some(Save {
                    kind,
                    path,
                    text: submitted.to_string(),
                    wire,
                    work,
                    observed: UploadState::Queued,
                });
                self.notice = tr(cx, M::EditorSaveQueued).into();
                self.focus(window, cx);
            }
            Err(error) => {
                self.confirm_replace = false;
                self.notice = error;
            }
        }
        cx.notify();
    }

    fn cancel_save(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(save) = &self.saving {
            save.work.cancel();
            self.notice = tr(cx, M::EditorCancelPending).into();
            cx.notify();
        }
    }

    fn begin_compare(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.current_owner(cx) else {
            return;
        };
        if !self.idle() {
            return;
        }
        let draft = match self.capture_draft(cx) {
            Ok(text) => text,
            Err(error) => {
                self.notice = tr(cx, error.message()).into();
                cx.notify();
                return;
            }
        };
        match owner.read(cx).read_text(&self.version.path) {
            Ok(work) => {
                self.compare_read = Some((draft.to_string(), work));
                self.notice = tr(cx, M::EditorReadingRemoteVersion).into();
            }
            Err(error) => self.notice = error,
        }
        cx.notify();
    }

    /// 返回已确认写入的路径供原 pane 刷新列表；失败不确认草稿。
    pub(crate) fn poll(
        &mut self,
        presentation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        self.set_presentation(presentation, cx);
        self.poll_reload(window, cx);
        let current = self
            .owner
            .upgrade()
            .and_then(|owner| owner.read(cx).file_generation());
        let connected = current == Some(self.version.generation);
        let mut published = None;
        if let Some(save) = &mut self.saving {
            let state = save.work.state();
            if state != save.observed && !state.is_finished() {
                self.notice = match state {
                    UploadState::Publishing => tr(cx, M::EditorPublishing).into(),
                    UploadState::Running { .. } => tr(cx, M::EditorTransferring).into(),
                    _ => tr(cx, M::EditorSaveQueued).into(),
                };
                save.observed = state;
                cx.notify();
            }
        }
        if let Some(state) = self.saving.as_ref().map(|save| save.work.state())
            && state.is_finished()
        {
            let save = self.saving.take().unwrap();
            match state {
                UploadState::Complete => {
                    if self
                        .version
                        .acknowledge_save(current, save.path.clone(), save.text)
                    {
                        self.baseline = None;
                        published = Some(save.path.clone());
                        let label = if save.kind == SaveKind::Copy {
                            tr(cx, M::EditorCreatedFile)
                        } else {
                            tr(cx, M::EditorReplaceConfirmed)
                        };
                        self.notice = if self.dirty(cx) {
                            format!("{label} {}", tr(cx, M::EditorSubsequentChanges))
                        } else {
                            label.into()
                        };
                        if let Some(owner) = self.current_owner(cx) {
                            match owner.read(cx).read_text(&save.path) {
                                Ok(read) => self.recheck = Some((save.wire, read)),
                                Err(_) => {
                                    self.notice.push(' ');
                                    self.notice.push_str(tr(cx, M::EditorCannotCheckBaseline));
                                }
                            }
                        }
                    } else {
                        self.notice =
                            editor_text(cx, EditorText::OldGenerationWrite { path: &save.path });
                    }
                }
                UploadState::Failed(error) => {
                    if save.kind == SaveKind::Replace {
                        // 所有替换失败均锁住旧基线，特别是请求已提交但应答丢失。
                        self.baseline = None;
                        self.notice = format!("{error} {}", tr(cx, M::EditorFailureDraftRetained));
                    } else {
                        self.notice = error;
                    }
                }
                _ => self.notice = tr(cx, M::EditorSaveCancelled).into(),
            }
            cx.notify();
        }
        if !connected {
            let interrupted = self.compare_read.take().is_some()
                | self.naming.take().is_some()
                | std::mem::take(&mut self.confirm_replace)
                | self.recheck.take().is_some();
            if interrupted {
                self.notice = tr(cx, M::EditorOriginalEnded).into();
                cx.notify();
            }
        } else if let Some(result) = self
            .recheck
            .as_mut()
            .and_then(|(_, work)| work.poll_snapshot())
        {
            let (expected, _) = self.recheck.take().unwrap();
            self.baseline = matching_baseline(&expected, result.ok());
            if self.baseline.is_none() {
                self.notice.push(' ');
                self.notice
                    .push_str(tr(cx, M::EditorNextBaselineUnavailable));
            }
            cx.notify();
        } else if let Some(result) = self.compare_read.as_mut().and_then(|(_, work)| work.poll()) {
            let (draft, _) = self.compare_read.take().unwrap();
            match result.and_then(|text| {
                Format::decode(text).map_err(|error| tr(cx, error.message()).to_owned())
            }) {
                Ok((_, remote)) => {
                    let draft = draft.replace("\r\n", "\n");
                    let first_difference = first_difference(&remote, &draft);
                    let left = cx.new(|cx| EditorState::new(window, cx).default_value(remote));
                    let right = cx.new(|cx| EditorState::new(window, cx).default_value(draft));
                    let was_editing = self.focus.contains_focused(window, cx);
                    self.compared = Some(Comparison {
                        remote: left,
                        draft: right,
                        first_difference,
                    });
                    if was_editing {
                        self.focus(window, cx);
                    }
                    self.notice.clear();
                }
                Err(error) => self.notice = error,
            }
            cx.notify();
        }
        published
    }
}

impl Render for Document {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connected = self.current_owner(cx).is_some();
        let dirty = self.dirty(cx);
        let wrap = |id: &'static str, editor: &Entity<EditorState>, caption: &'static str| {
            div()
                .id(id)
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(div().text_sm().px_2().child(caption))
                .child(
                    div().flex_1().min_h(px(0.)).child(
                        Editor::new(editor)
                            .aria_label(caption)
                            .readonly(true)
                            .h_full(),
                    ),
                )
        };
        let frame = div()
            .id("remote-document")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .child(div().text_sm().truncate().child(self.version.path.clone()))
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(if !connected {
                        tr(cx, M::EditorNoReconnectSave)
                    } else if self.recheck.is_some() {
                        tr(cx, M::EditorCheckingBaseline)
                    } else if self.baseline.is_none() {
                        tr(cx, M::EditorBaselineUnavailable)
                    } else if dirty {
                        tr(cx, M::EditorUnsavedChanges)
                    } else {
                        "UTF-8"
                    }),
            );
        if let Some(comparison) = &self.compared {
            let summary = comparison.first_difference.map_or_else(
                || tr(cx, M::EditorSnapshotsIdentical).to_owned(),
                |line| editor_text(cx, EditorText::FirstDifference { line }),
            );
            return frame
                .child(div().text_sm().child(summary))
                .child(
                    div().child(
                        Button::new("compare-back")
                            .small()
                            .label(tr(cx, M::EditorReturnEditing))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.compared = None;
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .flex()
                        .gap_2()
                        .child(wrap(
                            "compare-remote",
                            &comparison.remote,
                            tr(cx, M::EditorRemoteSnapshot),
                        ))
                        .child(wrap(
                            "compare-draft",
                            &comparison.draft,
                            tr(cx, M::EditorCapturedDraft),
                        )),
                );
        }
        let editor = self.editor.clone();
        let replace_editor = editor.clone();
        let busy = !self.idle();
        let presentation = self.presentation;
        let cancellable = self.saving.as_ref().is_some_and(|save| {
            matches!(
                save.observed,
                UploadState::Queued | UploadState::Running { .. }
            )
        });
        frame
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("editor-find")
                            .small()
                            .ghost()
                            .label(tr(cx, M::EditorFind))
                            .on_click(move |_, _, cx| {
                                editor.update(cx, |state, cx| state.open_search(false, cx));
                            }),
                    )
                    .child(
                        Button::new("editor-replace")
                            .small()
                            .ghost()
                            .label(tr(cx, M::EditorReplace))
                            .on_click(move |_, _, cx| {
                                replace_editor.update(cx, |state, cx| state.open_search(true, cx));
                            }),
                    )
                    .child(
                        Button::new("editor-format-json")
                            .small()
                            .ghost()
                            .label(tr(cx, M::EditorFormatJson))
                            .disabled(
                                busy || presentation.is_none()
                                    || !strict_json_path(&self.version.path),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_draft_action(
                                    DraftAction::FormatJson,
                                    presentation,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("editor-save")
                            .small()
                            .label(tr(cx, M::EditorSave))
                            .disabled(!connected || busy || !dirty || self.baseline.is_none())
                            .on_click(cx.listener(Self::prepare_replace)),
                    )
                    .child(
                        Button::new("editor-save-as")
                            .small()
                            .label(tr(cx, M::EditorSaveAs))
                            .disabled(!connected || busy)
                            .on_click(cx.listener(Self::begin_save_as)),
                    )
                    .when(cancellable, |row| {
                        row.child(
                            Button::new("editor-copy-cancel")
                                .small()
                                .ghost()
                                .label(tr(cx, M::EditorCancelSave))
                                .on_click(cx.listener(Self::cancel_save)),
                        )
                    })
                    .child(
                        Button::new("editor-reload")
                            .small()
                            .ghost()
                            .label(tr(cx, M::EditorReload))
                            .disabled(!connected || busy || presentation.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_draft_action(
                                    DraftAction::Reload,
                                    presentation,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("editor-discard")
                            .small()
                            .ghost()
                            .label(tr(cx, M::EditorDiscard))
                            .disabled(!dirty || busy || presentation.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_draft_action(
                                    DraftAction::Discard,
                                    presentation,
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new("editor-compare")
                            .small()
                            .ghost()
                            .label(tr(cx, M::CompareRemote))
                            .disabled(!connected || busy)
                            .on_click(cx.listener(Self::begin_compare)),
                    ),
            )
            .children(self.draft_confirmation.as_ref().map(|pending| {
                let nonce = pending.ticket.nonce;
                let (hint, label) = match pending.action {
                    DraftAction::Reload => (
                        tr(cx, M::EditorReloadConfirmWarning),
                        tr(cx, M::EditorConfirmReload),
                    ),
                    DraftAction::Discard => (
                        tr(cx, M::EditorDiscardConfirmWarning),
                        tr(cx, M::EditorConfirmDiscard),
                    ),
                    DraftAction::FormatJson => (
                        tr(cx, M::EditorFormatConfirmWarning),
                        tr(cx, M::EditorConfirmFormat),
                    ),
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child(hint))
                    .children(pending.formatted.as_ref().map(|formatted| {
                        div().text_xs().child(editor_text(
                            cx,
                            EditorText::DraftBytes {
                                before: pending.ticket.text.len(),
                                after: formatted.len(),
                            },
                        ))
                    }))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("editor-draft-confirm")
                                    .small()
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_draft_action(nonce, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("editor-draft-cancel")
                                    .small()
                                    .ghost()
                                    .label(tr(cx, M::Cancel))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.cancel_draft_action(nonce, window, cx);
                                    })),
                            ),
                    )
            }))
            .children(self.reloading.as_ref().map(|pending| {
                let nonce = pending.ticket.nonce;
                Button::new("editor-reload-cancel")
                    .small()
                    .ghost()
                    .label(tr(cx, M::EditorCancelReload))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.cancel_draft_action(nonce, window, cx);
                    }))
            }))
            .when(self.confirm_replace && connected, |frame| {
                frame.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(div().text_sm().child(tr(cx, M::EditorReplaceWarning)))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    Button::new("editor-commit-save")
                                        .small()
                                        .label(tr(cx, M::EditorConfirmReplace))
                                        .on_click(cx.listener(Self::submit_replace)),
                                )
                                .child(
                                    Button::new("editor-cancel-save")
                                        .small()
                                        .ghost()
                                        .label(tr(cx, M::Back))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_replace = false;
                                            this.focus(window, cx);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            .children(self.naming.as_ref().filter(|_| connected).map(|input| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .child(Input::new(input).small()),
                    )
                    .child(
                        Button::new("editor-as-confirm")
                            .small()
                            .label(tr(cx, M::EditorCreateNewFile))
                            .on_click(cx.listener(Self::submit_as)),
                    )
                    .child(
                        Button::new("editor-as-cancel")
                            .small()
                            .ghost()
                            .label(tr(cx, M::Cancel))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.naming = None;
                                this.notice.clear();
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    )
            }))
            .when(!self.notice.is_empty(), |x| {
                x.child(div().text_sm().child(self.notice.clone()))
            })
            .child(
                div().flex_1().min_h(px(0.)).child(
                    Editor::new(&self.editor)
                        .aria_label(tr(cx, M::EditorAriaLabel))
                        .h_full(),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DraftBinding, DraftTicket, EntityId, FileVersion, Format, Reloaded, Rope, TEXT_MAX_BYTES,
        TextSnapshot, first_difference, prepare_json_format, sibling, strict_json_path,
    };

    #[test]
    fn bom_and_crlf_round_trip_and_keep_original_convention() {
        let initial = "\u{feff}中\r\ne\u{301}\t\r\n";
        let (format, text) = Format::decode(initial.into()).unwrap();
        assert_eq!(text, "中\ne\u{301}\t\n");
        assert_eq!(format.encode(&text).unwrap(), initial);
        assert_eq!(
            format.encode(&(text + "末\n")).unwrap(),
            format!("{initial}末\r\n")
        );
    }

    #[test]
    fn refuses_lossy_newline_and_encoded_overflow() {
        assert!(Format::decode("a\r\nb\n".into()).is_err());
        assert!(Format::decode("a\rb".into()).is_err());
        let (format, _) = Format::decode("\u{feff}\r\n".into()).unwrap();
        assert!(format.encode(&"\n".repeat(TEXT_MAX_BYTES / 2)).is_err());
        assert!(format.encode("a\r\nb").is_err());
        assert!(format.encode("a\0b").is_err());
    }

    #[test]
    fn editor_validation_errors_are_typed_and_localized_without_mutating_draft() {
        use super::EditorValidationError;
        use session_core::profiles::ui_preferences::Locale;
        let Err(error) = Format::decode("a\0b".into()) else {
            panic!("NUL accepted")
        };
        assert_eq!(error, EditorValidationError::Nul);
        let message = error.message();
        assert!(message.text(Locale::English).contains("NUL"));
        assert!(message.text(Locale::SimplifiedChinese).contains("NUL"));
        let text = Rope::from("{bad}");
        let format = Format {
            bom: false,
            crlf: false,
        };
        assert_eq!(
            prepare_json_format("/fixture.json", format, &text),
            Err(EditorValidationError::InvalidJson)
        );
        assert_eq!(text.to_string(), "{bad}");
    }
    #[test]
    fn compare_marks_first_text_or_final_newline_difference() {
        assert_eq!(first_difference("甲\n乙\n", "甲\n乙\n"), None);
        assert_eq!(first_difference("甲\n乙\n", "甲\n丙\n"), Some(2));
        assert_eq!(first_difference("甲\n乙", "甲\n乙\n"), Some(3));
        assert_eq!(first_difference("甲\n乙", "甲"), Some(2));
    }

    #[test]
    fn save_acknowledges_only_submitted_text_and_original_generation() {
        let mut version = FileVersion {
            generation: 3,
            path: "/x/original".into(),
            saved: "original".into(),
        };
        assert!(!version.acknowledge_save(Some(4), "/x/stale".into(), "stale".into()));
        assert_eq!(version.path, "/x/original");
        assert_eq!(version.saved, "original");
        assert!(version.acknowledge_save(Some(3), "/x/new".into(), "submitted".into()));
        assert_eq!(version.path, "/x/new");
        assert_eq!(version.saved, "submitted");
        assert_ne!(version.saved, "edited again during save");
        assert_ne!(version.saved, "original");
    }

    #[test]
    fn save_as_target_is_a_different_sibling() {
        assert_eq!(sibling("/a", "新.txt").as_deref(), Some("/新.txt"));
        assert_eq!(
            sibling("/mnt/home/a", "x y").as_deref(),
            Some("/mnt/home/x y")
        );
        for bad in ["a", ".", "..", "", " x", "x ", "x/y", "x\\y", "x\n"] {
            assert_eq!(sibling("/dir/a", bad), None);
        }
    }
    #[test]
    fn draft_ticket_rejects_new_edit_generation_even_after_text_aba() {
        let binding = DraftBinding {
            owner: EntityId::from(1_u64),
            generation: 4,
            observed_generation: Some(4),
            path: "/file".into(),
            presentation: 8,
            revision: 3,
        };
        let text = Rope::from("draft");
        let ticket = DraftTicket {
            nonce: 9,
            binding: binding.clone(),
            text: text.clone(),
        };
        assert!(ticket.matches(9, Some(&binding), &text));
        let mut changed = binding.clone();
        // Two edits; the text is back to its original content.
        changed.revision += 2;
        assert!(!ticket.matches(9, Some(&changed), &text));
        // Preedit/changed text before the editor Change event is delivered.
        assert!(!ticket.matches(9, Some(&binding), &Rope::from("draft新")));
        // Confirmation closed and reopened on the same unchanged document.
        assert!(!ticket.matches(10, Some(&binding), &text));
        // A hidden document cannot apply a previously authorized read.
        assert!(!ticket.matches(9, None, &text));
    }

    #[test]
    fn draft_ticket_can_confirm_discard_of_a_draft_too_large_to_save() {
        let binding = DraftBinding {
            owner: EntityId::from(1_u64),
            generation: 4,
            observed_generation: Some(4),
            path: "/file".into(),
            presentation: 8,
            revision: 3,
        };
        let text = Rope::from("x".repeat(TEXT_MAX_BYTES + 1).as_str());
        let ticket = DraftTicket {
            nonce: 9,
            binding: binding.clone(),
            text: text.clone(),
        };
        assert!(ticket.matches(9, Some(&binding), &text));
        let (format, _) = Format::decode("saved".into()).unwrap();
        assert!(format.encode(&text.to_string()).is_err());
    }

    #[test]
    fn draft_ticket_rejects_retarget_reconnect_and_presentation_aba() {
        let binding = DraftBinding {
            owner: EntityId::from(1_u64),
            generation: 4,
            observed_generation: Some(4),
            path: "/file".into(),
            presentation: 8,
            revision: 3,
        };
        let text = Rope::from("draft");
        let ticket = DraftTicket {
            nonce: 9,
            binding: binding.clone(),
            text: text.clone(),
        };
        for other in [
            DraftBinding {
                owner: EntityId::from(2_u64),
                ..binding.clone()
            },
            DraftBinding {
                generation: 5,
                ..binding.clone()
            },
            DraftBinding {
                observed_generation: None,
                ..binding.clone()
            },
            DraftBinding {
                observed_generation: Some(5),
                ..binding.clone()
            },
            DraftBinding {
                path: "/other".into(),
                ..binding.clone()
            },
            DraftBinding {
                presentation: 10,
                ..binding.clone()
            },
        ] {
            assert!(!ticket.matches(9, Some(&other), &text));
        }
    }

    #[test]
    fn reload_decodes_new_format_without_inventing_a_missing_baseline() {
        let wire = "\u{feff}第一行\r\n第二行\r\n";
        let loaded = Reloaded::decode(TextSnapshot {
            text: wire.into(),
            baseline: None,
        })
        .unwrap();
        assert_eq!(loaded.saved, "第一行\n第二行\n");
        assert_eq!(loaded.format.encode(&loaded.saved).unwrap(), wire);
        assert!(loaded.baseline.is_none());
        for invalid in ["a\r\nb\nc", "a\0b", "a\rb"] {
            assert!(
                Reloaded::decode(TextSnapshot {
                    text: invalid.into(),
                    baseline: None
                })
                .is_err()
            );
        }
    }

    #[test]
    fn json_format_editor_plan_preserves_wire_format_tail_and_saved_baseline() {
        let original = "\u{feff}{\"z\":1,\"z\": 2}\r\n\r\n";
        let (format, draft) = Format::decode(original.into()).unwrap();
        let version = FileVersion {
            generation: 7,
            path: "/fixture/config.JSON".into(),
            saved: draft.clone(),
        };
        let text = Rope::from(draft.as_str());
        let formatted = prepare_json_format(&version.path, format, &text)
            .unwrap()
            .unwrap();
        assert_eq!(formatted, "{\n  \"z\": 1,\n  \"z\": 2\n}\n\n");
        assert_eq!(
            format.encode(&formatted).unwrap(),
            "\u{feff}{\r\n  \"z\": 1,\r\n  \"z\": 2\r\n}\r\n\r\n"
        );
        assert_eq!(version.saved, draft);
        assert_ne!(formatted, version.saved);
        assert_eq!(
            prepare_json_format(&version.path, format, &Rope::from(formatted.as_str())),
            Ok(None)
        );
        for other in ["/a.txt", "/a.jsonc", "/a.json.bak", "/json/path"] {
            assert!(!strict_json_path(other));
            assert!(prepare_json_format(other, format, &text).is_err());
        }
        assert!(prepare_json_format(&version.path, format, &Rope::from("{bad}")).is_err());
    }
    #[test]
    fn json_format_editor_plan_refuses_wire_overflow_and_stale_aba() {
        let format = Format {
            bom: true,
            crlf: true,
        };
        let input = format!("[{}0]", "0,".repeat(TEXT_MAX_BYTES / 6));
        // LF formatted output fits the normalized cap; restoring CRLF
        // pushes actual on-wire result above the cap.
        let normalized = session_core::editor_format::format_json(&input)
            .unwrap()
            .unwrap();
        assert!(normalized.len() <= TEXT_MAX_BYTES);
        assert!(format.encode(&normalized).is_err());
        assert!(prepare_json_format("/fixture.json", format, &Rope::from(input.as_str())).is_err());
        let source = Rope::from("{\"k\":1}");
        let binding = DraftBinding {
            owner: EntityId::from(1_u64),
            generation: 4,
            observed_generation: Some(4),
            path: "/fixture.json".into(),
            presentation: 8,
            revision: 1,
        };
        let ticket = DraftTicket {
            nonce: 3,
            binding: binding.clone(),
            text: source.clone(),
        };
        assert!(
            prepare_json_format(&binding.path, format, &source)
                .unwrap()
                .is_some()
        );
        assert!(ticket.matches(3, Some(&binding), &source));
        let changed = DraftBinding {
            revision: 3,
            ..binding.clone()
        };
        assert!(!ticket.matches(3, Some(&changed), &source));
        let changed = DraftBinding {
            observed_generation: Some(5),
            ..binding.clone()
        };
        assert!(!ticket.matches(3, Some(&changed), &source));
        assert!(!ticket.matches(4, Some(&binding), &source));
    }

    // This deliberately uses the shipped GPUI headless Linux platform, not
    // a fake editor or an extra test-support dependency. Run alone under a
    // host timeout: it owns a short actual application event loop.
    #[cfg(target_os = "linux")]
    #[::core::prelude::v1::test]
    #[ignore = "explicit headless GPUI event-loop test; run separately with a timeout"]
    fn json_format_headless_undo_redo_roundtrip() {
        use gpui_kit::{
            component::input::{Editor, EditorState},
            *,
        };
        use std::{
            sync::{
                Arc,
                atomic::{AtomicU8, Ordering},
            },
            time::Duration,
        };
        struct Probe {
            editor: Entity<EditorState>,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(Editor::new(&self.editor).h_full())
            }
        }
        const INITIAL: &str = "{\"z\":1,\"z\":2}";
        let formatted = session_core::editor_format::format_json(INITIAL)
            .unwrap()
            .unwrap();
        let completed = Arc::new(AtomicU8::new(0));
        let report = completed.clone();
        gpui_kit::platform::headless().run(move |cx| {
            gpui_kit::init(cx);
            let timer = cx.background_executor().clone();
            let opening = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Probe {
                    editor: cx.new(|cx| EditorState::new(window, cx).default_value(INITIAL)),
                })
            });
            cx.spawn(async move |cx| {
                if let Ok((window, view)) = opening.await {
                    let applied = window
                        .update(cx, |_, window, cx| {
                            let editor = view.read(cx).editor.clone();
                            editor.update(cx, |state, cx| {
                                state.focus(window, cx);
                                state.replace_all(formatted.clone(), window, cx);
                            });
                            let equal = editor.read(cx).text().chars().eq(formatted.chars());
                            window.draw(cx).clear(cx);
                            window.dispatch_action(Box::new(gpui_kit::base::input::Undo), cx);
                            equal
                        })
                        .unwrap_or(false);
                    if applied {
                        report.store(1, Ordering::Relaxed);
                        timer.timer(Duration::from_millis(30)).await;
                        let undone = window
                            .update(cx, |_, window, cx| {
                                let editor = view.read(cx).editor.clone();
                                let equal = editor.read(cx).text().chars().eq(INITIAL.chars());
                                window.draw(cx).clear(cx);
                                window.dispatch_action(Box::new(gpui_kit::base::input::Redo), cx);
                                equal
                            })
                            .unwrap_or(false);
                        if undone {
                            report.store(2, Ordering::Relaxed);
                            timer.timer(Duration::from_millis(30)).await;
                            let redone = window
                                .update(cx, |_, _, cx| {
                                    view.read(cx)
                                        .editor
                                        .read(cx)
                                        .text()
                                        .chars()
                                        .eq(formatted.chars())
                                })
                                .unwrap_or(false);
                            if redone {
                                report.store(3, Ordering::Relaxed);
                            }
                        }
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        assert_eq!(
            completed.load(Ordering::Relaxed),
            3,
            "actual GPUI format/undo/redo"
        );
    }
}
