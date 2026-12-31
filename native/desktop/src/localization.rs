//! Typed presentation-only localization. This initial catalog deliberately
//! covers language settings/window titles and connection organizers; legacy
//! feature text remains Chinese.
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
    AttemptProxyUsername => ("Proxy username for this attempt", "本次代理用户名"),
    AttemptProxyPassword => ("Proxy password for this attempt", "本次代理密码"),
    AttemptSshPassword => ("SSH login password for this attempt", "本次 SSH 登录密码"),
    AttemptKeyPassphrase => ("Local private-key passphrase for this attempt", "本次本地私钥口令"),
    InvalidOnceCredentials => ("Invalid one-time credentials; cleared. Proxy username and password must each be 1–255 bytes without control characters; HTTP username must not contain a colon; SSH credentials must be 1–4096 bytes.", "单次凭据无效，已清空。代理用户名和密码各 1–255 字节、无控制字符；HTTP 用户名不可含冒号；SSH 凭据 1–4096 字节。"),
    TestCancelledSentUnknown => ("Connection test cancelled; authentication requests already sent cannot be withdrawn.", "连接测试已取消；若认证请求已发送，无法撤回。"),
    ProfileChanged => ("Configuration changed; select again.", "配置已变化，请重新选择。"),
    PasswordInAddress => ("Passwords are not allowed in addresses. Enter a one-time password when connecting.", "地址中不允许密码。连接时使用一次性密码输入。"),
    TemporaryNotSaved => ("Temporary SSH connection not saved. Save it after connecting successfully.", "临时 SSH 连接未保存。可在连接成功后转存。"),
    TemporaryChanged => ("Temporary session changed; select again.", "临时会话已变化，请重新选择。"),
    TemporaryPromoted => ("Saved as a permanent connection without reconnecting or replacing the terminal.", "已保存为正式连接，未重新连接或更换终端。"),
    ProfileSavedNotBound => ("Configuration saved; current terminal not associated.", "配置已保存，当前终端未关联。"),
    JumpBeforePassword => ("Explicitly remove jump association before changing to password authentication.", "请先明确解除跳板关联，再改为密码认证。"),
    JumpBeforeProxy => ("Explicitly remove jump association before configuring a proxy.", "请先明确解除跳板关联，再配置代理。"),
    JumpChanged => ("Jump configuration changed or does not meet one-hop private-key restrictions; reselect.", "跳板配置已变化或不符合单跳私钥限制，请重新选择。"),
    JumpDetachedDraft => ("Jump association explicitly removed from the form; effective only after saving.", "已明确解除表单跳板关联；仅保存后才生效。"),
    JumpSaved => ("Jump configuration saved. Select its connection from the list and separately review parent and target.", "跳板配置已保存。请从列表选择该连接，再单独审核父节点和目标。"),
    ProfileSaved => ("Connection configuration saved.", "连接配置已保存。"),
    ProfileDeleted => ("Configuration deleted; already open terminals stay connected.", "配置已删除，已打开的终端保持连接。"),
    ChooseMigration => ("Choose migration JSON exported from a backed-up NexaTerm", "选择从已备份的 NexaTerm 导出的迁移 JSON"),
    MigrationReadFailed => ("Could not read migration file. Confirm it is supported migration JSON.", "无法读取迁移文件。请确认选择的是受支持的迁移 JSON。"),
    OriginalConnectionChanged => ("Original connection changed; select again.", "原连接已经变化，请重新选择。"),
    RecentLimitSaved => ("Recent connection display count saved.", "最近连接显示数量已保存。"),
    GroupChanged => ("Group changed; select again.", "分组已变化，请重新选择。"),
    ConnectionChanged => ("Connection changed; select again.", "连接已变化，请重新选择。"),
    GroupSaved => ("Group saved.", "分组已保存。"),
    GroupAssignmentUpdated => ("Connection group updated.", "连接所属分组已更新。"),
    GroupDeleted => ("Group deleted. Connections remain ungrouped and open sessions are unaffected.", "分组已删除，连接保留在未分组，已打开会话不受影响。"),
    FavoriteRemoved => ("Favorite removed.", "已取消收藏。"),
    FavoriteAdded => ("Favorite added.", "已收藏。"),
    DragUiChanged => ("The interface changed; drag again.", "界面已变化，请重新拖动。"),
    DragSourceChanged => ("Connection or group changed; drag again.", "连接或分组已变化，请重新拖动。"),
    DragGroupUnchanged => ("Group assignment unchanged.", "所属分组未变。"),
    DragGroupUpdated => ("Connection group updated (open sessions unaffected).", "连接所属分组已更新（已打开会话不受影响）。"),
    AddressPort => ("Address:port", "地址:端口"),
    Authenticated => ("SSH authentication passed (remote shell/SFTP not tested).", "SSH 认证通过（未测试远程 shell/SFTP）。"),
    Back => ("Back", "返回"),
    BatchConnect => ("Batch connect…", "批量连接…"),
    Cancel => ("Cancel", "取消"),
    CancelTest => ("Cancel test", "取消测试"),
    ChangedGroup => ("Changed group", "已变化的分组"),
    ChoosePair => ("Select configurations for panes A and B in order.", "依次选择窗格 A、B 的连接配置。"),
    ChooseQuad => ("Select configurations for top-left A, top-right B, bottom-left C and bottom-right D in order.", "依次选择左上 A、右上 B、左下 C、右下 D。"),
    ChooseSavedJump => ("Choose saved SSH jump host…", "选择已保存 SSH 跳板…"),
    ClearPasswordAddress => ("Password in address forbidden; clear", "禁止地址内密码，清除"),
    ClearResult => ("Clear result", "清除结果"),
    CloseJumpPicker => ("Close jump host picker", "关闭跳板选择"),
    ConfirmDelete => ("Confirm deletion", "确认删除"),
    ConfirmDeleteGroup => ("Confirm group deletion", "确认删除分组"),
    ConfirmImport => ("Confirm import", "确认导入"),
    Connect => ("Connect", "连接"),
    ConnectPair => ("Connect two panes", "连接双窗格"),
    ConnectQuad => ("Connect four panes", "连接四窗格"),
    ConnectWithoutSaving => ("Connect (do not save)", "连接（不保存）"),
    ConnectionName => ("Connection name", "连接名称"),
    ContinueTestOnce => ("Continue test (once)", "继续测试（单次）"),
    Dark => ("Dark", "深色"),
    Delete => ("Delete", "删除"),
    DeleteGroup => ("Delete group", "删除分组"),
    DetachJump => ("Explicitly remove jump association", "明确解除跳板关联"),
    Direct => ("Direct", "直连"),
    DiscoverUnverifiedPin => ("Discover unverified fingerprint", "获取未验证指纹"),
    DisplayCount => ("Display count", "显示数量"),
    Duplicate => ("Duplicate…", "复制…"),
    DuplicateNewProfile => ("Duplicate connection (new configuration)", "复制连接（新配置）"),
    Edit => ("Edit", "编辑"),
    EditGroup => ("Edit group", "编辑分组"),
    Favorite => ("Favorites", "收藏"),
    FollowSystemTheme => ("System", "跟随系统"),
    FreshProxyAndSsh => ("The previous connection ended. Re-enter both proxy and SSH credentials for this attempt, and verify the SSH fingerprint again.", "上次连接已结束；本次须重新输入代理及 SSH 两组凭据，并重新核对 SSH 指纹。"),
    Group => ("Group", "分组"),
    GroupColor => ("Color (#RRGGBB)", "颜色（#RRGGBB）"),
    GroupPicker => ("Group…", "分组…"),
    HandshakeFailed => ("SSH handshake failed.", "SSH 握手失败。"),
    HostSha256Pin => ("Host SHA256 fingerprint", "主机 SHA256 指纹"),
    ImportTrustedOnly => ("Only import trusted backups. Same-name connections are not overwritten or automatically logged in. Entries with jump hosts, proxies, passwords or unclear host keys are skipped.", "请仅导入可信备份。不会覆盖同名连接或自动登录；含跳板、代理、密码或不明确主机密钥的条目会跳过。"),
    ImportedDirectRoute => ("SSH connection route: direct (source declares no jump host or proxy)", "SSH 连接路由：直连（来源未声明跳板/代理）"),
    InitialFilesDirectory => ("Initial remote Files directory (optional)", "远程 Files 首开目录（可选）"),
    InputLoginPassword => ("Enter a one-time login password and explicitly continue.", "请输入一次性登录密码后明确继续。"),
    JumpEligibleOnly => ("Only saved direct private-key nodes are supported. Keys are not read here and must be unencrypted.", "只支持已保存直连私钥节点；不读取密钥，密钥须为无口令。"),
    KeepOriginal => ("Keep current", "保持原样"),
    Light => ("Light", "浅色"),
    LocalKeyPassphrase => ("Local private-key passphrase", "本地私钥口令"),
    MigrationJson => ("Migration JSON…", "迁移 JSON…"),
    MoveConnection => ("Move connection", "移动连接"),
    Name => ("Name", "名称"),
    New => ("New", "新建"),
    NewConnection => ("New connection", "新建连接"),
    NewGroup => ("New group", "新建分组"),
    NewGroupPicker => ("New group…", "新建分组…"),
    NewSubgroup => ("New subgroup", "新建子组"),
    NextPage => ("Next page", "下一页"),
    NoAuth => ("No authentication", "无认证"),
    NoEligibleSaved => ("No eligible saved connections.", "没有符合条件的保存连接。"),
    NoFavorites => ("No favorites", "暂无收藏"),
    NoMatchingConnections => ("No matching connections.", "没有符合搜索的连接。"),
    NoRecent => ("No recent connections", "暂无最近连接"),
    NoSavedConnections => ("No saved connections yet.", "还没有保存的连接。"),
    NoSavedYet => ("No saved connections yet.", "暂无保存的连接。"),
    OneTimePassword => ("One-time password", "单次密码"),
    OneTimeUserPassword => ("One-time username/password", "单次用户名/密码"),
    PairPanes => ("Two panes…", "双窗格…"),
    PassphraseRejected => ("Private-key passphrase incorrect; enter again.", "私钥口令错误，可重新输入。"),
    PassphraseRequired => ("The encrypted private key requires a passphrase for this attempt.", "加密私钥需要本次口令。"),
    PasswordRejected => ("Password rejected; a new one-time password may be entered.", "密码被拒绝，可重新输入一次性密码。"),
    PinVerified => ("Fingerprint matches (not logged in).", "指纹匹配（未登录）。"),
    PreviousPage => ("Previous page", "上一页"),
    PrivateKey => ("Private key", "私钥"),
    PrivateKeyPath => ("Private key file path", "私钥文件路径"),
    ProfileStoreUnreadable => ("Connection store unreadable.", "连接库无法读取。"),
    ProxyAddressPort => ("Proxy address:port (no proxy authentication)", "代理地址:端口（无代理认证）"),
    ProxyAuthMethod => ("Proxy authentication method", "代理认证方式"),
    ProxyCredentialPolicy => ("Save the authentication method, not username/password. Terminals, connection tests and standalone tunnels explicitly prompt for the current task. No direct fallback or downgrade.", "保存认证方式，不保存用户名/密码。普通终端、连接测试及独立隧道均按当前任务明确提示；不会直连或降级。"),
    ProxyInputBeforeTest => ("Network test has not started; enter proxy username and password for this attempt.", "尚未开始网络测试，请输入本次代理用户名及密码。"),
    ProxyNoAuthPolicy => ("Use the selected proxy without proxy authentication; failure will not attempt direct connection. SSH fingerprint and one-time authentication are still required.", "使用所选代理，无代理认证；失败不会尝试直连。SSH 指纹与单次认证仍必需。"),
    ProxyPassword => ("Proxy password", "代理密码"),
    ProxyPlaintextWarning => ("Proxy username/password is sent to the selected proxy over the HTTP Basic or SOCKS5 plaintext authentication path. The SSH fingerprint cannot verify proxy identity. Continue only if you trust the proxy and network.", "代理用户名/密码将通过 HTTP Basic 或 SOCKS5 明文认证链路发送给选定代理；SSH 指纹不能验证代理身份。仅在信任该代理及网络时继续。"),
    ProxyUsername => ("Proxy username", "代理用户名"),
    QuadPanes => ("Four panes…", "四窗格…"),
    QuickOpen => ("Quick open connection", "快速打开连接"),
    QuickSearchKeys => ("↑/↓ Select · Enter Open · Ctrl/Meta+number · Esc Cancel", "↑/↓ 选择 · Enter 打开 · Ctrl/Meta+数字 · Esc 取消"),
    QuickSearchNoPasswords => ("Passwords in addresses or encoded URIs are not allowed. Enter an address without a password.", "不允许地址内密码或编码 URI。请输入不含密码的地址。"),
    QuickSearchPlaceholder => ("Name, address, username, group or SSH address", "名称、地址、用户名、分组或 SSH 地址"),
    QuickSearchStale => ("Search results or original connection changed; select again.", "搜索结果或原连接已变化，请重新选择。"),
    ReadingMigration => ("Reading migration file…", "正在读取迁移文件…"),
    RecentConnections => ("Recent connections", "最近连接"),
    Save => ("Save", "保存"),
    SaveAndConnect => ("Save and connect", "保存并连接"),
    SaveAndNewConnection => ("Save and open new connection", "保存并新建连接"),
    SaveOnly => ("Save only", "仅保存"),
    SaveTemporary => ("Save current temporary connection…", "保存当前临时连接…"),
    SaveTemporaryExplanation => ("The target, authentication method, active terminal and Files stay unchanged. This only saves a new connection configuration.", "目标、认证方式、已打开终端及 Files 保持不变。仅新建保存配置。"),
    SaveTemporarySsh => ("Save current temporary SSH", "保存当前临时 SSH"),
    SearchConnections => ("Search connections", "搜索连接"),
    SshAuthMethod => ("SSH authentication method", "SSH 认证方式"),
    SshConnectionRoute => ("SSH connection route", "SSH 连接路由"),
    SshCredential => ("SSH credential", "SSH 凭据"),
    SshLoginPassword => ("SSH login password", "SSH 登录密码"),
    Target => ("Target", "目标"),
    TcpFailed => ("TCP connection failed.", "TCP 连接失败。"),
    TemporaryConnection => ("Temporary connection…", "临时连接…"),
    TemporarySsh => ("Temporary SSH", "临时 SSH"),
    TemporarySshUnsaved => ("Temporary SSH (not saved)", "临时 SSH（不保存）"),
    TestCancelled => ("Test cancelled.", "测试取消。"),
    TestIncomplete => ("Test incomplete.", "测试未完成。"),
    TestLogin => ("Test login", "测试登录"),
    TestSshConnection => ("SSH connection test (no terminal)", "SSH 连接测试（不打开终端）"),
    TestTimedOut => ("Test timed out; requests already sent cannot be withdrawn.", "测试超时；若请求已发送，无法撤回。"),
    TestWorkerUnavailable => ("Connection test worker unavailable.", "连接测试后台不可用。"),
    Testing => ("Testing…", "正在测试…"),
    TrustedPinAndAuth => ("Connection still requires a trusted host fingerprint and one-time authentication.", "连接仍然要求可信主机指纹及单次认证。"),
    TrustedPinKeyPolicy => ("Obtain the host fingerprint from a trusted source. Preview only saves the private-key path; the login shell still determines the initial terminal directory.", "从可信渠道取得主机指纹。预览仅保存私钥路径，终端仍由登录 shell 决定起始目录。"),
    TrustedPinPasswordPolicy => ("Obtain the host fingerprint from a trusted source. Only authentication method is saved; enter the password each time. Keyboard-interactive authentication or additional verification is not currently supported.", "从可信渠道取得主机指纹。仅保存认证方式；每次连接均需输入密码，当前不支持键盘交互或额外验证。"),
    Unfavorite => ("Remove favorite", "取消收藏"),
    Ungrouped => ("Ungrouped", "未分组"),
    UngroupedDrop => ("Ungrouped (drop here to remove from group)", "未分组（拖至此处移出分组）"),
    UngroupedRoot => ("Ungrouped (root)", "未分组（根目录）"),
    Unselected => ("Not selected", "未选择"),
    Username => ("Username", "用户名"),
    VaultBoundPolicy => ("This configuration references a native vault password. Ordinary connection/testing is disabled; connect only after review in the vault. Explicitly unbind before changing authentication or route.", "此配置关联原生凭据库密码；普通连接/测试已禁用，仅允许在凭据库中审核后连接。改变认证或路由前须明确解绑。"),
    VerifyEnteredPin => ("Check entered fingerprint", "核对已填指纹"),
    SingleJumpReview => ("SSH single jump (separate review required)", "SSH 单跳（需单独审核）"),
    OneTimeProxyAuth => ("one-time proxy authentication", "单次代理认证"),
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
    Partial => ("Initial localization: language settings, selected toolbar labels, connection organizer, quick search, window titles and component translations switch now. Other feature text may remain Chinese.", "初步本地化：语言面板、部分工具栏文字、连接管理、快速搜索、窗口标题及组件翻译即时切换，其他功能文字可能仍为中文。"),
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
pub(crate) enum ConnectionText<'a> {
    MigrationPreview {
        count: usize,
        skipped: usize,
        theme: &'a str,
    },
    LocalKeyPath {
        path: &'a str,
    },
    JumpSelected {
        label: &'a str,
        user: &'a str,
        address: &'a str,
        id: &'a str,
    },
    JumpUnresolved {
        id: &'a str,
    },
    DeleteGroups {
        groups: usize,
        members: usize,
    },
    ObservedPin {
        pin: &'a str,
    },
    PinMismatch {
        pin: &'a str,
    },
    ProxyReview {
        kind: &'a str,
        address: &'a str,
        auth: &'a str,
    },
}
impl ConnectionText<'_> {
    fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (
                Self::MigrationPreview {
                    count,
                    skipped,
                    theme,
                },
                Locale::English,
            ) => format!("Importable: {count}; skipped: {skipped}; appearance: {theme}."),
            (
                Self::MigrationPreview {
                    count,
                    skipped,
                    theme,
                },
                Locale::SimplifiedChinese,
            ) => format!("可导入 {count} 条；跳过 {skipped} 条；外观：{theme}。"),
            (Self::LocalKeyPath { path }, Locale::English) => {
                format!("Local private-key path: {path}")
            }
            (Self::LocalKeyPath { path }, Locale::SimplifiedChinese) => {
                format!("本地私钥路径：{path}")
            }
            (
                Self::JumpSelected {
                    label,
                    user,
                    address,
                    id,
                },
                Locale::English,
            ) => format!("Selected jump host: {label} · {user}@{address} ({id})"),
            (
                Self::JumpSelected {
                    label,
                    user,
                    address,
                    id,
                },
                Locale::SimplifiedChinese,
            ) => format!("已选跳板：{label} · {user}@{address}（{id}）"),
            (Self::JumpUnresolved { id }, Locale::English) => format!(
                "Jump host ID {id} is not reviewed; reselect or explicitly remove the association."
            ),
            (Self::JumpUnresolved { id }, Locale::SimplifiedChinese) => {
                format!("跳板 ID {id} 尚未核对，请重新选择或明确解除关联。")
            }
            (Self::DeleteGroups { groups, members }, Locale::English) => format!(
                "Delete {groups} groups; move {members} connections to Ungrouped. Connections and open sessions will not be deleted."
            ),
            (Self::DeleteGroups { groups, members }, Locale::SimplifiedChinese) => format!(
                "删除 {groups} 个分组，{members} 条连接移到未分组；连接及已打开会话不会删除。"
            ),
            (Self::ObservedPin { pin }, Locale::English) => format!(
                "Unverified: {pin}. This value comes from the current network and does not establish trust. Verify through a trusted source and enter manually."
            ),
            (Self::ObservedPin { pin }, Locale::SimplifiedChinese) => format!(
                "未验证：{pin}。此值来自当前网络，不代表可信主机。请通过可信渠道核对后手工填写。"
            ),
            (Self::PinMismatch { pin }, Locale::English) => format!(
                "Host fingerprint mismatch; authentication refused. Unverified server fingerprint: {pin}"
            ),
            (Self::PinMismatch { pin }, Locale::SimplifiedChinese) => {
                format!("主机指纹不匹配，已拒绝认证。未验证的服务器指纹：{pin}")
            }
            (
                Self::ProxyReview {
                    kind,
                    address,
                    auth,
                },
                Locale::English,
            ) => format!("Proxy {kind} {address}; authentication {auth}; no direct fallback"),
            (
                Self::ProxyReview {
                    kind,
                    address,
                    auth,
                },
                Locale::SimplifiedChinese,
            ) => format!("代理 {kind} {address}；认证 {auth}；无直连回退"),
        }
    }
}
pub(crate) fn connection_text(cx: &App, message: ConnectionText<'_>) -> String {
    message.text(active(cx).effective)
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
    fn connection_text_preserves_data_and_security_meaning() {
        let marker = "name:{id} / 雪";
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let selected = ConnectionText::JumpSelected {
                label: marker,
                user: "test",
                address: "example:22",
                id: "id",
            }
            .text(locale);
            assert!(selected.contains(marker));
            assert!(selected.contains("test@example:22"));
            let warning = ConnectionText::PinMismatch { pin: marker }.text(locale);
            assert!(warning.contains(marker));
            let deleted = ConnectionText::DeleteGroups {
                groups: 2,
                members: 7,
            }
            .text(locale);
            assert!(deleted.contains('2') && deleted.contains('7'));
        }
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
