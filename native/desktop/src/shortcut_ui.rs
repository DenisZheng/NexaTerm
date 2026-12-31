//! Independent shortcut settings dialog. Workspace owns modal exclusivity.
//! Only actual routed actions are editable; no global keymap mutation.
use crate::{
    localization,
    shortcut_runtime::{self, ROUTED},
};
use gpui_kit::{
    component::{
        Disableable, Selectable, Sizable, WindowExt,
        button::{Button, ButtonVariants},
        dialog::{DialogEntrance, DialogId},
        input::{Input, InputEvent, InputState},
    },
    *,
};
use session_core::profiles::ui_preferences::{
    Locale, UiPreferencesStore,
    shortcuts::{ACTIONS, ActionId, BindingError, Chord, Overrides},
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Label {
    Title,
    Policy,
    StartupUnreadable,
    ReadFailed,
    Running,
    Draft,
    Unavailable,
    Disabled,
    Input,
    Stage,
    Disable,
    Reset,
    ResetAll,
    StageOrReset,
    Edited,
    Applied,
    Apply,
    Reloaded,
    Reload,
    SaveUnconfirmed,
    Close,
    Invalid,
    Reserved,
    Conflict,
}
impl Label {
    fn text(self, cx: &App) -> &'static str {
        let (en, zh) = match self {
            Self::Title => ("Keyboard shortcuts", "快捷键"),
            Self::Policy => (
                "Preferences, quick-open, live terminal search, new/close current instance, command sender toggle and local AI review are available in their actual contexts. Edit one chord or explicitly disable/reset it; changes take effect after Apply. No global toolkit rebind, no restart.",
                "设置、快捷打开、实时终端搜索、新建/关闭当前实例、命令发送器切换、AI 本地审核均在实际适用范围内接入。编辑一个组合键或明确禁用/重置；应用后生效，不重绑全局组件键表，不重启。",
            ),
            Self::StartupUnreadable => (
                "Startup preferences unreadable; native defaults are active.",
                "启动时设置不可读取；当前使用原生默认快捷键。",
            ),
            Self::ReadFailed => (
                "Cannot read preferences; original file retained. Reload before editing.",
                "设置无法读取，原文件保留。重新读取后才能编辑。",
            ),
            Self::Running => ("Active", "当前生效"),
            Self::Draft => ("Draft", "待应用"),
            Self::Unavailable => (
                "Unavailable in this version; not routed",
                "当前版本未接入，不会触发",
            ),
            Self::Disabled => ("Disabled", "已禁用"),
            Self::Input => (
                "Canonical chord, e.g. Ctrl+Shift+J (or F4 for search navigation)",
                "组合键，例如 Ctrl+Shift+J（搜索定位可用 F4）",
            ),
            Self::Stage => ("Set draft chord", "设置草稿组合键"),
            Self::Disable => ("Disable selected", "禁用选中项"),
            Self::Reset => ("Reset selected", "重置选中项"),
            Self::ResetAll => ("Reset all available routes", "重置全部已接入项"),
            Self::StageOrReset => (
                "Unstaged chord text. Set, disable or reset it before switching or applying.",
                "组合键文本尚未进入草稿；切换或应用前请设置、禁用或重置。",
            ),
            Self::Edited => (
                "Draft updated; Apply is required.",
                "草稿已更新，仍需应用。",
            ),
            Self::Applied => ("Shortcuts saved and active.", "快捷键已保存并生效。"),
            Self::Apply => ("Apply and save", "应用并保存"),
            Self::Reloaded => (
                "Reloaded; previous draft discarded. Review and apply explicitly.",
                "已重新读取并放弃旧草稿。请重新审核后明确应用。",
            ),
            Self::Reload => ("Reload (discard draft)", "重新读取（放弃草稿）"),
            Self::SaveUnconfirmed => (
                "Save not confirmed (file may have changed or durability is unknown). Active bindings are unchanged. Reload and review before applying.",
                "保存未确认（文件可能已变化或持久化未知）；当前生效快捷键不变。请重新读取并审核后应用。",
            ),
            Self::Close => ("Close (discard draft)", "关闭（放弃草稿）"),
            Self::Invalid => (
                "Invalid chord. Use one canonical key with permitted modifiers.",
                "组合键无效；请使用一个键及允许的修饰键。",
            ),
            Self::Reserved => (
                "Reserved chord; raw terminal input, clipboard and platform/IME keys are protected.",
                "保留组合键；终端原始输入、剪贴板、系统及输入法按键受保护。",
            ),
            Self::Conflict => ("Conflicting actions", "快捷键冲突"),
        };
        match localization::active(cx).effective {
            Locale::English => en,
            Locale::SimplifiedChinese => zh,
        }
    }
}
pub(crate) fn toolbar_label(cx: &App) -> &'static str {
    Label::Title.text(cx)
}
fn action_label(id: ActionId, cx: &App) -> &'static str {
    let (en, zh) = match id {
        ActionId::QuickOpen => ("Quick open connection", "快速打开连接"),
        ActionId::OpenSettings => ("Open Preferences", "打开设置"),
        ActionId::NewTab => (
            "New terminal (same saved SSH/default local)",
            "新建终端（相同已保存 SSH / 默认本地）",
        ),
        ActionId::CloseTab => ("Close current terminal instance", "关闭当前终端实例"),
        ActionId::Find => ("Open/focus live terminal search", "打开/聚焦实时终端搜索"),
        ActionId::FindNext => ("Live search: next match", "实时搜索：下一个"),
        ActionId::FindPrevious => ("Live search: previous match", "实时搜索：上一个"),
        ActionId::AiLocal => (
            "AI: review question locally (never send)",
            "AI：本地审核问题（不发送）",
        ),
        ActionId::CommandSender => ("Command sender", "命令发送器"),
    };
    match localization::active(cx).effective {
        Locale::English => en,
        Locale::SimplifiedChinese => zh,
    }
}
fn chord_text(binding: Option<Chord>, cx: &App) -> String {
    binding.map_or_else(|| Label::Disabled.text(cx).into(), Chord::canonical)
}
#[derive(Clone, Copy)]
enum Notice {
    Plain(Label),
    Binding(BindingError),
}
impl Notice {
    fn text(self, cx: &App) -> String {
        match self {
            Self::Plain(label) => label.text(cx).into(),
            Self::Binding(BindingError::Invalid) => Label::Invalid.text(cx).into(),
            Self::Binding(BindingError::Reserved) => Label::Reserved.text(cx).into(),
            Self::Binding(BindingError::Unavailable) => Label::Unavailable.text(cx).into(),
            Self::Binding(BindingError::Conflict(a, b)) => format!(
                "{}: {} / {}",
                Label::Conflict.text(cx),
                action_label(a, cx),
                action_label(b, cx)
            ),
        }
    }
}
struct Draft {
    store: Option<UiPreferencesStore>,
    bindings: Overrides,
    notice: Option<Notice>,
}
impl Draft {
    fn new(store: Option<UiPreferencesStore>, active: &Overrides) -> Self {
        let bindings = store
            .as_ref()
            .map_or_else(|| active.clone(), |s| s.settings().shortcuts);
        let notice = store.is_none().then_some(Notice::Plain(Label::ReadFailed));
        Self {
            store,
            bindings,
            notice,
        }
    }
    fn replace_store(&mut self, store: Option<UiPreferencesStore>, active: &Overrides) {
        *self = Self::new(store, active);
        if self.store.is_some() {
            self.notice = Some(Notice::Plain(Label::Reloaded));
        }
    }
    fn update(&mut self, action: ActionId, chord: Option<Chord>) -> bool {
        if self.store.is_none() {
            return false;
        }
        let result = self.bindings.edit(action, chord, ROUTED);
        self.finish_edit(result)
    }
    fn reset(&mut self, action: ActionId) -> bool {
        if self.store.is_none() {
            return false;
        }
        let result = self.bindings.reset(action, ROUTED);
        self.finish_edit(result)
    }
    fn reset_all(&mut self) -> bool {
        if self.store.is_none() {
            return false;
        }
        let result = self.bindings.reset_supported(ROUTED);
        self.finish_edit(result)
    }
    fn finish_edit(&mut self, result: Result<(), BindingError>) -> bool {
        self.notice = Some(match result {
            Ok(()) => Notice::Plain(Label::Edited),
            Err(error) => Notice::Binding(error),
        });
        result.is_ok()
    }
    fn save(&mut self) -> Option<&UiPreferencesStore> {
        let store = self.store.as_mut()?;
        let mut settings = store.settings();
        settings.shortcuts = self.bindings.clone();
        if store.save(settings).is_err() {
            self.store = None;
            self.notice = Some(Notice::Plain(Label::SaveUnconfirmed));
            return None;
        }
        self.notice = Some(Notice::Plain(Label::Applied));
        self.store.as_ref()
    }
}
pub(crate) struct ShortcutDialog {
    owner: WindowId,
    id: DialogId,
    retired: Rc<Cell<bool>>,
    externally_closed: Rc<Cell<bool>>,
}
impl ShortcutDialog {
    /// Caller establishes exact workspace exclusion before opening, retains
    /// handle until close, and retires old unadmitted action tickets.
    pub(crate) fn open(window: &mut Window, cx: &mut App) -> Option<Self> {
        if !window.is_window_active() || window.has_active_dialog(cx) || cx.has_active_drag() {
            return None;
        }
        let owner = window.window_handle().window_id();
        let retired = Rc::new(Cell::new(false));
        let externally_closed = Rc::new(Cell::new(false));
        let runtime = shortcut_runtime::active(cx);
        let draft = Draft::new(UiPreferencesStore::open().ok(), &runtime.overrides);
        let initial_text = draft
            .bindings
            .effective(ActionId::QuickOpen)
            .map_or_else(String::new, Chord::canonical);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_text)
                .placeholder("Ctrl+Shift+J")
        });
        let child = cx.new(|cx| {
            let scope = cx.focus_handle();
            let changed = cx.subscribe(&input, |_: &mut Panel, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            let focus = cx.on_focus_out(&scope, window, |this: &mut Panel, _, _, cx| {
                this.retired.set(true);
                cx.notify();
            });
            let activation =
                cx.observe_window_activation(window, |this: &mut Panel, window, cx| {
                    if !window.is_window_active() {
                        this.retired.set(true);
                        cx.notify();
                    }
                });
            Panel {
                owner,
                scope,
                retired: retired.clone(),
                input,
                draft,
                selected: ActionId::QuickOpen,
                _lifecycle: [focus, activation, changed],
            }
        });
        let initial = Cell::new(true);
        let closed = externally_closed.clone();
        let on_retired = retired.clone();
        let id = window.open_dialog(cx, move |dialog, window, cx| {
            if initial.replace(false) {
                let scope = child.read(cx).scope.clone();
                scope.focus(window, cx);
            }
            let closed = closed.clone();
            let on_retired = on_retired.clone();
            dialog
                .title(toolbar_label(cx))
                .width(px(670.))
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .keyboard(false)
                .child(child.clone())
                .on_close(move |_, _, _| {
                    closed.set(true);
                    on_retired.set(true);
                })
        });
        Some(Self {
            owner,
            id,
            retired,
            externally_closed,
        })
    }
    pub(crate) fn should_close(&self, window: &Window) -> bool {
        self.retired.get()
            || self.externally_closed.get()
            || !window.is_window_active()
            || window.window_handle().window_id() != self.owner
    }
    pub(crate) fn close(self, window: &mut Window, cx: &mut App) {
        self.retired.set(true);
        if window.window_handle().window_id() == self.owner && !self.externally_closed.get() {
            window.close_dialog_by_id(self.id, cx);
        }
    }
}
struct Panel {
    owner: WindowId,
    scope: FocusHandle,
    retired: Rc<Cell<bool>>,
    input: Entity<InputState>,
    draft: Draft,
    selected: ActionId,
    _lifecycle: [Subscription; 3],
}
impl Panel {
    fn live(&self, window: &mut Window, cx: &mut App) -> bool {
        !self.retired.get()
            && window.window_handle().window_id() == self.owner
            && window.is_window_active()
            && window.has_active_dialog(cx)
            && !cx.has_active_drag()
            && self.scope.contains_focused(window, cx)
    }
    fn editable(&self, window: &mut Window, cx: &mut App) -> bool {
        self.live(window, cx) && self.draft.store.is_some() && !self.input.read(cx).is_composing()
    }
    fn canonical(&self) -> String {
        self.draft
            .bindings
            .effective(self.selected)
            .map_or_else(String::new, Chord::canonical)
    }
    fn unstaged(&self, cx: &App) -> bool {
        self.input.read(cx).value().as_ref() != self.canonical()
    }
    fn reset_field(&self, window: &mut Window, cx: &mut App) {
        let value = self.canonical();
        self.input
            .update(cx, |input, cx| input.set_value(value, window, cx));
    }
    fn stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable(window, cx) {
            return;
        }
        let result = Chord::parse(self.input.read(cx).value().as_ref());
        if match result {
            Ok(chord) => self.draft.update(self.selected, Some(chord)),
            Err(error) => {
                self.draft.notice = Some(Notice::Binding(error));
                false
            }
        } {
            self.reset_field(window, cx);
        }
        cx.notify();
    }
}
impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active = shortcut_runtime::active(cx);
        let readable = self.draft.store.is_some();
        let composing = self.input.read(cx).is_composing();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .track_focus(&self.scope)
            .child(div().text_xs().child(Label::Policy.text(cx)))
            .children(
                (!active.readable)
                    .then(|| div().text_xs().child(Label::StartupUnreadable.text(cx))),
            )
            .children(ACTIONS.into_iter().enumerate().map(|(i, id)| {
                let supported = ROUTED.contains(&id);
                let current = if supported {
                    chord_text(active.overrides.effective(id), cx)
                } else {
                    Label::Unavailable.text(cx).into()
                };
                let draft = chord_text(self.draft.bindings.effective(id), cx);
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new(("shortcut-action", i))
                            .small()
                            .selected(supported && self.selected == id)
                            .disabled(!supported || !readable || composing)
                            .label(action_label(id, cx))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if !this.editable(w, cx) || !ROUTED.contains(&id) {
                                    return;
                                }
                                if this.unstaged(cx) {
                                    this.draft.notice = Some(Notice::Plain(Label::StageOrReset));
                                } else {
                                    this.selected = id;
                                    this.reset_field(w, cx);
                                    this.draft.notice = None;
                                }
                                cx.notify();
                            })),
                    )
                    .child(div().text_xs().child(format!(
                        "{}: {} · {}: {}",
                        Label::Running.text(cx),
                        current,
                        Label::Draft.text(cx),
                        draft
                    )))
            }))
            .child(div().text_xs().child(format!(
                "{} · {}",
                action_label(self.selected, cx),
                Label::Input.text(cx)
            )))
            .child(Input::new(&self.input).small().disabled(!readable))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("shortcut-stage")
                            .small()
                            .label(Label::Stage.text(cx))
                            .disabled(!readable || composing)
                            .on_click(cx.listener(|this, _, w, cx| this.stage(w, cx))),
                    )
                    .child(
                        Button::new("shortcut-disable")
                            .small()
                            .label(Label::Disable.text(cx))
                            .disabled(!readable || composing)
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.editable(w, cx) {
                                    if this.draft.update(this.selected, None) {
                                        this.reset_field(w, cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("shortcut-reset")
                            .small()
                            .label(Label::Reset.text(cx))
                            .disabled(!readable || composing)
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.editable(w, cx) {
                                    if this.draft.reset(this.selected) {
                                        this.reset_field(w, cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("shortcut-reset-all")
                            .small()
                            .label(Label::ResetAll.text(cx))
                            .disabled(!readable || composing)
                            .on_click(cx.listener(|this, _, w, cx| {
                                if this.editable(w, cx) {
                                    if this.draft.reset_all() {
                                        this.reset_field(w, cx);
                                    }
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(
                self.draft
                    .notice
                    .map(|notice| div().text_xs().child(notice.text(cx))),
            )
            .child(
                Button::new("shortcut-apply")
                    .small()
                    .primary()
                    .label(Label::Apply.text(cx))
                    .disabled(!readable || composing)
                    .on_click(cx.listener(|this, _, w, cx| {
                        if !this.editable(w, cx) {
                            return;
                        }
                        if this.unstaged(cx) {
                            this.draft.notice = Some(Notice::Plain(Label::StageOrReset));
                            cx.notify();
                            return;
                        }
                        if let Some(store) = this.draft.save() {
                            shortcut_runtime::publish(Some(store), cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("shortcut-reload")
                    .small()
                    .label(Label::Reload.text(cx))
                    .disabled(composing)
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) && !this.input.read(cx).is_composing() {
                            this.draft.replace_store(
                                UiPreferencesStore::open().ok(),
                                &shortcut_runtime::active(cx).overrides,
                            );
                            this.reset_field(w, cx);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("shortcut-close")
                    .small()
                    .ghost()
                    .label(Label::Close.text(cx))
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.live(w, cx) {
                            this.retired.set(true);
                            cx.notify();
                        }
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::ui_preferences::LocalePreference;
    #[::core::prelude::v1::test]
    fn explicit_cas_preserves_locale_other_bindings_and_stale_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("ui-preferences.json");
        let open = || UiPreferencesStore::at(path.clone()).unwrap();
        let mut store = open();
        let mut settings = store.settings();
        settings.locale = LocalePreference::SimplifiedChinese;
        settings
            .shortcuts
            .edit(
                ActionId::OpenSettings,
                Some(Chord::parse("Ctrl+Shift+Y").unwrap()),
                &ACTIONS,
            )
            .unwrap();
        store.save(settings.clone()).unwrap();
        let mut draft = Draft::new(Some(open()), &Overrides::default());
        assert!(draft.update(ActionId::Find, None));
        assert!(draft.update(
            ActionId::OpenSettings,
            Some(Chord::parse("Ctrl+Shift+Y").unwrap())
        ));
        assert!(draft.save().is_some());
        assert_eq!(
            open().settings().locale,
            LocalePreference::SimplifiedChinese
        );
        assert_eq!(open().settings().shortcuts.effective(ActionId::Find), None);
        assert_eq!(
            open()
                .settings()
                .shortcuts
                .effective(ActionId::OpenSettings),
            settings.shortcuts.effective(ActionId::OpenSettings)
        );
        let mut stale = Draft::new(Some(open()), &Overrides::default());
        let mut writer = open();
        let mut changed = writer.settings();
        changed.locale = LocalePreference::English;
        writer.save(changed.clone()).unwrap();
        assert!(stale.reset(ActionId::Find));
        assert!(stale.save().is_none());
        assert_eq!(open().settings(), changed);
        stale.replace_store(Some(open()), &Overrides::default());
        assert!(stale.reset_all());
        assert!(stale.save().is_some());
        assert_eq!(open().settings().locale, LocalePreference::English);
        assert_eq!(
            open()
                .settings()
                .shortcuts
                .effective(ActionId::OpenSettings),
            Some(ActionId::OpenSettings.default_binding())
        );
    }
}
