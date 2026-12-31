//! Typed presentation-only localization. This initial catalog deliberately
//! covers language settings/window titles; legacy feature text remains Chinese.
use gpui_kit::*;
use session_core::profiles::ui_preferences::{Locale, LocalePreference, UiPreferencesStore};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LoadStatus {
    Saved,
    Default,
    Unavailable,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LanguageRuntime {
    pub preference: LocalePreference,
    pub effective: Locale,
    pub status: LoadStatus,
}
impl Global for LanguageRuntime {}

impl LanguageRuntime {
    fn resolve(store: Option<&UiPreferencesStore>, preferred: Option<&str>) -> Self {
        let preference = store.map_or(LocalePreference::System, |s| s.settings().locale);
        Self {
            preference,
            effective: preference.resolve(preferred),
            status: match store {
                None => LoadStatus::Unavailable,
                Some(s) if s.revision().is_some() => LoadStatus::Saved,
                Some(_) => LoadStatus::Default,
            },
        }
    }
}
fn system_preferred() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use session_core::profiles::ui_preferences::linux_preferred_language;
        let language = std::env::var("LANGUAGE").ok();
        let all = std::env::var("LC_ALL").ok();
        let messages = std::env::var("LC_MESSAGES").ok();
        let lang = std::env::var("LANG").ok();
        linux_preferred_language(
            language.as_deref(),
            all.as_deref(),
            messages.as_deref(),
            lang.as_deref(),
        )
        .map(str::to_owned)
        .or_else(sys_locale::get_locale)
    }
    #[cfg(not(target_os = "linux"))]
    sys_locale::get_locale()
}
fn publish(runtime: LanguageRuntime, cx: &mut App) {
    gpui_kit::component::set_locale(runtime.effective.tag());
    cx.set_global(runtime);
    cx.refresh_windows();
}
pub(crate) fn initialize(cx: &mut App) {
    let store = UiPreferencesStore::open().ok();
    publish(
        LanguageRuntime::resolve(store.as_ref(), system_preferred().as_deref()),
        cx,
    );
}
pub(crate) fn apply_saved(store: &UiPreferencesStore, window: &mut Window, cx: &mut App) {
    publish(
        LanguageRuntime::resolve(Some(store), system_preferred().as_deref()),
        cx,
    );
    window.set_window_title(tr(cx, UiMessage::WorkspaceTitle));
}
pub(crate) fn active(cx: &App) -> LanguageRuntime {
    cx.try_global::<LanguageRuntime>()
        .cloned()
        .unwrap_or_else(|| LanguageRuntime::resolve(None, None))
}

macro_rules! messages {
    ($($key:ident => ($en:literal, $zh:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum UiMessage { $($key),+ }
        impl UiMessage {
            pub(crate) const fn text(self, locale: Locale) -> &'static str {
                match (self, locale) {
                    $((Self::$key, Locale::English) => $en,
                      (Self::$key, Locale::SimplifiedChinese) => $zh,)+
                }
            }
            #[cfg(test)]
            const ALL: &'static [Self] = &[$(Self::$key),+];
        }
    };
}
messages! {
    WorkspaceTitle => ("NexaTerm Native · P6 Preview", "NexaTerm Native · P6 预览"),
    ErrorTitle => ("NexaTerm Native · Invalid arguments", "NexaTerm Native · 参数错误"),
    ReplayTitle => ("NexaTerm Native · P0 Read-only replay", "NexaTerm Native · P0 只读回放"),
    Language => ("Language", "语言"),
    Sessions => ("Sessions", "会话"),
    RemoteFiles => ("Remote files", "远程文件"),
    TerminalDisplay => ("Terminal display", "终端显示"),
    Vault => ("Credential vault", "凭据库"),
    Macro => ("Macro record/play", "宏录制/回放"),
    EmptyWorkspace => ("Save or open an SSH connection from the left pane.", "从左侧保存或打开 SSH 连接。"),
    ChooseLanguage => ("Choose application language", "选择界面语言"),
    System => ("Follow system / 跟随系统", "跟随系统 / Follow system"),
    English => ("English", "English"),
    Chinese => ("简体中文", "简体中文"),
    Running => ("Running preference", "当前设置"),
    Effective => ("Effective language", "实际语言"),
    Disk => ("Saved preference", "磁盘设置"),
    Default => ("No saved preferences (default)", "尚未保存设置（使用默认值）"),
    ReadFailed => ("Cannot read preferences; original file kept.", "设置无法读取，原文件已保留。"),
    Partial => ("Initial localization: the language panel, selected toolbar labels, window titles and component translations switch now. Other feature text may remain Chinese.", "初步本地化：语言面板、部分工具栏文字、窗口标题及组件翻译即时切换，其他功能文字可能仍为中文。"),
    SystemTiming => ("System language is read on startup and when Apply is confirmed. Running terminal sessions, shell locale and shortcuts are unchanged.", "启动及确认应用时读取系统语言。现有终端会话、Shell 语言及快捷键保持不变。"),
    Draft => ("Pending selection", "待应用选项"),
    Apply => ("Apply and save", "应用并保存"),
    Reload => ("Reload (discard draft)", "重新读取（放弃草稿）"),
    Close => ("Close (discard draft)", "关闭（放弃草稿）"),
    Applied => ("Language saved and applied.", "语言已保存并应用。"),
    SaveUnknown => ("Save not confirmed. The file may have changed or been saved without confirmed durability. Running language is unchanged; reload and review before applying.", "保存未确认。文件可能已变化或已写入但持久化未确认。当前语言不变，请重新读取并核对后再应用。"),
    Reloaded => ("Preferences reloaded. Review and apply explicitly.", "已重新读取设置。请核对并明确应用。"),
    Unavailable => ("Startup preferences unavailable; system default is running.", "启动时设置不可读取，当前使用系统默认值。"),
}
pub(crate) fn tr(cx: &App, message: UiMessage) -> &'static str {
    message.text(active(cx).effective)
}
pub(crate) fn preference_label(cx: &App, preference: LocalePreference) -> &'static str {
    tr(
        cx,
        match preference {
            LocalePreference::System => UiMessage::System,
            LocalePreference::English => UiMessage::English,
            LocalePreference::SimplifiedChinese => UiMessage::Chinese,
        },
    )
}
pub(crate) fn locale_label(cx: &App, locale: Locale) -> &'static str {
    tr(
        cx,
        match locale {
            Locale::English => UiMessage::English,
            Locale::SimplifiedChinese => UiMessage::Chinese,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[::core::prelude::v1::test]
    fn complete_initial_catalog_has_both_variants() {
        for message in UiMessage::ALL {
            assert!(!message.text(Locale::English).is_empty());
            assert!(!message.text(Locale::SimplifiedChinese).is_empty());
        }
        assert_ne!(
            UiMessage::Apply.text(Locale::English),
            UiMessage::Apply.text(Locale::SimplifiedChinese)
        );
    }
    #[::core::prelude::v1::test]
    fn preference_resolution_and_unreadable_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("ui-preferences.json");
        let mut store = UiPreferencesStore::at(path).unwrap();
        let default = LanguageRuntime::resolve(Some(&store), Some("zh-Hant"));
        assert_eq!(default.status, LoadStatus::Default);
        assert_eq!(default.effective, Locale::SimplifiedChinese);
        let mut settings = store.settings();
        settings.locale = LocalePreference::English;
        store.save(settings).unwrap();
        let saved = LanguageRuntime::resolve(Some(&store), Some("zh-Hant"));
        assert_eq!(saved.status, LoadStatus::Saved);
        assert_eq!(saved.effective, Locale::English);
        let unavailable = LanguageRuntime::resolve(None, Some("zh-Hant"));
        assert_eq!(unavailable.status, LoadStatus::Unavailable);
        assert_eq!(unavailable.effective, Locale::SimplifiedChinese);
    }
}
