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
    crate::shortcut_runtime::publish(store.as_ref(), cx);
    publish(
        LanguageRuntime::resolve(store.as_ref(), system_preferred().as_deref()),
        cx,
    );
}
pub(crate) fn apply_saved(store: &UiPreferencesStore, window: &mut Window, cx: &mut App) {
    crate::shortcut_runtime::publish(Some(store), cx);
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
    Preferences => ("Preferences", "设置"),
    PreferencesPolicy => ("Choose a settings category. Opening a category does not start connections, access credentials or apply changes.", "请选择设置分类。打开分类不会启动连接、访问凭据或应用修改。"),
    PreferencesLanguage => ("Application language, with explicit save.", "界面语言，明确保存后生效。"),
    PreferencesShortcuts => ("Configure actual keyboard routes without changing terminal input or restarting.", "配置实际快捷键路由，不改变终端输入或重启。"),
    PreferencesDisplay => ("Global terminal display defaults for next launch. Per-pane live appearance remains in the terminal context menu.", "下次启动使用的全局终端显示默认值。窗格实时外观仍在终端右键菜单。"),
    PreferencesClose => ("Close Preferences", "关闭设置"),
    PreferencesExpired => ("Settings selection expired or the category is unavailable. Reopen Preferences.", "设置选择已失效或分类不可用，请重新打开设置。"),
    ForwardActive => ("Active", "在途"),
    ForwardCompleted => ("Completed", "完成"),
    ForwardTasksReceipts => ("Tasks and receipts", "任务与回执"),
    ForwardNewAttemptFrom => ("New independent attempt (source)", "新建独立尝试（来源）"),
    MacroReplayStopped => ("Playback stopped", "回放停止"),
    MacroChannelNotExecution => ("Channel acceptance does not mean remote command execution succeeded.", "通道接受不代表远端命令执行成功。"),
    MacroDelay => ("Delay", "延迟"),
    MacroSendOnce => ("One send, append CR", "一次发送，追加 CR"),
    MacroWait => ("Wait", "等待"),
    DisplayGrid => ("grid", "网格"),
    DisplaySaved => ("Saved", "已保存"),
    DisplayPending => ("Pending save", "待保存"),
    HistoryEscaped => ("Original text (escaped)", "原文（转义）"),
    HistoryAdmitted => ("Actually queued", "实际入队"),
    HistoryRemoteUnknown => ("recipients (remote result unknown)", "个身份（远端结果未知）"),
    HistoryClearAll => ("Clear all", "清空全部"),
    ForwardConfigurationChanged => ("Connection configuration changed; select again", "连接配置已变化，请重新选择"),
    ForwardStartFailed => ("Forward start failed", "未能启动转发"),
    ForwardRulesReadFailed => ("Could not read saved rules; original file retained", "无法读取保存规则，保留原文件"),
    ForwardRuleUnavailable => ("Rule unusable", "规则无法使用"),
    ForwardRuleSaveUnconfirmed => ("Save unconfirmed; reload", "无法确认保存，请重新读取"),
    ForwardRuleDeleteUnconfirmed => ("Deletion unconfirmed; reload", "无法确认删除，请重新读取"),
    DisplayBar => ("Bar", "竖线"),
    DisplayBlock => ("Block", "方块"),
    DisplayCursorPolicy => ("Default cursor shape (static; remote control may still change or hide it)", "默认光标形状（静态；远端控制仍可改变形状或隐藏）"),
    DisplayDirtyClose => ("Unsaved display settings. Save or explicitly cancel before closing window.", "存在未保存的显示设置。请保存或明确取消后关闭窗口。"),
    DisplayDirtySuffix => (" · Unsaved changes", " · 有未保存修改"),
    DisplayDiscardClose => ("Close (discard unsaved changes)", "关闭（放弃未保存修改）"),
    DisplayDiskReadFailed => ("Disk settings: read failed", "磁盘设置：读取失败"),
    DisplayFontSize => ("Font size (px)", "字号（px）"),
    DisplayNative => ("Native preview default", "原生预览默认"),
    DisplayPolicy => ("This page changes global terminal display for next launch only. Current connections are not disconnected, rearranged or cleared. Font family remains Consolas/system fallback.", "本页仅修改下次启动的全局终端显示。不会断开、重排或清除当前连接。字体族保持现有 Consolas/系统 fallback。"),
    DisplayReload => ("Reload (keep existing draft)", "重新读取（保留已有草稿）"),
    DisplayReloadFailed => ("Read failed; original file and draft retained. Cannot save.", "读取失败，保留原文件和草稿；无法保存。"),
    DisplayReloadedDraft => ("Reloaded. Existing draft retained; review current disk settings before saving.", "已重新读取。已有草稿保留；保存前请核对当前磁盘设置。"),
    DisplayReset => ("Restore native defaults (not saved)", "恢复原生默认（尚未保存）"),
    DisplayResetNotice => ("Default draft restored; applies on next launch after saving.", "已恢复默认草稿；保存后下次启动生效。"),
    DisplaySave => ("Save (applies next launch)", "保存（下次启动生效）"),
    DisplaySaveUnconfirmed => ("Save not confirmed (settings may have changed); draft retained. Reload and review.", "无法确认保存（设置可能已经变化）；草稿保留，请重新读取并核对。"),
    DisplaySavedNextLaunch => ("Saved. New settings apply on next launch; current terminals are unchanged.", "已保存。新的设置将在下次启动生效；当前终端不变。"),
    DisplayScheme => ("Terminal color scheme", "终端配色"),
    DisplayTauri => ("NexaTerm Default (Tauri)", "NexaTerm Default（Tauri）"),
    DisplayTitle => ("Terminal display · applies next launch", "终端显示 · 下次启动生效"),
    DisplayUnderline => ("Underline", "下划线"),
    DisplayUnreadable => ("Local display settings unreadable or corrupt; original file retained. Repair before reloading.", "本地显示设置无法读取或损坏，保留原文件。请修复后重新读取。"),
    ForwardAcknowledgeUnknown => ("Acknowledge unconfirmed remote cancellation", "已知悉远端撤销未确认"),
    ForwardAttemptKeyPassphrase => ("Private-key passphrase for this attempt", "本次私钥口令"),
    ForwardAttemptSshPassword => ("SSH password for this attempt", "本次 SSH 密码"),
    ForwardCancelInput => ("Cancel input", "取消输入"),
    ForwardChooseValid => ("Select saved SSH and enter loopback address and valid remote port.", "请选择已保存 SSH，填写回环和有效远端端口。"),
    ForwardClearReceipt => ("Clear receipt", "清除回执"),
    ForwardClose => ("Close panel (forwarding continues)", "关闭面板（转发继续）"),
    ForwardConfirmSecret => ("Confirm these credentials and connect", "确认本次凭据并连接"),
    ForwardConfirmStart => ("Confirm independent forward start", "确认启动独立转发"),
    ForwardCredentialExpired => ("Credential source expired; review again.", "凭据来源失效，请重新审核。"),
    ForwardCredentialInvalid => ("Enter valid credentials for this attempt (proxy each 1–255 bytes; SSH 1–4096 bytes).", "请输入有效本次凭据（代理各1–255字节；SSH 1–4096字节）。"),
    ForwardDeleteRule => ("Delete rule", "删除规则"),
    ForwardDetachRule => ("Detach old rule (new rule)", "脱离旧规则（新规则）"),
    ForwardEnterProxy => ("Enter proxy credentials for this attempt", "输入本次代理凭据"),
    ForwardEnterSsh => ("Enter SSH credentials for this attempt", "输入本次 SSH 凭据"),
    ForwardLimits => ("Up to 8 active forwards and 32 receipts; stop tasks or clear settled receipts first.", "最多 8 个在途转发、32 条回执；先停止或清理结束的回执。"),
    ForwardListening => ("Listening", "监听"),
    ForwardLocal => ("Local static", "本地固定"),
    ForwardLocalPort => ("Local listener port", "本地监听端口"),
    ForwardLocalRules => ("Local saved rules", "本机保存规则"),
    ForwardLocalStopped => ("Local listener and forwarding task stopped.", "本地监听及转发任务已停止。"),
    ForwardLocalTargetIp => ("Local target loopback IP (127.0.0.1 or ::1)", "本机目标回环 IP（127.0.0.1 或 ::1）"),
    ForwardLocalTargetPort => ("Local target port", "本机目标端口"),
    ForwardLoopbackUnsupported => ("Rule loopback address is outside the current UI choices; no substitution made.", "此规则的回环地址超出当前界面可选范围，未替换为其他地址。"),
    ForwardOriginalRuleChanged => ("Original rule changed; reload before reviewing.", "原规则已变化，请重新读取后审核。"),
    ForwardPassphraseRejected => ("Passphrase rejected; original attempt ended.", "口令未通过；原尝试已结束。"),
    ForwardPassphraseRequired => ("One-time private-key passphrase required; original attempt ended.", "需要单次私钥口令；原尝试已结束。"),
    ForwardPasswordRejected => ("Password rejected; original attempt ended.", "密码未通过；原尝试已结束。"),
    ForwardPasswordRequired => ("Host fingerprint verified. One-time password required; rechecked before the new attempt.", "主机指纹已核对；需要单次密码，新尝试前重新核对。"),
    ForwardProxyPlaintext => ("HTTP Basic/SOCKS5 username and password are plaintext-equivalent credentials on the trusted proxy path; used only for this attempt, not saved.", "HTTP Basic/SOCKS5 用户名密码在可信代理链路上是明文等价凭据；仅用于本次，不保存。"),
    ForwardProxyRejected => ("Proxy authentication rejected; original attempt ended. Explicitly enter fresh one-time proxy credentials; no direct connection was attempted.", "代理认证被拒；原尝试已结束，可明确输入新的单次代理凭据；未尝试直连。"),
    ForwardProxyRequired => ("Proxy username and password required for this attempt. Original attempt ended; no proxy connection or direct fallback opened.", "需要本次代理用户名和密码；原尝试已结束，未打开代理连接或建立直连。"),
    ForwardRecheckPin => ("The source task verified the SSH host fingerprint. The new attempt will check it again. Re-enter required credentials.", "来源任务已核对 SSH 主机指纹；新尝试仍会重新核对。请重新输入所需凭据。"),
    ForwardReenterBoth => ("Re-enter proxy and SSH credentials", "重新输入代理及 SSH 凭据"),
    ForwardRemote => ("Remote reverse", "远端反向"),
    ForwardRemoteHost => ("Remote target host", "远端目标主机"),
    ForwardRemotePort => ("Remote port", "远端端口"),
    ForwardRemoteStopped => ("Reverse task stopped; if registered, remote cancellation was confirmed.", "反向任务已停止；若已注册，远端撤销已确认。"),
    ForwardRemoteTargetPort => ("Remote target port", "远端目标端口"),
    ForwardRequestedPort => ("Requested remote listener port", "请求远端监听端口"),
    ForwardReversePolicy => ("Reverse forwarding: remote processes may access the specified local service. Server ACK does not prove actual loopback binding scope; verify server settings such as GatewayPorts.", "反向：远端进程可访问本机指定服务。服务器 ACK 不证明实际回环绑定范围；请核对 GatewayPorts 等服务端配置。"),
    ForwardReview => ("Review forwarding rule", "审核转发规则"),
    ForwardReviewChanged => ("Original connection or rule changed; review again.", "原连接或规则已变化，请重新审核。"),
    ForwardRuleChanged => ("Rule changed; reload or detach it before reviewing.", "规则已变化，请重新读取或脱离后审核。"),
    ForwardRuleDeleted => ("Saved rule deleted; running tasks unaffected.", "已删除保存规则；已运行任务不受影响。"),
    ForwardRuleName => ("Local rule name", "本机规则名称"),
    ForwardRuleSaved => ("Local rule saved; no automatic start or changes to running tasks.", "已保存本机规则；没有自动启动或改变运行任务。"),
    ForwardRulesReloaded => ("Saved rules loaded; no automatic start.", "已读取保存规则；不会自动启动。"),
    ForwardSaveReviewed => ("Save reviewed rule as new", "另存审核后的规则"),
    ForwardSavedRuleSelected => ("Saved rule selected; review before starting.", "已选保存规则，请审核后启动。"),
    ForwardScopePolicy => ("Only request loopback addresses; remote terminal pane switches do not affect these tunnels. Each start requires review.", "仅请求回环地址，不受远程终端窗格切换影响。每次启动须审核。"),
    ForwardSearch => ("Search saved SSH connections", "搜索已保存 SSH"),
    ForwardServerAck => ("Server confirmed listener request", "服务器已确认监听请求"),
    ForwardSocksPolicy => ("Dynamic SOCKS5 requires no local authentication. Loopback only, but other local processes may use it.", "动态 SOCKS5 不要求本地认证；仅回环，但本机其它进程可以使用。"),
    ForwardStarting => ("Starting and checking fingerprint…", "正在启动并校验指纹…"),
    ForwardStop => ("Stop", "停止"),
    ForwardStopAll => ("Stop all SSH forwarding", "停止所有 SSH 转发"),
    ForwardStopChanged => ("Forward task list changed; review again before stopping.", "转发任务列表已变化，请重新核对后停止。"),
    ForwardStopWaitingLocal => ("Stop requested; awaiting local cleanup…", "停止已请求，等待本地收尾…"),
    ForwardStopWaitingRemote => ("Stop requested; awaiting remote cancellation confirmation…", "停止已请求，等待远端撤销确认…"),
    ForwardStopping => ("Stopping…", "正在停止…"),
    ForwardTitle => ("SSH tunnels · independent connection", "SSH 隧道 · 独立连接"),
    ForwardUpdateSelected => ("Confirm update to selected rule", "确认更新所选规则"),
    HistoryBack => ("Return to records", "返回记录"),
    HistoryChanged => ("History changed or unreadable; reload.", "历史已变化或不可读，请重新读取。"),
    HistoryConfirmDelete => ("Confirm local history deletion", "确认删除本地历史"),
    HistoryDeleteIncomplete => ("Deletion incomplete; data not overwritten automatically. Reload.", "删除未完成，数据未自动覆盖；请重新读取。"),
    HistoryDeleted => ("Reviewed local history records deleted.", "已删除所审核的本地历史记录。"),
    HistoryDeletedReloadFailed => ("Deletion complete, but reload failed.", "删除完成，但重新读取失败。"),
    HistoryEmpty => ("No explicitly saved admission history yet.", "还没有主动保存的入队历史。"),
    HistoryLibrary => ("Command library", "命令库"),
    HistoryPolicy => ("Independent local plaintext records. Written only when explicitly selected and actually queued. Represents admission, not remote execution. Never resent. Up to 200 recent entries shown; clear all covers all records.", "独立的本地明文记录。仅明确选择保存且实际入队时写入；仅代表入队，不代表远端执行。不会重发。最近最多显示200条，完整清空覆盖全部记录。"),
    HistoryReadFailed => ("History read failed; original file retained, no automatic repair.", "历史读取失败；原文件保留，绝不自动修复。"),
    HistoryRecordChanged => ("Record changed; select again.", "记录已变化，请重新选择。"),
    HistoryReload => ("Reload history", "重新读取历史"),
    HistoryReveal => ("View plaintext…", "查看明文…"),
    MacroAck => ("Acknowledge old receipt/write uncertainty (no retry)", "知悉旧回执/写入不确定（不重试）"),
    MacroAppend => ("Add manual step (do not send)", "添加手工步骤（不发送）"),
    MacroAuthored => ("Manual/edited · does not mean sent", "手工/已编辑 · 不代表已发送"),
    MacroChannelAccepted => ("SSH channel accepted these bytes (remote execution not confirmed).", "SSH 通道接受本次字节（未确认远端执行）。"),
    MacroClear => ("Clear in-memory plan", "清空内存计划"),
    MacroClose => ("Close and discard in-memory plan", "关闭并丢弃内存计划"),
    MacroCommand => ("Single-line ordinary command (no secrets)", "单行普通命令（不输入秘密）"),
    MacroCommandInvalid => ("Invalid command; not sent.", "命令无效，未发送。"),
    MacroConfirm => ("Confirm this reviewed action (single pane)", "确认执行此审核（单窗格）"),
    MacroDelayField => ("Step delay ms (0–60000)", "步骤延迟 ms（0–60000）"),
    MacroEditRejected => ("Edit rejected (step/plan limits or state changed); not sent.", "编辑被拒绝（步骤、计划总限制或状态变化），未发送。"),
    MacroEdited => ("In-memory plan edited; nothing sent. Playback requires new review.", "已编辑内存计划；此操作不发送命令，回放必须重新审核。"),
    MacroInputChanged => ("Input changed; subsequent dispatch stopped.", "输入变化，停止后续派发。"),
    MacroInputLimit => ("Input exceeded limit and was cleared; no new command dispatched.", "输入超过限制，已清除；未派发新命令。"),
    MacroInvalidCommand => ("Command does not meet single-line/length/privacy rules; not sent, recording stopped.", "命令不符合单行/长度/隐私规则；未发送，已停止录制。"),
    MacroInvalidStep => ("Invalid step (single-line ordinary command, delay 0–60000 ms); not added or sent.", "步骤无效（单行普通命令、延迟 0–60000 ms），未加入或发送。"),
    MacroManualPolicy => ("Manual plans can be created directly. Recording and manual editing are mutually exclusive. Adding/editing sends nothing.", "可以直接创建手工计划；录制与手工编辑互斥，新增/编辑均不发送。"),
    MacroNotAdmitted => ("This attempt did not enter channel write; stopped.", "此次未进入通道写入；已停止。"),
    MacroNotEntered => ("This attempt did not enter write; stopped.", "本次未进入写入，已停止。"),
    MacroPlaybackStarted => ("Playback started; next step is dispatched only after exact receipt and delay.", "回放已开始；只在确切回执及延迟之后派发下一步。"),
    MacroPolicy => ("Use only in an authenticated ordinary command shell. Verify that it is not a password or interactive input prompt. Do not enter secrets; privacy matching is heuristic only. Terminal keys, output and authentication are not captured. Remote execution is not guaranteed. Stops immediately on focus loss.", "仅用于已登录的普通命令 shell。请确认当前不是密码/交互输入提示。不要输入秘密；隐私匹配仅是启发式。不会捕获终端键盘、输出或认证，不保证远端执行。失焦立即停止。"),
    MacroReceiptMismatch => ("Receipt identity mismatch; bytes may have been written. Stopped, no retry.", "回执身份不符，可能已写入；已停止，不重试。"),
    MacroRecordBoundary => ("Recording boundary rejected this command (length, privacy, step or interval limits); not sent.", "录制边界拒绝该命令（长度、隐私、步数或间隔），未发送。"),
    MacroRecordTicketExpired => ("Recording ticket expired; old channel-accepted write not recorded.", "记录票据已失效；通道接受的旧写入不录入。"),
    MacroRecorded => ("Recorded · channel accepted", "录制 · 通道已接受"),
    MacroRecordingStarted => ("Recording started; only commands explicitly sent here and accepted by channel are recorded.", "录制已开始；仅记录此处明确发送并获通道接受的命令。"),
    MacroRemoveStep => ("Delete this step", "删除本步"),
    MacroReplaceDelay => ("Replace only this step's delay", "仅替换本步延迟"),
    MacroReplaceStep => ("Replace this step with input above", "用上方输入替换本步"),
    MacroReplayTicketExpired => ("Playback ticket expired; stopped.", "回放票据已失效；已停止。"),
    MacroRetiredAccepted => ("Old write accepted by channel after stop; not recorded, playback does not continue.", "停止后的旧写入已获通道接受；不录入、不继续回放。"),
    MacroReviewPlayback => ("Review entire playback plan", "审核整个回放计划"),
    MacroReviewSend => ("Review one send (append CR)", "审核一次发送（追加 CR）"),
    MacroScopeChanged => ("Focus or connection scope changed; stopped, no automatic resume.", "焦点或连接范围变化，已停止；不会自动恢复。"),
    MacroStart => ("Start recording", "开始录制"),
    MacroStepNotEntered => ("This step did not enter write; playback stopped, no retry.", "本步未进入写入；停止回放，不重试。"),
    MacroStop => ("Stop recording/playback", "停止录制/回放"),
    MacroStoppedWait => ("Stopped; in-flight write may already have occurred; waiting for receipt.", "已停止；在途写入可能已经发生，等待回执。"),
    MacroTitle => ("Macro · single pane · in memory only", "宏 · 单窗格 · 仅内存"),
    MacroWaitingReceipt => ("Waiting for actual SSH channel write receipt…", "等待真实 SSH 通道写入回执…"),
    MacroWriteUnknown => ("Write unconfirmed; some or all bytes may have been written. Stopped, no retry.", "写入未确认，可能已写入部分或全部字节；已停止，不重试。"),
    CommandGroupRecords => ("records", "条"),
    DockerNetworks => ("Networks", "网络"),
    DockerImageField => ("Image", "镜像"),
    OpsTask => ("Task", "任务"),
    OpsReceipt => ("Receipt", "回执"),
    OpsLocalObserved => ("Locally observed", "本机观察"),
    OpsStderrPlain => ("stderr (plain text)", "stderr（纯文本）"),
    OpsPort => ("port", "端口"),
    OpsQuery => ("Query", "查询"),
    OpsPage => ("Page", "页"),
    OpsTotal => ("Total", "总"),
    OpsManaged => ("Managed", "托管"),
    OpsSchedule => ("Schedule", "计划"),
    OpsUpdatedDeclared => ("Declared update time", "声明更新时间"),
    OpsCommandDeclaredPlain => ("Declared command (plain text)", "声明命令（纯文本）"),
    OpsActualLinePlain => ("Actual line (plain text)", "实际行（纯文本）"),
    OpsFixedSocket => ("Fixed local socket", "固定本地 socket"),
    OpsRead => ("Read", "读取"),
    MonitorMount => ("Mount", "挂载"),
    MonitorDevice => ("Device", "设备"),
    MonitorUtilization => ("Utilization", "利用率"),
    MonitorGpuMemory => ("GPU memory", "显存"),
    MonitorTemperature => ("Temperature", "温度"),
    MonitorPower => ("Power", "功耗"),
    MonitorAvailable => ("Available", "可用"),
    MonitorRead => ("Read", "读"),
    MonitorWrite => ("Write", "写"),
    MonitorBusyRate => ("Busy", "繁忙"),
    MonitorRx => ("Receive", "收"),
    MonitorTx => ("Send", "发"),
    CommandNewGroup => ("New group name", "新组名"),
    CommandSnippet => ("Snippet", "片段"),
    CommandBytes => ("bytes", "字节"),
    CommandCopyExact => ("Copy exact text (escaped below)", "复制原样文本（以下转义显示）"),
    CommandSendOnceWarning => ("These are actual raw terminal bytes. Even without an appended CR, a remote program may process them immediately. Queued does not mean execution succeeded.", "注意：这是实际终端原始字节，即使不追加CR，远端程序也可能立即处理；入队不代表执行成功。"),
    CommandTargetFrozen => ("Send target is fixed (reopen after switching or reconnecting)", "已固定发送目标（切换/重连后须重新打开）"),
    CommandActualSendOnce => ("Explicitly send once to", "明确发送一次到"),
    CommandEscapedText => ("Text (escaped)", "文本（转义显示）"),
    CommandAppendOneCr => ("Append one CR", "末尾追加一个 CR"),
    CommandAll => ("All", "全部"),
    CommandAppendCr => ("Append CR", "末尾追加 CR"),
    CommandClose => ("Close command library", "关闭命令库"),
    CommandCloseDraft => ("Save or explicitly discard the draft before closing the command library and window.", "请先保存或明确放弃草稿，再关闭命令库和窗口。"),
    CommandConfirmCopy => ("Confirm copy", "确认复制"),
    CommandConfirmDiscard => ("Confirm discard of entire draft", "确认放弃整份草稿"),
    CommandConfirmGroupRename => ("Confirm rename of entire group", "确认重命名整组"),
    CommandConfirmSend => ("Confirm queue once to this pane only", "确认仅向该窗格入队一次"),
    CommandConflict => ("Original record changed; draft cannot overwrite it. Keep the text or explicitly save as a new snippet.", "原记录已变更；草稿不能覆盖。请保留文本，或明确另存为新片段。"),
    CommandCopyText => ("Copy text…", "复制文本…"),
    CommandDeleteGroup => ("Delete entire group…", "删除整组…"),
    CommandDescription => ("Description", "说明"),
    CommandDiscard => ("Discard draft…", "放弃草稿…"),
    CommandFavoritesOnly => ("Favorites only", "仅收藏"),
    CommandGroupField => ("Group (empty means ungrouped)", "分组（空为未分组）"),
    CommandHiddenDraft => ("Command library hidden; draft remains. Reopen from toolbar.", "命令库已隐藏，草稿仍保留；请从工具栏重新打开。"),
    CommandHistory => ("Local send history", "本地发送历史"),
    CommandHistoryWarning => ("Not recorded by default. Plaintext history stores the command and actual queued recipient identity. Do not save passwords or tokens.", "默认不记录；选择明文历史将保存命令和实际入队身份。不要保存密码或令牌。"),
    CommandLibraryPolicy => ("Save only actively entered regular text (local plaintext JSON); do not save passwords. Copy, or explicitly review and send once to the fixed SSH pane. No automatic execution, broadcasting or terminal history collection.", "仅保存主动录入的普通文本（本地明文 JSON）；不要保存口令。复制或明确审核后仅向固定 SSH 窗格发送一次；不会自动执行、广播或采集终端历史。"),
    CommandLibraryTitle => ("Command library · local snippets", "命令库 · 本地片段"),
    CommandNewDraft => ("Convert to new snippet draft", "转换为新片段草稿"),
    CommandNewGroupName => ("New group name", "组的新名称"),
    CommandNewSnippet => ("New snippet", "新建片段"),
    CommandNoCr => ("Do not append CR", "不追加 CR"),
    CommandOperationIncomplete => ("Operation incomplete; reload and review again.", "操作未完成；请重新读取后再审核。"),
    CommandOperationSuccess => ("Operation succeeded.", "操作成功。"),
    CommandCopyRequested => ("Copy requested; verify pasted text, and confirm copy again if unchanged. No command is executed.", "已请求复制；请先核对粘贴内容，未更新时重新确认复制。不执行命令。"),
    CommandReadFailed => ("Read failed; original file preserved. Repair before reloading.", "读取失败，原文件已保留。请修复后重新读取。"),
    CommandRecordHistory => ("Confirm queue and save local plaintext history", "确认入队并保存本地明文历史"),
    CommandReload => ("Reload", "重新读取"),
    CommandReloadFailed => ("Reload failed; original file and draft retained.", "重新读取失败；原文件和草稿仍保留。"),
    CommandReloaded => ("Reloaded; draft remains.", "已重新读取；草稿仍保留。"),
    CommandRenameGroup => ("Rename group…", "重命名组…"),
    CommandReturnLibrary => ("Return to command library", "返回命令库"),
    CommandSaveFailed => ("Save failed; draft retained. Check content, capacity or reload external changes.", "保存失败；草稿保留。请检查内容、容量或重新读取外部修改。"),
    CommandSaved => ("Saved.", "已保存。"),
    CommandSearch => ("Search names, commands, descriptions, groups and tags", "搜索名称、命令、说明、分组、标签"),
    CommandSendEnter => ("Send and Enter…", "发送并回车…"),
    CommandSendText => ("Send text…", "发送文本…"),
    CommandSingleLineOnly => ("Only single-line UTF-8 commands without control characters, up to 4096 bytes, can be sent. This snippet can only be copied.", "只允许不含控制字符的单行 UTF-8 命令，最多4096字节；此片段只能复制。"),
    CommandSnippetChanged => ("Original snippet changed; not queued. Reload before review.", "原片段已变化，未入队。请重新读取后审核。"),
    CommandTags => ("Tags, one per line", "标签，每行一个"),
    CommandTargetChanged => ("Send target changed; not queued.", "发送目标已变化，未入队。"),
    CommandText => ("Command text", "命令文本"),
    CommandUsageFailed => ("Queued; usage count save failed. Never resend.", "已入队；使用次数保存失败，绝不重发。"),
    CommandUsageUpdated => ("Usage count updated.", "使用次数已更新。"),
    DockerConfirm => ("Confirm one read", "确认读取一次"),
    DockerContainers => ("Containers", "容器"),
    DockerCreated => ("Created", "创建"),
    DockerCreatedTime => ("Created time", "创建时间"),
    DockerDetails => ("Details", "详情"),
    DockerDriver => ("Driver", "驱动"),
    DockerEmpty => ("Exit 0 · complete empty inventory (0 rows)", "Exit 0 · 完整空清单（0 条）"),
    DockerHistory => ("Docker · read-only history", "Docker · 只读历史"),
    DockerImages => ("Images", "镜像"),
    DockerMismatch => ("Receipt source mismatch; no inventory adopted.", "回执来源不一致；不采用任何清单。"),
    DockerNoOwner => ("No reviewable SSH pane; jump routes are not connected to this inventory tool. View original task receipts only.", "当前无可审核 SSH 窗格；跳板路线尚未接入本库存工具。只查看原任务回执。"),
    DockerOutputLimit => ("(total output limit exceeded; partial output not used as inventory)", "（超过总输出上限，部分输出未作为库存）"),
    DockerPolicy => ("Read-only remote Linux rootful unix:///var/run/docker.sock; rootless, no permission, no Docker and jump routes are unsupported. No privilege escalation or retry. No container commands, labels or logs read; no operation buttons.", "只读远程 Linux rootful unix:///var/run/docker.sock；rootless/无权限/无 Docker/跳板路线不支持，不提权、不重试。不读取容器命令、labels、日志，不提供操作按钮。"),
    DockerPortsText => ("Ports (plain text)", "端口（纯文本）"),
    DockerReceipt => ("Original task receipt received; see inventory history below.", "已收到原任务回执，见下方库存历史。"),
    DockerRecent => ("Recent inventory receipts (original tasks and connections; not live status)", "最近库存回执（保留原任务及连接，不是实时状态）"),
    DockerRejected => ("Dedicated exec request rejected; inventory not obtained.", "独立 exec 请求被拒绝；未取得库存。"),
    DockerRepo => ("Repository", "仓库"),
    DockerReview => ("Review one read-only inventory", "审核一次只读清单"),
    DockerScope => ("Scope", "范围"),
    DockerSize => ("Size", "大小"),
    DockerSubmitted => ("One read-only inventory submitted; awaiting an actual complete receipt.", "已提交一次只读库存，等待实际完整回执。"),
    DockerTag => ("Image tag", "镜像 Tag"),
    DockerTitle => ("Docker · read-only inventory", "Docker · 只读库存"),
    DockerTypeMismatch => ("Inventory type mismatch; no inventory adopted.", "清单类型不一致；不采用任何清单。"),
    MonitorAddressUnknown => ("Address unknown", "地址未知"),
    MonitorAuto => ("Automatic sampling (3 sec)", "自动采样（3秒）"),
    MonitorBaseFrequency => ("Base frequency", "基础频率"),
    MonitorBasic => ("Basic metrics", "基础指标"),
    MonitorBasicSelected => ("✓ Basic metrics", "✓ 基础指标"),
    MonitorBusy => ("Dedicated command channel busy or still closing.", "独立命令通道繁忙或仍待关闭。"),
    MonitorCancelRead => ("Cancel read", "取消读取"),
    MonitorChanged => ("Current connection changed; not read.", "当前连接已变化，未读取。"),
    MonitorClose => ("Close monitor", "关闭监控"),
    MonitorCpuModel => ("CPU model", "CPU 型号"),
    MonitorCpuUtilization => ("CPU utilization", "CPU 利用率"),
    MonitorCurrentFrequency => ("Current frequency", "当前频率"),
    MonitorDefaultRoute => ("Default route interface", "默认路由接口"),
    MonitorDetailed => ("Detailed metrics", "详细指标"),
    MonitorDetailedSelected => ("✓ Detailed metrics", "✓ 详细指标"),
    MonitorDisk => ("Disk", "磁盘"),
    MonitorEnvironmentChanged => ("Operation context changed; automatic sampling stopped.", "操作环境已变化，自动采样已停止。"),
    MonitorFailurePrevious => ("Collection unsuccessful; previous sample retained. Automatic sampling stopped.", "本次采集未成功，保留上一份样本；自动采样已停止。"),
    MonitorFailureUnsupported => ("Collection unsuccessful or target does not support this Linux metric. Automatic sampling stopped.", "采集未成功或目标不支持此 Linux 指标。自动采样已停止。"),
    MonitorHighestSensor => ("Highest system sensor temperature", "系统最高传感器温度"),
    MonitorHostname => ("Hostname", "主机名"),
    MonitorIdentified => ("Detected", "已识别"),
    MonitorKernel => ("Kernel", "内核"),
    MonitorLoad => ("Load", "负载"),
    MonitorLogicalCpu => ("Logical CPUs", "逻辑 CPU"),
    MonitorMaxFrequency => ("Max frequency", "最大频率"),
    MonitorMemoryAvailable => ("Available memory", "可用内存"),
    MonitorMemoryTotal => ("Total memory", "总内存"),
    MonitorMemoryUsed => ("Used memory", "已用内存"),
    MonitorNetwork => ("Network", "网络"),
    MonitorNoDataUnsupported => ("No data or unsupported", "无数据或不支持"),
    MonitorNotIdentified => ("Not detected/unknown", "未识别/未知"),
    MonitorPhysicalCores => ("Physical cores", "物理核"),
    MonitorProcess => ("Process", "进程"),
    MonitorReadSuccess => ("Read-only metrics received from the current connection.", "已读取当前连接的只读指标。"),
    MonitorReading => ("Reading read-only metrics…", "读取只读指标…"),
    MonitorRefresh => ("Refresh read-only metrics", "刷新只读指标"),
    MonitorRevoking => ("Cancelling this read…", "正在撤销本次读取…"),
    MonitorSamplingEnabled => ("Enabled read-only sampling every 3 seconds (one at a time).", "已启用 3 秒间隔只读采样（一次仅一条）。"),
    MonitorSamplingStopped => ("Automatic sampling stopped; submitted read can still be cancelled.", "已停止自动采样；当前已提交读取仍可取消。"),
    MonitorScopeChanged => ("Collection scope changed; refresh.", "采集范围已改变，请刷新。"),
    MonitorSockets => ("Sockets", "插槽"),
    MonitorStopAuto => ("Stop automatic sampling", "停止自动采样"),
    MonitorSwap => ("Swap", "交换区"),
    MonitorSystem => ("System", "系统"),
    MonitorTargetUnsupported => ("No data or unsupported target", "无数据或目标不支持"),
    MonitorTitle => ("Host monitor · read-only", "主机监控 · 只读"),
    MonitorTwoSamples => ("Two samples needed", "需两次采样"),
    MonitorUnknownVirtual => ("Unknown/virtualized", "未知/虚拟化"),
    MonitorUptime => ("Uptime", "运行时间"),
    MonitorVirtualization => ("Virtualization", "虚拟化"),
    OpsBusyNoRetry => ("Dedicated exec channel busy or closure unconfirmed; not queued, not retried.", "独立 exec 通道繁忙或未确认关闭；未排队、不重试。"),
    OpsCancelTask => ("Cancel this task", "取消该任务"),
    OpsCloseDiagnostic => ("Close panel (cancel owned in-flight tasks)", "关闭面板（取消所属在途任务）"),
    OpsCloseHistory => ("Close history", "关闭历史"),
    OpsCloseReceipt => ("Close receipts", "关闭回执"),
    OpsCloseTasks => ("Close (cancel owned in-flight tasks)", "关闭（取消所属在途任务）"),
    OpsConnectionInvalid => ("Connection or generation invalid; not reconnected or retried.", "连接或代次失效；未重连、未重试。"),
    OpsDiagnosticBusy => ("Dedicated exec channel busy or closure unconfirmed. Not queued or retried.", "独立 exec 通道繁忙或尚未确认关闭。未排队、未重试。"),
    OpsDiagnosticConfirm => ("Confirm one execution", "确认执行一次"),
    OpsDiagnosticHistory => ("Network diagnostics · historical receipts", "网络诊断 · 历史回执"),
    OpsDiagnosticInvalid => ("Connection unavailable or generation changed. No automatic reconnect or retry.", "连接不可用或代次已变。未自动重连、未重试。"),
    OpsDiagnosticNoOwner => ("No connected SSH pane available for review; view only original task receipts.", "当前没有可审核的已连接 SSH 窗格；仅查看原任务回执。"),
    OpsDiagnosticPolicy => ("Run only on this authenticated SSH connection. Fixed single-target Linux tools; 6-second tool timeout, 10-second channel deadline. No scan, reconnect or retry.", "仅在该已认证 SSH 连接执行。固定单目标 Linux 工具；6 秒工具超时，10 秒通道期限；不扫描、重连或重试。"),
    OpsDiagnosticReceipt => ("Task receipt received; see details below.", "已收到所属任务回执，见下方详情。"),
    OpsDiagnosticRecent => ("Recent receipts (original task and connection; exit code does not prove reachability)", "最近回执（按原任务及连接标记；退出码不代表可达）"),
    OpsDiagnosticReview => ("Review this diagnostic", "审核本次诊断"),
    OpsDiagnosticSubmitted => ("One fixed read-only diagnostic submitted; waiting for the actual receipt.", "已提交一次固定只读诊断，等待实际回执。"),
    OpsDiagnosticTitle => ("Network diagnostics · current SSH", "网络诊断 · 当前 SSH"),
    OpsExecRejected => ("Remote exec request rejected.", "远端拒绝 exec 请求。"),
    OpsInvalidTarget => ("Invalid target/port or changed connection configuration. Review the current connection again.", "目标或端口无效，或连接配置已修改。请重新核对当前连接。"),
    OpsReturnEdit => ("Return to edit (cancel review)", "返回编辑（取消审核）"),
    OpsReturnSelect => ("Return to selection (cancel review)", "返回选择（取消审核）"),
    OpsReviewExpired => ("Original review expired; review again.", "原审核已失效，请重新审核。"),
    OpsRevoking => ("Cancelling…", "正在撤销…"),
    OpsSavedChanged => ("Original saved connection changed; not reviewed. Review the connection again.", "原保存连接已修改，未审核；请重新核对连接。"),
    OpsSingleHost => ("Single hostname / IP", "单个主机名 / IP"),
    OpsSourceMismatch => ("Receipt source mismatch; result cannot be adopted.", "回执来源不一致；结果不可采用。"),
    OpsStaleReview => ("Original review expired; not submitted.", "原审核失效；未提交。"),
    OpsStatus => ("Status", "状态"),
    OpsTcpPort => ("TCP port", "TCP 端口"),
    OpsTraceRoute => ("Traceroute", "路由追踪"),
    ScheduledCancelQuery => ("Cancel this query", "取消该查询"),
    ScheduledCancelReview => ("Cancel review", "取消审核"),
    ScheduledClose => ("Close (cancel owned in-flight queries)", "关闭（取消所属在途查询）"),
    ScheduledConfirm => ("Confirm one query", "确认查询一次"),
    ScheduledDeclaredDisabled => ("Declared disabled (actual stopping not verified)", "声明禁用（未验证实际停用）"),
    ScheduledDeclaredEnabled => ("Declared enabled (actual execution not verified)", "声明启用（未验证实际运行）"),
    ScheduledEmpty => ("Exit 0 · complete empty crontab (0 lines)", "Exit 0 · 完整空 crontab（0 行）"),
    ScheduledHideCommand => ("Hide command text", "隐藏命令文本"),
    ScheduledHistory => ("Scheduled tasks · read-only history", "计划任务 · 只读历史"),
    ScheduledMismatch => ("Receipt generation mismatch; inventory not adopted.", "回执代次不一致；不采用清单。"),
    ScheduledNoOwner => ("No reviewable SSH pane (jump routes pending support). View original task receipts only.", "当前无可审核 SSH 窗格（跳板路线待支持），只查看原任务回执。"),
    ScheduledOutputLimit => ("(output limit exceeded; partial output not used as inventory)", "（超过输出上限，部分输出不作为库存）"),
    ScheduledPolicy => ("Query only current SSH user's crontab. No system-wide schedules, logs or live status. No writing, editing, installation, starting/stopping or triggering. Jump routes unsupported.", "只查询当前 SSH 用户 crontab；不读取系统全局计划、日志或实际运行状态。不写、不编辑、不安装、不启停、不触发，不支持跳板路线。"),
    ScheduledPrefixConsistent => ("Actual line prefix agrees with declaration (does not prove command equivalence)", "实际行前缀与声明一致（不证明命令等价）"),
    ScheduledPrefixMismatch => ("Warning: actual line prefix disagrees with declaration", "警告：实际行前缀与声明不一致"),
    ScheduledReceipt => ("Original task receipt received; see history below.", "已收到原任务回执，见下方历史。"),
    ScheduledRecent => ("Recent read-only receipts (original task and connection; not live execution status)", "最近只读回执（原任务及连接；非实时运行状态）"),
    ScheduledRejected => ("Remote dedicated exec request rejected; no inventory obtained.", "远端拒绝独立 exec 请求；未取得清单。"),
    ScheduledReview => ("Review one read-only query", "审核一次只读查询"),
    ScheduledShowCommand => ("Show command text (may contain sensitive information)", "显示命令文本（可能含敏感信息）"),
    ScheduledSubmitted => ("One read-only crontab query submitted; waiting for a complete receipt.", "已提交一次只读 crontab 查询，等待完整回执。"),
    ScheduledTitle => ("Scheduled tasks · read-only", "计划任务 · 只读"),
    EditorActionCancelled => ("Action cancelled; the draft remains.", "操作已取消，草稿仍保留。"),
    EditorActionStale => ("Draft, connection or IME state changed. The old action was not performed; confirm again.", "草稿、连接或输入法状态已变化，未执行旧操作；请重新确认。"),
    EditorAlreadyFormatted => ("JSON is already formatted; no change needed.", "JSON 已符合格式，无需修改。"),
    EditorAriaLabel => ("Remote text editor", "远程文本编辑器"),
    EditorBaselineUnavailable => ("Remote baseline unavailable; compare or use Save As.", "远端基线不可用，可比较或另存为。"),
    EditorCancelPending => ("Checking cancellation status…", "正在确认取消状态…"),
    EditorCancelReload => ("Cancel reload", "取消重新加载"),
    EditorCancelSave => ("Cancel save", "取消保存"),
    EditorCannotCheckBaseline => ("Cannot verify baseline for the next save; use Save As.", "无法核验下一次保存的基线，请另存为。"),
    EditorCapturedDraft => ("Draft at the start of comparison (read-only)", "发起对比时的草稿（只读）"),
    EditorCheckingBaseline => ("Checking remote baseline for the next save.", "正在核对下一次保存的远端基线。"),
    EditorConfirmDiscard => ("Confirm discard", "确认丢弃"),
    EditorConfirmFormat => ("Confirm formatting local draft", "确认格式化本地草稿"),
    EditorConfirmReload => ("Confirm reload", "确认重新加载"),
    EditorConfirmReplace => ("Confirm replacement", "确认替换"),
    EditorCreateNewFile => ("Create new file", "创建新文件"),
    EditorCreatedFile => ("New file created.", "已创建新文件。"),
    EditorDiscard => ("Discard local changes…", "丢弃本地修改…"),
    EditorDiscardConfirmWarning => ("Discard current unsaved local changes and restore the last saved content. No remote access, and any save conflict remains unresolved.", "丢弃当前未保存的本地修改，恢复上次保存的内容；不会访问远端，也不会解除保存冲突。"),
    EditorDiscardedLocal => ("Local changes discarded and last saved content restored; no remote access.", "已丢弃本地修改，恢复上次保存的内容；未访问远端。"),
    EditorDraftOrConnectionChanged => ("Draft or connection changed; the old action is invalid. Confirm again.", "草稿或连接已变化，旧操作已失效；请重新确认。"),
    EditorDraftRetained => ("The draft remains.", "草稿仍保留。"),
    EditorDraftTooLarge => ("Draft exceeds 1 MiB; shorten it before Save As or comparison.", "草稿超过 1 MiB，请缩短后再另存为或比较。"),
    EditorDraftTooLargeFormat => ("Draft exceeds 1 MiB; formatting not performed.", "草稿超过 1 MiB，未格式化。"),
    EditorEncodedSizeLimit => ("Saving with the original newline format exceeds 1 MiB.", "按原换行格式保存后超过 1 MiB。"),
    EditorFailureDraftRetained => ("Draft kept; compare with the remote file or use Save As first.", "草稿已保留，可先与远端比较或另存为。"),
    EditorFind => ("Find", "查找"),
    EditorFinishIme => ("Finish IME composition first; the draft is unchanged.", "请先结束输入法组合，草稿未改变。"),
    EditorFormatConfirmWarning => ("Adjust only structural whitespace in strict JSON. Preserve field order, duplicate keys, original number/escape spelling, BOM/newlines and trailing content. Undo is available. No remote access or save.", "仅调整严格 JSON 的结构空白；保留字段顺序、重复键、原始数字/转义、BOM/换行与尾部。可撤销，不访问远端、不保存。"),
    EditorFormatJson => ("Format JSON…", "格式化 JSON…"),
    EditorMatureFormatting => ("Checking local draft formatting…", "正在核对本地草稿格式化…"),
    EditorMatureBusy => ("Another formatter has not exited yet; try again shortly.", "上一项格式化尚未退出，请稍后重试。"),
    EditorMatureSize => ("Draft or formatted result exceeds the 128 KiB worker limit; unchanged.", "草稿或格式化结果超过 128 KiB 限额，未改变。"),
    EditorMatureText => ("Formatter requires BOM-free LF-normalized draft text without NUL; unchanged.", "格式化需使用不含 BOM、CR、NUL 的 LF 草稿文本，未改变。"),
    EditorMatureTail => ("The formatter would change trailing whitespace; original draft unchanged.", "格式化会改变尾部空白，原草稿未改变。"),
    EditorMatureRefused => ("Formatter refused the draft, timed out, or could not verify a result. Original draft unchanged.", "格式化被拒绝、超时或无法核验结果，原草稿未改变。"),
    EditorMatureUnchanged => ("Draft already meets formatting requirements; no change needed.", "草稿已符合格式要求，无需修改。"),
    EditorMatureCancel => ("Cancel formatting", "取消格式化"),
    EditorMatureConfirmWarning => ("Apply the checked local formatter result. Preserve original BOM, newline convention and trailing whitespace. Undo is available. No remote access or save.", "应用已核验的本地格式化结果；保留原 BOM、换行格式及尾部空白。可撤销，不访问远端、不保存。"),
    EditorMatureApplied => ("Local draft formatted; undo is available, and nothing was saved remotely.", "已格式化本地草稿；可撤销，未保存到远端。"),
    EditorFormatLimit => ("JSON formatting exceeded length/depth limit; original draft unchanged.", "JSON 格式化超出长度/深度限制，原草稿未改变。"),
    EditorFormatPlanStale => ("The old formatting plan is invalid; the draft is unchanged.", "旧格式化计划已失效，草稿未改变。"),
    EditorFormatWireLimit => ("Formatted draft exceeds original file encoding limits; the draft is unchanged.", "格式化稿件超出原文件编码限制，草稿未改变。"),
    EditorFormattedDraft => ("Local JSON draft formatted; undo is available, and nothing was saved remotely.", "已格式化本地 JSON 草稿；可撤销，未保存到远端。"),
    EditorInvalidJson => ("Invalid JSON syntax or string escape; original draft unchanged.", "JSON 语法或字符串转义无效，原草稿未改变。"),
    EditorInvalidSibling => ("Enter a new filename in the same directory. Do not use the original name, separators or control characters.", "请输入同目录的新文件名，不能使用原文件名、分隔符或控制字符。"),
    EditorNewFilename => ("New filename", "新文件名"),
    EditorNewlinesUnsupported => ("Mixed newlines or standalone CR are not currently supported.", "暂不支持混合换行或单独的 CR。"),
    EditorNextBaselineUnavailable => ("Remote baseline for the next save is unavailable; compare or use Save As.", "下一次保存的远端基线不可用，请比较或另存为。"),
    EditorNoReconnectSave => ("Original connection ended; cannot save to a new connection.", "原连接已结束，无法保存到新连接。"),
    EditorNoVerifiableBaseline => ("No verifiable remote baseline; use Save As.", "缺少可验证的远端基线，请另存为。"),
    EditorNul => ("Only UTF-8 text without NUL is supported.", "仅支持不含 NUL 的 UTF-8 文本。"),
    EditorOriginalDraftRetained => ("The original draft remains.", "原草稿仍保留。"),
    EditorOriginalEnded => ("Original connection ended; the draft remains.", "原连接已结束，草稿仍保留。"),
    EditorPresentationChanged => ("Editor display target changed; the draft remains.", "编辑器显示目标已变化，草稿仍保留。"),
    EditorPublishing => ("Publishing to destination directory; awaiting remote confirmation.", "正在发布到目标目录，等待远端确认。"),
    EditorReadingRemoteVersion => ("Reading remote version…", "正在读取远端版本…"),
    EditorReload => ("Reload remote…", "重新加载远端…"),
    EditorReloadConfirmWarning => ("Re-read the remote file. Unsaved changes are discarded only if the read succeeds and the draft is unchanged. Nothing is written remotely.", "重新读取远端文件。读取成功且草稿未变化时，才会丢弃当前未保存修改。此操作不会写入远端。"),
    EditorReloadStale => ("Draft, connection or IME state changed; reload result not applied.", "草稿、连接或输入法状态已变化，未应用重新加载结果。"),
    EditorReloaded => ("Remote version reloaded.", "已重新加载远端版本。"),
    EditorReloadedNoBaseline => ("Remote text reloaded, but the remote baseline is unavailable; only Save As is allowed.", "已重新加载远端文本，但远端基线不可用，只能另存为。"),
    EditorReloading => ("Re-reading the remote version; editing remains possible.", "正在重新读取远端版本；此时可继续编辑。"),
    EditorRemoteEndedBeforeReload => ("Original connection ended; remote file was not read and the draft remains.", "原连接已结束，未读取远端；草稿仍保留。"),
    EditorRemoteSnapshot => ("Remote snapshot (read-only)", "远端快照（只读）"),
    EditorReplace => ("Replace", "替换"),
    EditorReplaceConfirmed => ("Remote replacement confirmed.", "远端已确认替换。"),
    EditorReplaceWarning => ("Replace the original file. Only ordinary permissions and owner/group are checked; ACLs, extended attributes and hard links are not guaranteed to be preserved. External changes may still occur between check and replacement.", "替换原文件。只核对普通权限和所有者/组；不保证保留 ACL、扩展属性或硬链接。核对与替换之间仍可能发生外部修改。"),
    EditorReturnEditing => ("Return to editing", "返回编辑"),
    EditorSave => ("Save…", "保存…"),
    EditorSaveAs => ("Save As…", "另存为…"),
    EditorSaveCancelled => ("Save cancelled; the draft remains.", "已取消保存，草稿仍保留。"),
    EditorSaveQueued => ("Save queued.", "保存已排队。"),
    EditorSnapshotsIdentical => ("The two text snapshots are identical (ignoring BOM and CRLF/LF differences).", "两个文本快照内容相同（忽略 BOM 和 CRLF/LF 差异）。"),
    EditorStrictJsonOnly => ("Only strict .json file formatting is supported.", "仅支持严格 .json 文件的格式化。"),
    EditorSubsequentChanges => ("Changes made after submission have not been saved.", "提交后的修改尚未保存。"),
    EditorTransferring => ("Transferring save content…", "正在传输保存内容…"),
    EditorUnsavedChanges => ("Unsaved changes", "有未保存修改"),
    EditorUnsupportedText => ("Only UTF-8 text up to 1 MiB is supported; the draft contains unsupported characters or newlines.", "仅支持 1 MiB 以内的 UTF-8 文本；稿件包含不支持的字符或换行。"),
    RegularFile => ("Regular file", "普通文件"),
    SymlinkSelf => ("Symbolic link (link itself)", "符号链接（链接自身）"),
    BlockDevice => ("Block device", "块设备"),
    CharacterDevice => ("Character device", "字符设备"),
    Other => ("Other", "其他"),
    Unknown => ("Unknown", "未知"),
    Type => ("Type", "类型"),
    SizeBytes => ("Size (bytes)", "大小（字节）"),
    PermissionsOctal => ("Permissions (octal)", "权限（八进制）"),
    ModifiedTime => ("Modified time", "修改时间"),
    AccessedTime => ("Accessed time", "访问时间"),
    RecursiveDelete => ("Recursive deletion", "递归删除"),
    OriginalDirectory => ("Original directory", "原目录"),
    ChooseUploadFolder => ("Select folders. New remote directories with matching names are created individually, without overwriting. Failure or cancellation may leave partial content.", "选择文件夹；分别新建同名远端目录，不覆盖，失败或取消可能保留部分内容"),
    ChooseUploadFiles => ("Select ordinary files to upload (existing remote files are not overwritten).", "选择要上传的普通文件（不覆盖远端现有文件）"),
    ChooseDownloadParent => ("Select parent directory. Download creates a new folder with matching name.", "选择父目录；下载会创建一个新的同名文件夹"),
    ChooseBatchDownloadParent => ("Select local parent directory for the selected ordinary files and folders (download individually, without overwriting or merging).", "为选中的普通文件和文件夹选择本地父目录（分别下载，不覆盖或合并）"),
    BatchDeleteBlocked => ("First close the current editor or comparison, wait for directory refresh and this pane’s transfers, and review the previous batch receipts. Drafts are never discarded automatically.", "请先关闭当前编辑器或比较、等待目录刷新和本窗格传输结束，并核对上一批回执；草稿不会自动丢弃。"),
    BatchDeleteUncertain => ("Selection includes uncertain types/attributes or duplicate paths; the entire batch was not sent.", "选中项有不确定的类型、属性或重复路径；整批未发送。"),
    AcknowledgeUnknownOperation => ("I reviewed the unconfirmed operation receipt", "已核对此操作未确认回执"),
    BatchAccepted => ("Submitted; awaiting confirmation", "已派发，等待确认"),
    BatchDeleteInProgress => ("Batch deletion in progress (individual confirmations)", "批量删除执行记录（逐项确认）"),
    BatchDeleteReceipt => ("Batch deletion receipts (verify the original directory)", "批量删除回执（请核对原目录）"),
    BatchUnknown => ("Unconfirmed: verify; no automatic retry", "未确认：请核对，禁止自动重试"),
    BatchWaiting => ("Not submitted", "未派发"),
    BeforeWriteSftpFailed => ("SFTP setup failed before writing", "写入前 SFTP 开通失败"),
    CancelInspectionBack => ("Cancel inspection and return to list", "取消检查，返回列表"),
    CancelInspectionRefresh => ("Cancel inspection and refresh directory", "取消检查并刷新目录"),
    CancelledBeforePublish => ("Cancelled before publication", "发布前取消"),
    Checking => ("Checking…", "正在核对…"),
    CheckingReportedCwd => ("Checking directory reported by terminal…", "正在核对终端报告目录…"),
    ClearAllReviewed => ("Reviewed all receipts; clear", "已核对全部回执，清除"),
    ClearReviewedReceipt => ("Reviewed; clear receipts", "已核对，清除回执"),
    CloseDialog => ("Close", "关闭"),
    CompareDifferent => ("Contents differ. Line comparison may align complex changes approximately.", "内容不同；按行比较，复杂差异的行对齐可能近似。"),
    CompareIdentical => ("The original UTF-8 contents of the two files are identical.", "两个文件原始 UTF-8 内容完全一致。"),
    CompareLocal => ("Select local file and compare…", "选择本地文件并比较…"),
    CompareRemote => ("Compare with remote file", "与远端比较"),
    Confirm => ("OK", "确定"),
    ConfirmEnqueueRetry => ("Confirm new attempt in queue", "确认新尝试入队"),
    ConfirmItemDelete => ("Confirm sequential deletion", "确认逐项删除"),
    ConfirmRecursiveDelete => ("Confirm recursive deletion (irreversible)", "确认递归删除（不可撤销）"),
    ConfirmedSuccess => ("Confirmed success", "确认成功"),
    CopyRemotePath => ("Copy remote path", "复制远端路径"),
    DeleteEllipsis => ("Delete…", "删除…"),
    DeleteEmptyDirWarning => ("Only delete the empty folder; no children will be deleted. The application cannot undo this:", "仅删除空文件夹，不会删除任何子项。应用不提供撤销："),
    DeleteRemoteFileWarning => ("Delete this remote file. The application cannot undo this:", "删除此远端文件。应用不提供撤销："),
    DeleteSelected => ("Delete selected", "删除所选"),
    Directory => ("Directory", "目录"),
    DownloadFolder => ("Download folder locally…", "下载文件夹到本地…"),
    DownloadLocal => ("Download locally…", "下载到本地…"),
    DownloadSelected => ("Download selected", "下载所选"),
    EditUtf8 => ("Edit UTF-8 text…", "编辑 UTF-8 文本…"),
    EscapedPathExplanation => ("Invisible formatting characters and spaces at name boundaries are shown escaped.", "不可见格式字符和名称边缘空格会转义显示。"),
    ExitMultiSelect => ("Exit multi-select", "退出多选"),
    Failure => ("Failed", "失败"),
    File => ("File", "文件"),
    FileComparison => ("Compare files…", "文件比较…"),
    FileSizeUnknown => ("File (size unknown)", "文件（长度未知）"),
    FilesConnectSsh => ("Connect to SSH to browse remote files.", "连接 SSH 后可查看远程文件。"),
    FinalReceipt => ("Final receipt", "最终回执"),
    FollowCwdOff => ("Follow terminal directory: off", "持续跟随终端目录：关"),
    FollowCwdOn => ("Follow terminal directory: on", "持续跟随终端目录：开"),
    InsertTerminalPath => ("Insert path into terminal", "插入路径到终端"),
    InspectRecursiveDelete => ("Inspect directory and delete recursively…", "检查目录并递归删除…"),
    Left => ("Left", "左侧"),
    LocalTreeScanning => ("Checking local directory manifest…", "正在核对本地目录清单…"),
    LocateReportedCwd => ("Go to directory reported by terminal", "定位到终端报告的目录"),
    MultiSelect => ("Multi-select", "多选"),
    NewAttemptReceipt => ("This receipt has a new attempt", "此回执已发起新尝试"),
    NewEmptyFile => ("New empty file", "新建空文件"),
    NewEmptyFileEllipsis => ("New empty file…", "新建空文件…"),
    NewFolder => ("New folder", "新建文件夹"),
    NewFolderEllipsis => ("New folder…", "新建文件夹…"),
    NotSent => ("Not sent", "未发送"),
    OpenFolder => ("Open folder", "打开文件夹"),
    OriginalReceipt => ("Original receipt", "原回执"),
    ParentDirectory => ("Parent", "上级"),
    PauseQueue => ("Pause queue", "暂停队列"),
    ProcessingRemoteOperation => ("Processing remote operation…", "正在处理远端操作…"),
    Properties => ("Properties…", "属性…"),
    PublishingTarget => ("Publishing to destination directory", "提交到目标目录"),
    Queued => ("Queued", "排队"),
    Reading => ("Reading…", "正在读取…"),
    ReadingDirectory => ("Reading directory…", "正在读取目录…"),
    ReadingProperties => ("Reading remote properties…", "正在读取远端属性…"),
    Refresh => ("Refresh", "刷新"),
    RefreshBeforeRetry => ("Retry after refreshing original directory", "原目录刷新后重试"),
    Rejected => ("Rejected", "拒绝"),
    RemoteComparison => ("Remote file comparison (read-only)", "远端文件比较（只读）"),
    RemoteProperties => ("Remote properties (read-only)", "远端属性（只读）"),
    RemoteTreeScanning => ("Checking remote directory manifest…", "正在核对远端目录清单…"),
    RemoveRecord => ("Remove record", "移除记录"),
    Rename => ("Rename…", "重命名…"),
    RenameField => ("Rename", "重命名"),
    ResumeQueue => ("Resume queue", "继续队列"),
    RetryReviewPolicy => ("Verify only the original connection, directory and selected object's identity. Remote path/attributes do not prove a unique object. The new task does not overwrite and the original failure receipt is retained.", "仅核对原连接、目录及原选择的对象身份。远端路径／属性不能证明唯一对象；新任务不覆盖，原失败回执保留。"),
    ReturnRemoteEditor => ("Return to remote editor", "返回远程编辑器"),
    ReturnTerminal => ("Return to terminal", "返回终端"),
    ReviewRetry => ("Review and retry…", "核对后重试…"),
    Right => ("Right", "右侧"),
    SelectFile => ("Select", "选择"),
    Source => ("Source", "来源"),
    StopRemainingPending => ("Stop remaining items (await submitted results)", "停止余项（已派发项等待结果）"),
    StopRemainingUser => ("User stopped remaining undispatched items.", "用户停止剩余未派发项。"),
    StopRemainingWait => ("Stop remaining items (await submitted results)", "停止余项（等待已发结果）"),
    TransferCancelled => ("Cancelled", "已取消"),
    TransferComplete => ("Completed", "已完成"),
    TransferQueueAll => ("Transfer queue (all sessions)", "传输队列（全部会话）"),
    TransferQueuePaused => ("Transfer queue (new tasks paused)", "传输队列（已暂停启动新任务）"),
    TreeInspectOnly => ("Inspecting directory contents only; no deletion request has been sent.", "仅检查目录内容；尚未发送任何删除请求。"),
    TreeProcessing => ("Processing individually", "逐项处理"),
    TreePublishing => ("Publication started; awaiting actual result", "已开始发布，等待真实结果"),
    TreeRechecking => ("Rechecking entire directory manifest", "重新核对整个目录清单"),
    TreeReviewPolicy => ("The manifest is valid for 120 seconds. Review every path page by page. After confirmation, the directory is rechecked before individual deletions; changes or failure stop the rest. Submitted requests cannot be recalled and will not be retried automatically.", "清单有效期 120 秒；先逐页核对所有路径。确认后重新检查目录，再逐项删除；发现变化或失败即停止。已发请求不能撤回，不会自动重试。"),
    TreeStopPending => ("Stop requested for remaining items; awaiting actual results for started requests.", "已请求停止余项；等待已开始的请求的真实结果。"),
    TreeUnknown => ("Result unconfirmed; verify; no automatic retry", "结果未确认，请核对；不会自动重试"),
    TreeUnknownReview => ("Some deletions remain unconfirmed. Verify the original remote paths; no automatic retry.", "存在未确认的删除。请核对原远端路径；不会自动重试。"),
    UploadDropHelp => ("Select files or folders to upload, or drag a mixture into the blank area or a directory row (up to 32 items).", "点击上传文件或文件夹，或混合拖入空白区／目录行（最多 32 项）。"),
    UploadFileHere => ("Upload files to this directory…", "上传文件到此目录…"),
    UploadFileParent => ("Upload files to its directory…", "上传文件到所在目录…"),
    UploadFiles => ("Upload files…", "上传文件…"),
    UploadFolderHere => ("Upload a folder to this directory…", "上传文件夹到此目录…"),
    UploadFolders => ("Upload folders…", "上传文件夹…"),
    UserDirectory => ("Home", "用户目录"),
    VerifyingLocalFile => ("Verifying local file…", "正在验证本地文件…"),
    Visit => ("Go", "访问"),
    WaitTrueRemoteReceipt => ("Waiting for the actual receipt of the submitted remote operation…", "等待已派发远端操作的真实回执…"),
    WaitingFilePicker => ("Waiting for system file picker…", "等待系统文件选择器…"),
    WaitingFinalReceipt => ("Waiting to record final result", "等待记录最终结果"),
    WaitingPaused => ("Waiting (paused)", "等待（已暂停）"),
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
pub(crate) enum FileText<'a> {
    PartialAdmission {
        accepted: usize,
        not_queued: usize,
        error: &'a str,
    },
    BatchDeleteReview {
        count: usize,
    },
    TreeDeleteReview {
        files: usize,
        dirs: usize,
        bytes: u64,
    },
    TreeDeleteProgress {
        complete: usize,
        total: usize,
        generation: u64,
    },
    RetryAttempt {
        id: usize,
        owner: &'a str,
    },
    RetryOriginalGeneration {
        generation: u64,
    },
    RetryRemoteMetadata {
        size: u64,
        mtime: u32,
    },
    SkippedNames {
        count: usize,
    },
}
impl FileText<'_> {
    fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (
                Self::PartialAdmission {
                    accepted,
                    not_queued,
                    error,
                },
                Locale::English,
            ) => {
                format!("Queued {accepted} items; {not_queued} not queued. First failure: {error}")
            }
            (
                Self::PartialAdmission {
                    accepted,
                    not_queued,
                    error,
                },
                Locale::SimplifiedChinese,
            ) => format!("已入队 {accepted} 项，未入队 {not_queued} 项。首个失败：{error}"),

            (Self::BatchDeleteReview { count }, Locale::English) => format!(
                "Confirm deletion of {count} items (files and empty directories). Irreversible. Failure, unconfirmed result or changed context stops remaining items."
            ),
            (Self::BatchDeleteReview { count }, Locale::SimplifiedChinese) => format!(
                "确认删除 {count} 项（文件和空目录）；不可撤销；遇失败、未确认或上下文变化即停止余项。"
            ),
            (Self::TreeDeleteReview { files, dirs, bytes }, Locale::English) => format!(
                "Will delete {files} files and {dirs} directories (including root), {bytes} B in total. Irreversible."
            ),
            (Self::TreeDeleteReview { files, dirs, bytes }, Locale::SimplifiedChinese) => format!(
                "将删除 {files} 个文件、{dirs} 个目录（含根目录），共 {bytes} B。不可撤销。"
            ),
            (
                Self::TreeDeleteProgress {
                    complete,
                    total,
                    generation,
                },
                Locale::English,
            ) => format!(
                "Confirmed success {complete}/{total} items; original connection generation {generation}"
            ),
            (
                Self::TreeDeleteProgress {
                    complete,
                    total,
                    generation,
                },
                Locale::SimplifiedChinese,
            ) => format!("确认成功 {complete}/{total} 项；原连接代次 {generation}"),
            (Self::RetryAttempt { id, owner }, Locale::English) => {
                format!("Review new attempt for failed receipt #{id} ({owner})")
            }
            (Self::RetryAttempt { id, owner }, Locale::SimplifiedChinese) => {
                format!("核对失败回执 #{id} 的新尝试（{owner}）")
            }
            (Self::RetryOriginalGeneration { generation }, Locale::English) => format!(
                "Original SSH generation: {generation}; no temporary file created or write request submitted."
            ),
            (Self::RetryOriginalGeneration { generation }, Locale::SimplifiedChinese) => {
                format!("原 SSH 连接代次：{generation}；未创建暂存或发送文件写入请求。")
            }
            (Self::RetryRemoteMetadata { size, mtime }, Locale::English) => {
                format!("Original remote observation: regular file, {size} B, mtime={mtime}")
            }
            (Self::RetryRemoteMetadata { size, mtime }, Locale::SimplifiedChinese) => {
                format!("原远端观测：普通文件，{size} B，mtime={mtime}")
            }
            (Self::SkippedNames { count }, Locale::English) => {
                format!("Skipped {count} names that cannot be displayed.")
            }
            (Self::SkippedNames { count }, Locale::SimplifiedChinese) => {
                format!("已跳过 {count} 个无法显示的名称。")
            }
        }
    }
}
pub(crate) fn file_text(cx: &App, message: FileText<'_>) -> String {
    message.text(active(cx).effective)
}
pub(crate) enum EditorText<'a> {
    OldGenerationWrite { path: &'a str },
    FirstDifference { line: usize },
    DraftBytes { before: usize, after: usize },
    FormatLanguage { language: &'a str },
}
impl EditorText<'_> {
    fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::OldGenerationWrite { path }, Locale::English) => format!(
                "Previous connection confirmed a write to {path}; the current draft has not been rebound."
            ),
            (Self::OldGenerationWrite { path }, Locale::SimplifiedChinese) => {
                format!("旧连接确认写入 {path}；当前草稿未改绑。")
            }
            (Self::FirstDifference { line }, Locale::English) => {
                format!("First difference at line {line}.")
            }
            (Self::FirstDifference { line }, Locale::SimplifiedChinese) => {
                format!("第一个不同处位于第 {line} 行。")
            }
            (Self::FormatLanguage { language }, Locale::English) => format!("Format {language}…"),
            (Self::FormatLanguage { language }, Locale::SimplifiedChinese) => {
                format!("格式化 {language}…")
            }
            (Self::DraftBytes { before, after }, Locale::English) => {
                format!("Draft {before} B → {after} B.")
            }
            (Self::DraftBytes { before, after }, Locale::SimplifiedChinese) => {
                format!("草稿 {before} B → {after} B。")
            }
        }
    }
}
pub(crate) fn editor_text(cx: &App, message: EditorText<'_>) -> String {
    message.text(active(cx).effective)
}
pub(crate) enum OpsText<'a> {
    DiagnosticExit {
        exit: u32,
    },
    Incomplete {
        reason: &'a str,
        may_have_run: bool,
        detail: &'a str,
        inventory: bool,
    },
    DockerCount {
        rows: usize,
    },
    DockerParseFailure {
        error: &'a str,
    },
    DockerCommandFailure {
        exit: u32,
    },
    ScheduledCount {
        managed: usize,
        unmanaged: usize,
    },
    ScheduledParseFailure {
        error: &'a str,
    },
    ScheduledCommandFailure {
        exit: u32,
    },
    PreviewTruncated {
        original: usize,
        shown: usize,
    },
    MonitorPartial {
        detail: &'a str,
    },
}
impl OpsText<'_> {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::DiagnosticExit { exit }, Locale::English) => {
                format!("Complete exit receipt received: Exit {exit} (does not prove reachability)")
            }
            (Self::DiagnosticExit { exit }, Locale::SimplifiedChinese) => {
                format!("已收完整退出回执：Exit {exit}（不代表目标可达）")
            }
            (
                Self::Incomplete {
                    reason,
                    may_have_run,
                    detail,
                    inventory: false,
                },
                Locale::English,
            ) => format!(
                "Incomplete: {reason}{detail} · MayHaveRun={may_have_run}; execution result unconfirmed; no automatic retry."
            ),
            (
                Self::Incomplete {
                    reason,
                    may_have_run,
                    detail,
                    inventory: false,
                },
                Locale::SimplifiedChinese,
            ) => format!(
                "Incomplete：{reason}{detail} · MayHaveRun={may_have_run}；执行结果未确认，不自动重试。"
            ),
            (
                Self::Incomplete {
                    reason,
                    may_have_run,
                    detail,
                    inventory: true,
                },
                Locale::English,
            ) => format!(
                "Incomplete: {reason}{detail} · MayHaveRun={may_have_run}; no complete inventory; no retry."
            ),
            (
                Self::Incomplete {
                    reason,
                    may_have_run,
                    detail,
                    inventory: true,
                },
                Locale::SimplifiedChinese,
            ) => format!(
                "Incomplete：{reason}{detail} · MayHaveRun={may_have_run}；无完整清单、不重试。"
            ),
            (Self::DockerCount { rows }, Locale::English) => {
                format!("Exit 0 · complete inventory ({rows} rows)")
            }
            (Self::DockerCount { rows }, Locale::SimplifiedChinese) => {
                format!("Exit 0 · 完整清单（{rows} 条）")
            }
            (Self::DockerParseFailure { error }, Locale::English) => format!(
                "Exit 0 · inventory parsing failed: {error}; not treated as an empty inventory."
            ),
            (Self::DockerParseFailure { error }, Locale::SimplifiedChinese) => {
                format!("Exit 0 · 清单解析失败：{error}；不视为空清单。")
            }
            (Self::DockerCommandFailure { exit }, Locale::English) => format!(
                "Exit {exit} · command failed; non-inventory stdout ignored; not treated as an empty inventory."
            ),
            (Self::DockerCommandFailure { exit }, Locale::SimplifiedChinese) => {
                format!("Exit {exit} · 命令失败；非库存 stdout 已忽略，不视为空清单。")
            }
            (Self::ScheduledCount { managed, unmanaged }, Locale::English) => format!(
                "Exit 0 · {managed} managed records; {unmanaged} unmanaged lines (line count is not task count)"
            ),
            (Self::ScheduledCount { managed, unmanaged }, Locale::SimplifiedChinese) => {
                format!("Exit 0 · 托管记录 {managed} 条；未托管 {unmanaged} 行（行数不是任务数）")
            }
            (Self::ScheduledParseFailure { error }, Locale::English) => format!(
                "Exit 0 · record parsing failed: {error}; not treated as an empty inventory."
            ),
            (Self::ScheduledParseFailure { error }, Locale::SimplifiedChinese) => {
                format!("Exit 0 · 记录解析失败：{error}；不视为空清单。")
            }
            (Self::ScheduledCommandFailure { exit }, Locale::English) => format!(
                "Exit {exit} · read failed; cannot establish absence of crontab; not treated as empty."
            ),
            (Self::ScheduledCommandFailure { exit }, Locale::SimplifiedChinese) => {
                format!("Exit {exit} · 读取失败；无法确认是否无 crontab，不视为空。")
            }
            (Self::PreviewTruncated { original, shown }, Locale::English) => format!(
                "\n[UI preview truncated: original {original} bytes; showing first {shown} bytes]"
            ),
            (Self::PreviewTruncated { original, shown }, Locale::SimplifiedChinese) => {
                format!("\n[界面预览截断：原始 {original} 字节，仅显示前 {shown} 字节]")
            }
            (Self::MonitorPartial { detail }, Locale::English) => {
                format!(
                    "Some detailed metrics could not be parsed: {detail}; automatic sampling stopped."
                )
            }
            (Self::MonitorPartial { detail }, Locale::SimplifiedChinese) => {
                format!("部分详细指标无法解析：{detail}；已停止自动采样。")
            }
        }
    }
}
pub(crate) enum TunnelText<'a> {
    CancelUnknown { detail: &'a str },
    Started { id: u64 },
    Matches { count: usize, limit: usize },
    DeleteRule { label: &'a str },
}
impl TunnelText<'_> {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::CancelUnknown { detail }, Locale::English) => {
                format!("Remote cancellation unconfirmed: {detail}; verify server listener state.")
            }
            (Self::CancelUnknown { detail }, Locale::SimplifiedChinese) => {
                format!("远端撤销未确认：{detail}；请核对服务器监听状态。")
            }
            (Self::Started { id }, Locale::English) => format!(
                "Independent forwarding attempt #{id} created; awaiting actual authentication and listener confirmation."
            ),
            (Self::Started { id }, Locale::SimplifiedChinese) => {
                format!("已创建独立转发尝试 #{id}，等待实际认证及监听确认。")
            }
            (Self::Matches { count, limit }, Locale::English) => {
                format!("{count} matches; showing at most first {limit}")
            }
            (Self::Matches { count, limit }, Locale::SimplifiedChinese) => {
                format!("{count} 个匹配，最多显示前 {limit} 个")
            }
            (Self::DeleteRule { label }, Locale::English) => {
                format!("Delete only rule “{label}”; running tasks are unaffected.")
            }
            (Self::DeleteRule { label }, Locale::SimplifiedChinese) => {
                format!("仅删除「{label}」规则，运行中的任务不受影响。")
            }
        }
    }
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
    fn ops_receipt_translation_keeps_unknown_and_raw_evidence() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let marker = "owner:{id} 雪";
            let incomplete = OpsText::Incomplete {
                reason: marker,
                may_have_run: true,
                detail: "",
                inventory: true,
            }
            .text(locale);
            assert!(incomplete.contains(marker) && incomplete.contains("MayHaveRun=true"));
            let empty = UiMessage::DockerEmpty.text(locale);
            assert_ne!(incomplete, empty);
            let complete = OpsText::DiagnosticExit { exit: 7 }.text(locale);
            assert!(complete.contains("Exit 7"));
            let partial = OpsText::MonitorPartial { detail: marker }.text(locale);
            assert!(partial.contains(marker));
        }
    }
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
