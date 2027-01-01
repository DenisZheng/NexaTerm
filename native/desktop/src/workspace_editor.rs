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
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    editor_format_worker::Language as FormatLanguage,
    localization::{EditorText, UiMessage as M, editor_text, tr},
    ssh_view::SshView,
    workspace::Workspace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    MatureSize,
    MatureText,
    MatureTail,
    MatureRefused,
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
            Self::MatureSize => M::EditorMatureSize,
            Self::MatureText => M::EditorMatureText,
            Self::MatureTail => M::EditorMatureTail,
            Self::MatureRefused => M::EditorMatureRefused,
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

// Syntax detection is separate from formatter admission. Only the exact
// acknowledged POSIX file name selects a known grammar; neither content
// sniffing, URLs, nor the draft's Save As destination can select it.
const SYNTAX_MAX_BYTES: usize = 256 * 1024;
const SYNTAX_MAX_LINE_BYTES: usize = 8 * 1024;

fn syntax_path(path: &str) -> &'static str {
    let leaf = path.rsplit('/').next().unwrap_or("");
    let name = leaf.to_ascii_lowercase();
    match name.as_str() {
        "makefile" | "gnumakefile" => return "make",
        "dockerfile" | "containerfile" => return "dockerfile",
        ".bashrc" | ".bash_profile" | ".profile" | ".zshrc" => return "bash",
        _ => {}
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return "text";
    };
    if stem.is_empty() {
        return "text";
    }
    match ext {
        "rs" => "rust",
        "py" | "pyw" => "python",
        "sh" | "bash" | "zsh" => "bash",
        "js" | "mjs" | "cjs" => "javascript",
        // The locked two-face collection has React TSX but no separate JSX
        // grammar. TSX is the JSX-capable superset for presentation only.
        "jsx" => "tsx",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "json" => "json",
        "jsonc" => "jsonc",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "xml" => "xml",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" | "hxx" => "cpp",
        "cs" => "csharp",
        "go" => "go",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "rb" => "ruby",
        "php" => "php",
        "lua" => "lua",
        "zig" => "zig",
        "sql" => "sql",
        "diff" | "patch" => "diff",
        "ini" => "ini",
        _ => "text",
    }
}

// Bounded preflight independent of rope chunk boundaries. Invalid UTF-8
// and NUL are already rejected by the remote text path; additionally reject
// control-bearing UTF-8 and huge lines for the optional parser. No partial
// syntax result is used for an ineligible buffer.
fn syntax_language<'a>(
    path: &str,
    byte_len: usize,
    chunks: impl IntoIterator<Item = &'a str>,
) -> &'static str {
    let language = syntax_path(path);
    if language == "text" || byte_len > SYNTAX_MAX_BYTES {
        return "text";
    }
    let mut line = 0;
    for chunk in chunks {
        for ch in chunk.chars() {
            if ch == '\n' {
                line = 0;
            } else {
                if ch.is_control() && ch != '\t' {
                    return "text";
                }
                line += ch.len_utf8();
                if line > SYNTAX_MAX_LINE_BYTES {
                    return "text";
                }
            }
        }
    }
    language
}

fn syntax_editor(
    text: String,
    path: &str,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) -> EditorState {
    let language = syntax_language(path, text.len(), [text.as_str()]);
    // gpui-component's Editor render installs the standard highlighter
    // factory. The Cargo syntect feature supplies its actual parser and
    // theme style resolver. Do not install a second tokenizer or fake labels.
    EditorState::new(window, cx)
        .language(language)
        .folding(false)
        .default_value(text)
}

fn sync_syntax(editor: &Entity<EditorState>, path: &str, cx: &mut App) {
    let state = editor.read(cx);
    let text = state.text();
    let language = syntax_language(path, text.len(), text.chunks());
    if state.language_name().as_ref() != language {
        // Replaces only the parser state; edit, selection, IME and undo
        // history remain owned by the same editor entity.
        editor.update(cx, |state, cx| state.set_highlighter(language, cx));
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

fn mature_language(path: &str) -> Option<FormatLanguage> {
    FormatLanguage::for_path(path).filter(|language| *language != FormatLanguage::Json)
}

fn language_name(language: FormatLanguage) -> &'static str {
    match language {
        FormatLanguage::Json => "JSON",
        FormatLanguage::JavaScript => "JS",
        FormatLanguage::JavaScriptModule => "MJS",
        FormatLanguage::JavaScriptCommonJs => "CJS",
        FormatLanguage::JavaScriptJsx => "JSX",
        FormatLanguage::TypeScript => "TS",
        FormatLanguage::TypeScriptTsx => "TSX",
        FormatLanguage::Jsonc => "JSONC",
        FormatLanguage::Css => "CSS",
        FormatLanguage::Scss => "SCSS",
        FormatLanguage::Less => "Less",
        FormatLanguage::Html => "HTML",
    }
}

fn prepare_mature_source(
    language: FormatLanguage,
    format: Format,
    text: &Rope,
) -> Result<String, EditorValidationError> {
    if language == FormatLanguage::Json {
        return Err(EditorValidationError::MatureRefused);
    }
    // Check the tighter worker cap before allocating the entire Rope.
    if text.len() > language.input_limit() {
        return Err(EditorValidationError::MatureSize);
    }
    let source = text.to_string();
    if source.starts_with('\u{feff}') || source.contains(['\r', '\0']) {
        return Err(EditorValidationError::MatureText);
    }
    format.encode(&source)?;
    Ok(source)
}

fn trailing_ascii_space(text: &str) -> &str {
    &text[text
        .trim_end_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
        .len()..]
}

fn validate_mature_output(
    language: FormatLanguage,
    format: Format,
    original: &Rope,
    formatted: String,
) -> Result<Option<String>, EditorValidationError> {
    let source = prepare_mature_source(language, format, original)?;
    if formatted.len() > language.input_limit() {
        return Err(EditorValidationError::MatureSize);
    }
    if formatted.is_empty() || formatted.starts_with('\u{feff}') || formatted.contains(['\r', '\0'])
    {
        return Err(EditorValidationError::MatureText);
    }
    // The worker's guard verifies its exact returned text. Do not patch the
    // result afterwards: HTML text / comments can make whitespace semantic.
    if trailing_ascii_space(&source) != trailing_ascii_space(&formatted) {
        return Err(EditorValidationError::MatureTail);
    }
    format.encode(&formatted)?;
    Ok((source != formatted).then_some(formatted))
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
    FormatMature(FormatLanguage, Format),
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

// One bounded worker process globally, including a job whose UI was retired.
// The owned permit lives in the background closure until its worker returns.
static FORMAT_BUSY: AtomicBool = AtomicBool::new(false);

struct FormatPermit;

impl FormatPermit {
    fn acquire() -> Option<Self> {
        FORMAT_BUSY
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for FormatPermit {
    fn drop(&mut self) {
        FORMAT_BUSY.store(false, Ordering::Release);
    }
}

struct Formatting {
    ticket: DraftTicket,
    language: FormatLanguage,
    format: Format,
    _work: Task<()>,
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
    formatting: Option<Formatting>,
    notice: String,
    _changes: Subscription,
    _editor_state: Subscription,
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
            let editor = cx.new(|cx| syntax_editor(saved.clone(), &path, window, cx));
            let changes = cx.subscribe(&editor, Self::on_editor_change);
            let editor_state = cx.observe(&editor, Self::on_editor_state_change);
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
                formatting: None,
                notice: String::new(),
                _changes: changes,
                _editor_state: editor_state,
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
            && self.formatting.is_none()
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
        let interrupted = self.draft_confirmation.take().is_some()
            | self.reloading.take().is_some()
            | self.formatting.take().is_some();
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
            sync_syntax(&self.editor, &self.version.path, cx);
            self.cancel_stale_draft_action(cx);
            cx.notify();
        }
    }

    fn mature_action_pending(&self) -> bool {
        self.formatting.is_some()
            || self
                .draft_confirmation
                .as_ref()
                .is_some_and(|pending| matches!(pending.action, DraftAction::FormatMature(..)))
    }

    fn on_editor_state_change(&mut self, source: Entity<EditorState>, cx: &mut Context<Self>) {
        if source.entity_id() == self.editor.entity_id()
            && self.mature_action_pending()
            && source.read(cx).is_composing()
        {
            self.invalidate_draft_action(tr(cx, M::EditorFinishIme), cx);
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
            || self
                .formatting
                .as_ref()
                .is_some_and(|pending| !self.ticket_is_current(&pending.ticket, cx))
            || (self.mature_action_pending() && self.editor.read(cx).is_composing())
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

    fn begin_mature_format(
        &mut self,
        language: FormatLanguage,
        captured_presentation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if captured_presentation.is_none()
            || captured_presentation != self.presentation
            || !self.authority_is_current(cx)
            || !self.idle()
            || self.current_owner(cx).is_none()
            || mature_language(&self.version.path) != Some(language)
        {
            return;
        }
        if self.composing(window, cx) {
            self.notice = tr(cx, M::EditorFinishIme).into();
            cx.notify();
            return;
        }
        let Some(binding) = self.binding(cx) else {
            return;
        };
        let text = self.editor.read(cx).text().clone();
        let format = self.format;
        let source = match prepare_mature_source(language, format, &text) {
            Ok(source) => source,
            Err(error) => {
                self.notice = tr(cx, error.message()).into();
                cx.notify();
                return;
            }
        };
        let Some(permit) = FormatPermit::acquire() else {
            self.notice = tr(cx, M::EditorMatureBusy).into();
            cx.notify();
            return;
        };
        self.draft_nonce += 1;
        let nonce = self.draft_nonce;
        let ticket = DraftTicket {
            nonce,
            binding,
            text,
        };
        let executor = cx.background_executor().clone();
        let work = cx.spawn_in(window, async move |this, cx| {
            let result = executor
                .spawn(async move {
                    // Do not release the permit on UI cancellation while
                    // the synchronous isolated process is still running.
                    let _permit = permit;
                    language.format(&source)
                })
                .await;
            let _ = cx.update(|window, app| {
                let _ = this.update(app, |this, cx| {
                    this.finish_mature_format(nonce, result, window, cx);
                });
            });
        });
        self.formatting = Some(Formatting {
            ticket,
            language,
            format,
            _work: work,
        });
        self.notice = tr(cx, M::EditorMatureFormatting).into();
        cx.notify();
    }

    fn finish_mature_format(
        &mut self,
        nonce: u64,
        result: Result<Option<String>, &'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .formatting
            .as_ref()
            .is_none_or(|pending| pending.ticket.nonce != nonce)
        {
            return;
        }
        let pending = self.formatting.take().unwrap();
        // Async window callback may arrive before Workspace's next poll.
        // No result can target a hidden, rebound, composing or edited draft.
        if !self.authority_is_current(cx)
            || !self.ticket_is_current(&pending.ticket, cx)
            || !self.idle()
            || self.current_owner(cx).is_none()
            || pending.format != self.format
            || mature_language(&self.version.path) != Some(pending.language)
            || self.composing(window, cx)
        {
            self.notice = tr(cx, M::EditorActionStale).into();
            cx.notify();
            return;
        }
        // Worker errors contain private static messages; do not branch on
        // their text. Expose a typed localized refusal without diagnostics.
        let candidate = result
            .map_err(|_| EditorValidationError::MatureRefused)
            .and_then(|value| match value {
                Some(formatted) => validate_mature_output(
                    pending.language,
                    pending.format,
                    &pending.ticket.text,
                    formatted,
                ),
                None => Ok(None),
            });
        match candidate {
            Ok(Some(formatted)) => {
                // Like the shipped JSON flow, require separate explicit
                // confirmation before editing the existing editor entity.
                self.draft_confirmation = Some(DraftConfirmation {
                    action: DraftAction::FormatMature(pending.language, pending.format),
                    ticket: pending.ticket,
                    formatted: Some(formatted),
                });
                self.notice.clear();
            }
            Ok(None) => self.notice = tr(cx, M::EditorMatureUnchanged).into(),
            Err(error) => self.notice = tr(cx, error.message()).into(),
        }
        cx.notify();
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
            || self
                .formatting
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
            DraftAction::FormatMature(language, format) => {
                if self.current_owner(cx).is_none()
                    || self.format != format
                    || mature_language(&self.version.path) != Some(language)
                {
                    self.notice = tr(cx, M::EditorFormatPlanStale).into();
                    cx.notify();
                    return;
                }
                let result = formatted
                    .ok_or(EditorValidationError::MatureRefused)
                    .and_then(|formatted| {
                        validate_mature_output(language, format, &ticket.text, formatted)
                    });
                match result {
                    Ok(Some(formatted)) => {
                        // One undoable local replacement. Do not install a
                        // new editor, change saved/baseline/path, or write SFTP.
                        self.draft_nonce += 1;
                        self.editor.update(cx, |state, cx| {
                            state.replace_all(formatted, window, cx);
                        });
                        self.notice = tr(cx, M::EditorMatureApplied).into();
                    }
                    Ok(None) => self.notice = tr(cx, M::EditorMatureUnchanged).into(),
                    Err(error) => self.notice = tr(cx, error.message()).into(),
                }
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
        let editor = cx.new(|cx| syntax_editor(text, &self.version.path, window, cx));
        self._changes = cx.subscribe(&editor, Self::on_editor_change);
        self._editor_state = cx.observe(&editor, Self::on_editor_state_change);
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
            || self.formatting.is_some()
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
                        // The exact successful save receipt, not a proposed
                        // destination or failed write, changes the language.
                        sync_syntax(&self.editor, &self.version.path, cx);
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
                    let left = cx.new(|cx| syntax_editor(remote, &self.version.path, window, cx));
                    let right = cx.new(|cx| syntax_editor(draft, &self.version.path, window, cx));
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
        let mature = mature_language(&self.version.path);
        let format_label = mature.map_or_else(
            || tr(cx, M::EditorFormatJson).to_owned(),
            |language| {
                editor_text(
                    cx,
                    EditorText::FormatLanguage {
                        language: language_name(language),
                    },
                )
            },
        );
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
                        Button::new(if mature.is_some() {
                            "editor-format-mature"
                        } else {
                            "editor-format-json"
                        })
                        .small()
                        .ghost()
                        .label(format_label)
                        .disabled(
                            busy || presentation.is_none()
                                || (mature.is_some() && !connected)
                                || (mature.is_none() && !strict_json_path(&self.version.path)),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if let Some(language) = mature {
                                    this.begin_mature_format(language, presentation, window, cx);
                                } else {
                                    this.begin_draft_action(
                                        DraftAction::FormatJson,
                                        presentation,
                                        window,
                                        cx,
                                    );
                                }
                            },
                        )),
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
                    DraftAction::FormatMature(..) => (
                        tr(cx, M::EditorMatureConfirmWarning),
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
            .children(self.formatting.as_ref().map(|pending| {
                let nonce = pending.ticket.nonce;
                Button::new("editor-format-cancel")
                    .small()
                    .ghost()
                    .label(tr(cx, M::EditorMatureCancel))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.cancel_draft_action(nonce, window, cx);
                    }))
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

    #[test]
    fn mature_dispatch_and_local_validation_keep_strict_json_separate() {
        use super::{
            EditorValidationError, FormatLanguage, language_name, mature_language,
            prepare_mature_source,
        };
        let format = Format {
            bom: true,
            crlf: true,
        };
        let extensions = [
            ("jsonc", FormatLanguage::Jsonc),
            ("js", FormatLanguage::JavaScript),
            ("mjs", FormatLanguage::JavaScriptModule),
            ("cjs", FormatLanguage::JavaScriptCommonJs),
            ("jsx", FormatLanguage::JavaScriptJsx),
            ("ts", FormatLanguage::TypeScript),
            ("tsx", FormatLanguage::TypeScriptTsx),
            ("css", FormatLanguage::Css),
            ("scss", FormatLanguage::Scss),
            ("less", FormatLanguage::Less),
            ("html", FormatLanguage::Html),
            ("HTM", FormatLanguage::Html),
        ];
        for (suffix, language) in extensions {
            assert_eq!(
                mature_language(&format!("/fixture/名字.{suffix}")),
                Some(language)
            );
            assert!(!language_name(language).is_empty());
        }
        for path in [
            "/fixture/a.json",
            "/fixture/.json",
            "/fixture/.ts",
            "/fixture/a.sass",
            "/fixture/a.component.html",
            "/fixture/a.vue",
            "/fixture/a.js.bak",
        ] {
            assert_eq!(mature_language(path), None);
        }
        let language = FormatLanguage::JavaScript;
        let limit = language.input_limit();
        assert_eq!(
            prepare_mature_source(
                language,
                format,
                &Rope::from("x".repeat(limit + 1).as_str())
            ),
            Err(EditorValidationError::MatureSize)
        );
        for bad in ["a\r\nb", "a\0b", "\u{feff}a"] {
            assert_eq!(
                prepare_mature_source(language, format, &Rope::from(bad)),
                Err(EditorValidationError::MatureText)
            );
        }
        assert_eq!(
            prepare_mature_source(FormatLanguage::Json, format, &Rope::from("{}")),
            Err(EditorValidationError::MatureRefused)
        );
        assert_eq!(
            prepare_mature_source(language, format, &Rope::from("const a=1;\n")).unwrap(),
            "const a=1;\n"
        );
    }

    #[test]
    fn mature_output_preserves_bom_newline_tail_and_saved_baseline() {
        use super::{EditorValidationError, FormatLanguage, validate_mature_output};
        let wire = "\u{feff}const a={x:1,y:2};\r\n\r\n";
        let (format, source) = Format::decode(wire.into()).unwrap();
        let actual = crate::editor_format_js_ts::format_js_family(&source, "js")
            .unwrap()
            .unwrap();
        let rope = Rope::from(source.as_str());
        let version = FileVersion {
            generation: 7,
            path: "/fixture/a.js".into(),
            saved: source.clone(),
        };
        let plan = validate_mature_output(FormatLanguage::JavaScript, format, &rope, actual)
            .unwrap()
            .unwrap();
        let encoded = format.encode(&plan).unwrap();
        assert!(encoded.starts_with('\u{feff}'));
        assert!(encoded.ends_with("\r\n\r\n"));
        assert!(!encoded.replace("\r\n", "").contains('\n'));
        assert_eq!(version.saved, source);
        assert_ne!(plan, version.saved);
        let raw = Rope::from("x; \t\n");
        let control_tail = Rope::from("x; \x0b\x0c\n");
        assert_eq!(
            validate_mature_output(
                FormatLanguage::JavaScript,
                format,
                &control_tail,
                "x;\n".into()
            ),
            Err(EditorValidationError::MatureTail)
        );
        assert_eq!(
            validate_mature_output(FormatLanguage::JavaScript, format, &raw, "x;\n".into()),
            Err(EditorValidationError::MatureTail)
        );
        assert_eq!(
            validate_mature_output(FormatLanguage::JavaScript, format, &raw, "x; \t\n".into()),
            Ok(None)
        );
        assert_eq!(
            validate_mature_output(
                FormatLanguage::JavaScript,
                format,
                &raw,
                "x".repeat(FormatLanguage::JavaScript.input_limit() + 1)
            ),
            Err(EditorValidationError::MatureSize)
        );
        assert_eq!(
            validate_mature_output(
                FormatLanguage::JavaScript,
                format,
                &raw,
                "\u{feff}x; \t\n".into()
            ),
            Err(EditorValidationError::MatureText)
        );
    }

    #[test]
    fn mature_worker_permit_and_exact_draft_ticket_prevent_stale_retargeting() {
        use super::FormatPermit;
        let permit = FormatPermit::acquire().expect("first permit");
        assert!(FormatPermit::acquire().is_none());
        // The worker owns the permit until completion; retiring the visible
        // ticket cannot grant a second worker.
        let binding = DraftBinding {
            owner: EntityId::from(1_u64),
            generation: 7,
            observed_generation: Some(7),
            path: "/fixture/a.ts".into(),
            presentation: 5,
            revision: 2,
        };
        let text = Rope::from("const a=1;");
        let ticket = DraftTicket {
            nonce: 8,
            binding: binding.clone(),
            text: text.clone(),
        };
        for stale in [
            DraftBinding {
                path: "/fixture/b.css".into(),
                ..binding.clone()
            },
            DraftBinding {
                revision: 4,
                ..binding.clone()
            },
            DraftBinding {
                observed_generation: Some(8),
                ..binding.clone()
            },
            DraftBinding {
                presentation: 7,
                ..binding.clone()
            },
        ] {
            assert!(!ticket.matches(8, Some(&stale), &text));
        }
        assert!(!ticket.matches(9, Some(&binding), &text));
        assert!(!ticket.matches(8, None, &text));
        assert!(!ticket.matches(8, Some(&binding), &Rope::from("const a=2;")));
        assert!(ticket.matches(8, Some(&binding), &text));
        drop(ticket);
        assert!(FormatPermit::acquire().is_none());
        drop(permit);
        assert!(FormatPermit::acquire().is_some());
    }

    // Real GPUI edit/undo/redo with two synthetic language buffers and
    // verified worker-parser outputs, no network or user documents.
    #[cfg(target_os = "linux")]
    #[::core::prelude::v1::test]
    #[ignore = "explicit headless GPUI event-loop test; run separately with a timeout"]
    fn mature_format_headless_undo_redo_mixed_documents() {
        use super::{FormatLanguage, validate_mature_output};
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
            editors: [Entity<EditorState>; 2],
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().flex().flex_col().children(
                    self.editors
                        .iter()
                        .map(|editor| div().flex_1().child(Editor::new(editor).h_full())),
                )
            }
        }
        let drafts = ["const a={x:1,y:2};\n", ".a{color:red;margin:0;}\n"];
        let actual = [
            crate::editor_format_js_ts::format_js_family(drafts[0], "js")
                .unwrap()
                .unwrap(),
            crate::editor_format_css::format_css(drafts[1], raffia::Syntax::Css)
                .unwrap()
                .unwrap(),
        ];
        let languages = [FormatLanguage::JavaScript, FormatLanguage::Css];
        let format = Format {
            bom: false,
            crlf: false,
        };
        let plans = std::array::from_fn::<_, 2, _>(|i| {
            validate_mature_output(
                languages[i],
                format,
                &Rope::from(drafts[i]),
                actual[i].clone(),
            )
            .unwrap()
            .unwrap()
        });
        let completed = Arc::new(AtomicU8::new(0));
        let report = completed.clone();
        gpui_kit::platform::headless().run(move |cx| {
            gpui_kit::init(cx);
            let timer = cx.background_executor().clone();
            // open_window builds a real pair of editors.
            let opening = gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                cx.new(|cx| Probe {
                    editors: std::array::from_fn(|i| {
                        cx.new(|cx| EditorState::new(window, cx).default_value(drafts[i]))
                    }),
                })
            });
            cx.spawn(async move |cx| {
                if let Ok((window, view)) = opening.await {
                    for i in 0..2 {
                        let other = 1 - i;
                        let other_expected = if i == 0 {
                            drafts[other]
                        } else {
                            plans[other].as_str()
                        };
                        let applied = window
                            .update(cx, |_, window, cx| {
                                let editors = view.read(cx).editors.clone();
                                editors[i].update(cx, |state, cx| {
                                    state.focus(window, cx);
                                    state.replace_all(plans[i].clone(), window, cx);
                                });
                                let equal = editors[i].read(cx).text().chars().eq(plans[i].chars())
                                    && editors[other]
                                        .read(cx)
                                        .text()
                                        .chars()
                                        .eq(other_expected.chars());
                                window.draw(cx).clear(cx);
                                window.dispatch_action(Box::new(gpui_kit::base::input::Undo), cx);
                                equal
                            })
                            .unwrap_or(false);
                        if !applied {
                            break;
                        }
                        report.fetch_add(1, Ordering::Relaxed);
                        timer.timer(Duration::from_millis(30)).await;
                        let undone = window
                            .update(cx, |_, window, cx| {
                                let editors = view.read(cx).editors.clone();
                                let equal =
                                    editors[i].read(cx).text().chars().eq(drafts[i].chars())
                                        && editors[other]
                                            .read(cx)
                                            .text()
                                            .chars()
                                            .eq(other_expected.chars());
                                window.draw(cx).clear(cx);
                                window.dispatch_action(Box::new(gpui_kit::base::input::Redo), cx);
                                equal
                            })
                            .unwrap_or(false);
                        if !undone {
                            break;
                        }
                        report.fetch_add(1, Ordering::Relaxed);
                        timer.timer(Duration::from_millis(30)).await;
                        let redone = window
                            .update(cx, |_, _, cx| {
                                let editors = view.read(cx).editors.clone();
                                editors[i].read(cx).text().chars().eq(plans[i].chars())
                                    && editors[other]
                                        .read(cx)
                                        .text()
                                        .chars()
                                        .eq(other_expected.chars())
                            })
                            .unwrap_or(false);
                        if !redone {
                            break;
                        }
                        report.fetch_add(1, Ordering::Relaxed);
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
        assert_eq!(
            completed.load(Ordering::Relaxed),
            6,
            "actual two-editor mature format/undo/redo"
        );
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

#[cfg(test)]
mod syntax_tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn remote_syntax_is_bounded_exact_path_and_chunk_independent() {
        for (path, expected) in [
            ("/tmp/main.RS", "rust"),
            ("/tmp/hello.tsx", "tsx"),
            ("/tmp/hello.jsx", "tsx"),
            ("/tmp/Dockerfile", "dockerfile"),
            ("/tmp/.bashrc", "bash"),
            ("/tmp/code.rs.txt", "text"),
            ("/tmp/code.rs/README", "text"),
            ("/tmp/script", "text"),
            ("/tmp/.rs", "text"),
            ("/tmp/photo.png", "text"),
        ] {
            assert_eq!(syntax_language(path, 12, ["let x = 1;\n"]), expected);
        }
        assert_eq!(syntax_language("/tmp/a.rs", 1, ["\0"]), "text");
        assert_eq!(syntax_language("/tmp/a.rs", 2, ["\u{0085}"]), "text");
        assert_eq!(
            syntax_language("/tmp/a.rs", SYNTAX_MAX_BYTES + 1, ["x"]),
            "text"
        );
        let line = "x".repeat(SYNTAX_MAX_LINE_BYTES);
        assert_eq!(
            syntax_language("/tmp/a.rs", line.len() + 1, [line.as_str(), "x"]),
            "text"
        );
        assert_eq!(
            syntax_language("/tmp/a.rs", line.len() + 1, [line.as_str(), "\n"]),
            "rust"
        );
        assert_eq!(syntax_language("/tmp/a.rs", 4, ["x\n", "\t", "y"]), "rust");
    }

    // The normal headless test exercises the same Editor element that
    // installs gpui-component's built-in syntect factory. The separate
    // scene-capture test requires GPUI's optional bench-support API.
    #[::core::prelude::v1::test]
    #[ignore = "explicit headless GPUI event-loop test; run separately with a timeout"]
    fn remote_syntax_editor_path_change_undo_redo_and_large_file_remains_editable() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicU8, Ordering},
            },
            time::Duration,
        };
        const SOURCE: &str = "fn main() { let value = 42; }\n";
        const EDIT: &str = "fn main() { let value = 7; }\n";
        struct Probe {
            editor: Entity<EditorState>,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(Editor::new(&self.editor).h_full())
            }
        }
        let steps = Arc::new(AtomicU8::new(0));
        let report = steps.clone();
        gpui_kit::platform::headless().run(move |cx| {
            gpui_kit::init(cx);
            let timer = cx.background_executor().clone();
            let opening = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Probe {
                    editor: cx.new(|cx| syntax_editor(SOURCE.into(), "/tmp/main.rs", window, cx)),
                })
            });
            cx.spawn(async move |cx| {
                if let Ok((window, view)) = opening.await {
                    let applied = window
                        .update(cx, |_, window, cx| {
                            let editor = view.read(cx).editor.clone();
                            window.draw(cx).clear(cx);
                            if editor.read(cx).language_name().as_ref() != "rust" {
                                return false;
                            }
                            editor.update(cx, |state, cx| {
                                state.focus(window, cx);
                                state.replace_all(EDIT, window, cx);
                            });
                            sync_syntax(&editor, "/tmp/main.txt", cx);
                            window.draw(cx).clear(cx);
                            let state = editor.read(cx);
                            let applied =
                                state.language_name().as_ref() == "text" && state.text() == EDIT;
                            window.dispatch_action(Box::new(gpui_kit::base::input::Undo), cx);
                            applied
                        })
                        .unwrap_or(false);
                    if applied {
                        report.store(1, Ordering::Relaxed);
                        timer.timer(Duration::from_millis(30)).await;
                        let undone = window
                            .update(cx, |_, window, cx| {
                                let editor = view.read(cx).editor.clone();
                                sync_syntax(&editor, "/tmp/main.rs", cx);
                                window.draw(cx).clear(cx);
                                let state = editor.read(cx);
                                let undone = state.language_name().as_ref() == "rust"
                                    && state.text() == SOURCE;
                                window.dispatch_action(Box::new(gpui_kit::base::input::Redo), cx);
                                undone
                            })
                            .unwrap_or(false);
                        if undone {
                            report.store(2, Ordering::Relaxed);
                            timer.timer(Duration::from_millis(30)).await;
                            let redone = window
                                .update(cx, |_, window, cx| {
                                    let editor = view.read(cx).editor.clone();
                                    if editor.read(cx).text() != EDIT {
                                        return false;
                                    }
                                    // A large line is still a completely editable
                                    // ordinary buffer, but no longer highlights.
                                    let large = "x".repeat(SYNTAX_MAX_LINE_BYTES + 1);
                                    editor.update(cx, |state, cx| {
                                        state.replace_all(large.clone(), window, cx)
                                    });
                                    sync_syntax(&editor, "/tmp/main.rs", cx);
                                    let state = editor.read(cx);
                                    state.language_name().as_ref() == "text"
                                        && state.text() == large.as_str()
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
            steps.load(Ordering::Relaxed),
            3,
            "GPUI path change, undo, redo and plain fallback"
        );
    }
}
