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
    crate::transfer_settings_ui::publish(store.as_ref(), cx);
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
    (preview { $($preview:ident => ($preview_en:literal, $preview_zh:literal)),+ $(,)? },
     $($key:ident => ($en:literal, $zh:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum UiMessage {
            // Keep translations testable even when one or both preview panels are absent.
            $(
                #[cfg_attr(not(all(feature = "native-rdp-preview", feature = "native-vnc-preview")), allow(dead_code))]
                $preview,
            )+
            $($key),+
        }
        impl UiMessage {
            pub(crate) const fn text(self, locale: Locale) -> &'static str {
                match (self, locale) {
                    $((Self::$preview, Locale::English) => $preview_en,
                      (Self::$preview, Locale::SimplifiedChinese) => $preview_zh,)+
                    $((Self::$key, Locale::English) => $en,
                      (Self::$key, Locale::SimplifiedChinese) => $zh,)+
                }
            }
            #[cfg(test)]
            const ALL: &'static [Self] = &[$(Self::$preview,)+ $(Self::$key),+];
        }
    };
}
messages! {
    preview {
    NativeDesktopStatusLive => ("Live session", "会话已建立"),
    NativeDesktopStatusClosing => ("Closing", "正在关闭"),
    NativeDesktopStatusClosed => ("Closed; receipt available", "已关闭；有回执"),
    NativeDesktopStatusUnconfirmed => ("Closed; cleanup unconfirmed", "已关闭；收尾未确认"),
    NativeDesktopStatusUnavailable => ("Status unavailable", "状态不可用"),
    NativeDesktopNumericPlaceholder => ("Numeric IP:port / [IPv6]:port", "数值 IP:端口 / [IPv6]:端口"),
    NativeDesktopSanPlaceholder => ("TLS DNS/IP SAN", "TLS DNS/IP SAN"),
    NativeDesktopLeafPlaceholder => ("Leaf DER SHA-256 (64 hex)", "叶证书 DER SHA-256（64 位十六进制）"),
    NativeDesktopWorkerRdpUnconfirmed => ("RDP worker cleanup is unconfirmed. Review its status before continuing.", "RDP 工作线程收尾未确认。核对状态后才能继续。"),
    NativeDesktopWorkerVncUnconfirmed => ("VNC worker cleanup is unconfirmed. Review its status before continuing.", "VNC 工作线程收尾未确认。核对状态后才能继续。"),
    NativeDesktopRdpPreview => ("Native RDP (preview)", "原生 RDP（预览）"),
    NativeDesktopVncPreview => ("Native VNC (preview)", "原生 VNC（预览）"),
    NativeDesktopRdpTemplateChanged => ("The template changed or is not strict TLS RDP. Not connected.", "模板已变化或不是严格 TLS RDP。未连接。"),
    NativeDesktopVncTemplateChanged => ("The template changed or is not strict TLS VNC. Not connected.", "模板已变化或不是严格 TLS VNC。未连接。"),
    NativeDesktopSavedSelected => ("Saved template selected. Select the matching public CA again, then review the connection.", "已选保存模板。重新选择匹配的公开 CA，再审核连接。"),
    NativeDesktopPublicCaPicker => ("Select a public CA PEM certificate (not a private key)", "选择一个公开 CA PEM 证书（不是私钥）"),
    NativeDesktopInvalidCa => ("No valid single CA certificate selected.", "未选择有效单一 CA 证书。"),
    NativeDesktopInvalidVncCa => ("No valid single CA selected, or it does not match the saved template.", "未选择有效单一 CA，或与保存模板不匹配。"),
    NativeDesktopReviewRdpFields => ("Check the numeric address, independent TLS SAN, trusted leaf fingerprint and CA. Not connected.", "检查数值地址、独立 TLS SAN、可信叶指纹和 CA。未连接。"),
    NativeDesktopReviewVncFields => ("Check the numeric address, independent TLS SAN and selected CA. Not connected.", "检查数值地址、独立 TLS SAN 和已选择的 CA。未连接。"),
    NativeDesktopSavedRdpStale => ("Saved template changed or cannot be rechecked; not connected.", "保存模板已变化或无法复核；未连接。"),
    NativeDesktopRdpWorkerFailed => ("Cannot start the dedicated RDP worker; not connected.", "无法启动 RDP 专用线程；未连接。"),
    NativeDesktopRdpHandshake => ("Connecting and performing strict TLS verification. Total handshake deadline: 10 seconds (including one authentication attempt).", "连接及严格 TLS 校验中。10 秒总握手截止（含一次认证）。"),
    NativeDesktopRdpCredentialDelivered => ("One-time credentials delivered to the current verified connection; waiting for authentication and first frame.", "一次性凭据已交付当前验证连接；等待认证及首帧。"),
    NativeDesktopRdpCredentialInvalid => ("These credentials are invalid or the deadline expired; connection cancelled.", "本次凭据无效或已过截止时间；连接取消。"),
    NativeDesktopSavedRdpExit => ("Saved template changed; exit and select again. Not connected.", "保存模板已变化；退出后重新选择。未连接。"),
    NativeDesktopSavedRdpCancel => ("Saved template changed; current connection cancelled.", "保存模板已变化；当前连接取消。"),
    NativeDesktopPromptUser => ("Username for this attempt", "本次用户名"),
    NativeDesktopPromptDomain => ("Domain for this attempt (optional, ≤256 bytes)", "本次域（可选，≤256 字节）"),
    NativeDesktopPromptRdpPassword => ("RDP password for this attempt (≤512 bytes)", "本次 RDP 口令（≤512 字节）"),
    NativeDesktopPromptVncPassword => ("VNC password for this attempt (1–8 ASCII)", "本次 VNC 口令（1–8 ASCII）"),
    NativeDesktopTlsPrompt => ("TLS certificate identity verified; enter a one-time password only for the current connection.", "TLS 证书身份已通过；只为当前连接输入本次口令。"),
    NativeDesktopRdpFrameSaved => ("Complete first frame received; recent-use record saved. Waiting for actual painting; input disabled by default.", "已收到完整首帧；最近使用记录已保存。等待实际绘制；输入默认关闭。"),
    NativeDesktopRdpFrameUnconfirmed => ("Complete first frame received; recent-use record unconfirmed, no automatic retry. Input disabled by default.", "已收到完整首帧；最近使用记录未确认，不自动重试。输入默认关闭。"),
    NativeDesktopRdpFrame => ("Complete first frame received; waiting for actual painting. Input disabled by default.", "已收到完整首帧；等待实际绘制。输入默认关闭。"),
    NativeDesktopRdpEnded => ("RDP termination receipt received; waiting for worker cleanup, no automatic retry.", "本次 RDP 收到终止回执；等待线程收尾，无自动重试。"),
    NativeDesktopRdpCloseWait => ("Before closing the window, wait for all RDP workers and check cleanup receipts. Close the window again after completion.", "关闭窗口前，等待所有 RDP 工作线程并检查收尾回执。完成后再次关闭窗口。"),
    NativeDesktopVncCaMismatch => ("Saved template changed or certificate does not match. Not connected.", "保存模板已变化或证书不匹配。未连接。"),
    NativeDesktopVncReviewChanged => ("The review or saved template changed. Not connected.", "审核或保存模板已变化。未连接。"),
    NativeDesktopVncWorkerFailed => ("Cannot create the dedicated VNC runtime. Not connected.", "无法建立 VNC 专用运行时。未连接。"),
    NativeDesktopVncTemplateStale => ("Saved template changed; not connected.", "保存模板已变化；未连接。"),
    NativeDesktopVncHandshake => ("Connecting and performing strict TLS verification. Complete one-time authentication within 15 seconds.", "连接及严格 TLS 校验中。15 秒内完成一次性认证。"),
    NativeDesktopVncTemplateCancelled => ("Saved template changed; this connection was cancelled, password not submitted.", "保存模板已变化；本次连接取消，未提交口令。"),
    NativeDesktopVncPasswordDelivered => ("One-time password delivered to the current verified connection; waiting for authentication and first frame.", "一次性口令已交付当前验证连接；等待认证及首帧。"),
    NativeDesktopVncPromptCancelled => ("The current review or connection changed; this password request was cancelled.", "当前审核或连接已变化；本次口令请求取消。"),
    NativeDesktopVncAuthenticated => ("VNC authenticated; waiting for an actual frame, input disabled by default.", "VNC 认证完成；等待实际帧，输入默认关闭。"),
    NativeDesktopVncConnectionEnded => ("VNC connection was not established or was cancelled; no automatic retry.", "VNC 连接未建立或已取消；没有自动重试。"),
    NativeDesktopVncExpiredWorker => ("The expired VNC worker has ended.", "过期 VNC 工作线程已结束。"),
    NativeDesktopVncFrameSaved => ("VNC displayed an authenticated frame; recent use recorded.", "VNC 已显示认证帧；已记录最近使用。"),
    NativeDesktopVncFrameUnconfirmed => ("VNC displayed an authenticated frame; recent-use write is unconfirmed, no retry.", "VNC 已显示认证帧；最近使用写入未确认，不会重试。"),
    NativeDesktopVncCloseWait => ("Before closing the window, wait for all VNC workers and check cleanup receipts. Close the window again after completion.", "关闭窗口前，等待所有 VNC 工作线程并检查收尾回执。完成后再次关闭窗口。"),
    NativeDesktopReturnTerminal => ("Return to terminal workspace", "返回终端工作区"),
    NativeDesktopNewRdp => ("New strict TLS RDP", "新建严格 TLS RDP"),
    NativeDesktopNewVnc => ("New strict TLS VNC", "新建严格 TLS VNC"),
    NativeDesktopRdpSecurity => ("Strict TLS + NLA only; no downgrade, reconnect or alternative endpoint", "仅支持严格 TLS + NLA，禁止降级、重连及替代端点"),
    NativeDesktopVncSecurity => ("RFB 3.8 / VeNCrypt X509Vnc only; no plaintext downgrade", "仅支持 RFB 3.8 / VeNCrypt X509Vnc，禁止明文降级"),
    NativeDesktopAcknowledgeCleanup => ("Acknowledge unconfirmed cleanup", "已知悉本次收尾未确认"),
    NativeDesktopRemoveReceipt => ("Remove receipt", "移除回执"),
    NativeDesktopStop => ("Stop", "停止"),
    NativeDesktopAcknowledgeRemove => ("Acknowledge unconfirmed cleanup and remove", "已知悉未确认收尾并移除"),
    NativeDesktopNumericEndpoint => ("Numeric connection endpoint (no DNS resolution here)", "数值连接端点（不在此执行 DNS 解析）"),
    NativeDesktopIndependentSan => ("Independently verified TLS DNS/IP SAN", "单独核对的 TLS DNS/IP SAN"),
    NativeDesktopTrustedLeaf => ("Leaf certificate SHA-256 from an independent trusted channel (64 hex digits)", "独立可信渠道取得的叶证书 SHA-256（64 位十六进制）"),
    NativeDesktopSelectSavedRdp => ("Select saved strict TLS RDP template", "选择保存的严格 TLS RDP 模板"),
    NativeDesktopSelectSavedVnc => ("Select saved strict TLS VNC template", "选择保存的严格 TLS VNC 模板"),
    NativeDesktopCatalogLoading => ("Reading the local template catalog; not connected.", "正在读取本机模板目录，未连接。"),
    NativeDesktopCatalogStale => ("Template catalog could not be read or changed. Exit and select again.", "模板目录读取失败或已变化。请退出并重新选择。"),
    NativeDesktopNoSavedRdp => ("No saved strict TLS RDP templates.", "没有保存的严格 TLS RDP 模板。"),
    NativeDesktopNoSavedVnc => ("No saved strict TLS VNC templates.", "没有保存的严格 TLS VNC 模板。"),
    NativeDesktopOnlySelectRdp => ("Select a strict TLS RDP template only; this does not connect.", "只选择严格 TLS RDP 模板，不会连接。"),
    NativeDesktopOnlySelectVnc => ("Select a strict TLS VNC template only; this does not connect.", "只选择严格 TLS VNC 模板，不会连接。"),
    NativeDesktopSavedReadOnly => ("Saved template (read-only; no automatic connection)", "保存模板（只读；不会自动连接）"),
    NativeDesktopExitSaved => ("Leave saved template, clear fields and enter manually", "退出保存模板，清空并手动输入"),
    NativeDesktopReselectCa => ("Certificate selected; select again", "已选证书，重新选择"),
    NativeDesktopSelectCa => ("Select CA PEM file", "选择 CA PEM 文件"),
    NativeDesktopViewOnly => ("View only", "仅查看"),
    NativeDesktopInteractive => ("Interactive", "交互"),
    NativeDesktopInteractiveSeparate => ("Interactive (enable separately)", "交互（须另行启用）"),
    NativeDesktopFixedResolution => ("Fixed initial desktop resolution (display scales proportionally during connection; remote resolution is unchanged)", "初始固定桌面分辨率（连接期间自动等比缩放显示，不改变远端分辨率）"),
    NativeDesktopReviewRdp => ("Review endpoint, certificate, access and resolution", "审核端点、证书、权限和分辨率"),
    NativeDesktopReviewVnc => ("Review endpoint, certificate and access", "审核端点、证书和权限"),
    NativeDesktopConfirmRdp => ("Confirm the connection details above; start one connection", "确认以上连接信息，开始一次连接"),
    NativeDesktopConfirmVnc => ("Confirm the identity and certificate above; start one connection", "确认以上身份与证书，开始一次连接"),
    NativeDesktopCancel => ("Cancel", "取消"),
    NativeDesktopTlsVerified => ("TLS verification passed; use this password only for the current connection.", "TLS 校验已通过，只在本次连接使用口令。"),
    NativeDesktopDomainPrefix => ("If the username already contains a domain\\ prefix, leave the domain field empty.", "用户名已含域\\前缀时，请将域留空。"),
    NativeDesktopSubmitPassword => ("Submit password for this attempt", "提交本次口令"),
    NativeDesktopCancelConnection => ("Cancel this connection", "取消本次连接"),
    NativeDesktopRdpKeyboardReview => ("Keyboard preview: unmodified keys with US layout only. A US layout is requested, but the remote active layout is not verified. Confirm both layouts before enabling input.", "键盘预览：仅支持美式布局的无修饰键输入。已请求美式布局，远端实际布局未经验证。启用输入前请确认两端布局。"),
    NativeDesktopEnableRdpInput => ("Explicitly enable manual input for current RDP", "明确启用当前 RDP 手动输入"),
    NativeDesktopEnableVncInput => ("Explicitly enable manual input for current VNC", "明确启用当前 VNC 手动输入"),
    NativeDesktopStopInput => ("Stop input", "停止输入"),
    NativeDesktopSavedTemplate => ("Saved template: ", "保存模板："),
    NativeDesktopLeafLabel => ("Leaf certificate SHA-256 (DER):", "叶证书 SHA-256 (DER):"),
    NativeDesktopMinutesDirect => ("30 minutes / one direct connection", "30 分钟 / 一次直连"),
    },
    ExternalRunnerMstsc => ("Windows MSTSC (external)", "Windows MSTSC（外部）"),
    ExternalRunnerWindowsApp => ("macOS Windows App (handoff)", "macOS Windows App（交接）"),
    ExternalRunnerMicrosoft => ("macOS Microsoft Remote Desktop (handoff)", "macOS Microsoft Remote Desktop（交接）"),
    ExternalRunnerFreeRdpX11 => ("Linux FreeRDP (X11)", "Linux FreeRDP（X11）"),
    ExternalRunnerFreeRdpWayland => ("Linux FreeRDP (Wayland)", "Linux FreeRDP（Wayland）"),
    ExternalRunnerTiger => ("TigerVNC (manually verify version and source)", "TigerVNC（人工确认版本及来源）"),
    ExternalSecurityMstsc => ("The independent client prompts for credentials. Strict server authentication, CredSSP enabled, resource sharing disabled. NexaTerm credentials are never passed to the client.", "独立客户端由系统提示凭据；严格服务端认证、启用 CredSSP、禁资源共享。不会将 NexaTerm 凭据交给客户端。"),
    ExternalSecurityMac => ("Hands a password-free .rdp file only to the explicitly installed app; authentication and windows are controlled by that app. Successful open does not mean connected; NexaTerm cannot close the external app session.", "仅向明确安装的 App 交接无密码 .rdp，认证及窗口由外部 App 控制。open 成功不是已连接；无法从 NexaTerm 关闭该 App 的会话。"),
    ExternalSecurityFreeRdp => ("Fixed NLA, reject certificate mismatches, no clipboard/drive/audio sharing. No GUI credential prompt: valid local DISPLAY/Wayland and an actual local console are required or launch is refused.", "固定 NLA、证书不匹配即拒绝、禁剪贴板/驱动器/音频。不提供 GUI 凭据提示；必须有有效图形 DISPLAY/Wayland 及真实本地控制台，否则拒绝启动。"),
    ExternalSecurityTiger => ("Only manually confirmed TigerVNC 1.15/1.16; fixed X509Vnc / X509Plain, no weaker authentication fallback, clipboard/primary selection/automatic reconnect disabled. Unsupported older VNC servers are unavailable; these are not generic RealVNC arguments.", "只允许已确认的 TigerVNC 1.15/1.16，固定 X509Vnc / X509Plain、禁低安全认证回退、禁剪贴板/主选择/自动重连。旧 VNC 服务器若不支持则不可用；非通用 RealVNC 参数。"),
    ExternalVersion115 => ("Confirmed 1.15.x", "已确认 1.15.x"),
    ExternalVersion116 => ("Confirmed 1.16.x", "已确认 1.16.x"),
    ExternalErrorHost => ("Invalid host or unsupported address format for this runner (initial TigerVNC support is DNS/IPv4 only).", "主机无效或该 runner 的地址格式暂不支持（TigerVNC 首版仅 DNS/IPv4）。"),
    ExternalErrorPort => ("Port must be decimal digits from 1 to 65535.", "端口必须为 1–65535 的十进制数字。"),
    ExternalErrorPlatform => ("This platform does not support that external runner.", "当前平台不支持该外部 runner。"),
    ExternalErrorTigerVersion => ("Explicitly verify the TigerVNC installation source and version 1.15/1.16.", "必须明确确认 TigerVNC 安装来源与 1.15/1.16 版本。"),
    ExternalErrorUnavailable => ("The explicitly selected external client was not found; no automatic fallback.", "未找到明确选择的外部客户端；没有自动回退。"),
    ExternalErrorChanged => ("Client path or file identity changed; cancel this plan, probe again, and review.", "客户端路径或文件身份已变化；取消本计划，重新探测并审核。"),
    ExternalErrorDisplay => ("Local graphical DISPLAY / Wayland environment unavailable for this client; not started.", "缺少该客户端的本地图形 DISPLAY / Wayland 环境；未启动。"),
    ExternalErrorCredentialPrompt => ("This FreeRDP version has no GUI credential prompt without a local console; not started.", "FreeRDP 此版本不支持无本地控制台的 GUI 凭据提示；未启动。"),
    ExternalErrorConfig => ("Could not safely create a temporary RDP configuration; not started.", "无法安全创建临时 RDP 配置；未启动。"),
    ExternalErrorSpawn => ("External client start failed; no automatic retry or fallback.", "外部客户端启动失败；不会自动重试或回退。"),
    ExternalErrorStatus => ("Could not obtain the owned child process status; connection and exit status are unknown.", "无法取得所持有子进程状态；连接及退出情况未知。"),
    ExternalErrorClose => ("Could not close the owned child process; ownership is retained. Explicitly retry cancellation or wait for exit.", "无法关闭所持有子进程；仍保留所有权，请重试取消或等待其退出。"),
    ExternalReceiptAdmitting => ("Submitting launch request; external process existence is not confirmed.", "提交启动请求中；尚未确认外部进程存在。"),
    ExternalReceiptCancelRequested => ("Cancellation requested. If startup has begun, the external program may already be open; waiting for an exact receipt.", "已请求取消；若已进入启动阶段，外部程序可能已经打开，等待准确回执。"),
    ExternalReceiptCancelledBefore => ("Cancelled before launch; no external process was created.", "启动前已取消；未创建外部进程。"),
    ExternalReceiptWorkerLost => ("Launch management receipt lost; external client status is unknown. Check the external client.", "启动管理回执丢失，外部客户端状态未知；请在外部客户端检查。"),
    ExternalReceiptProcessRunning => ("The owned local external process is running; this does not establish remote connection or authentication.", "所持有的本地外部进程仍在运行；不代表远端已连接或认证。"),
    ExternalReceiptProcessCancelled => ("Only the owned local child was cancelled and reaped; handoff to an independent client may have occurred. Remote status is unknown.", "仅已取消并回收所持有的本地子进程；可能已交接到独立客户端，远端状态未知。"),
    ExternalReceiptHandoffPending => ("Handing off to the selected macOS external app; open has not yet returned a result.", "正在向所选 macOS 外部 App 交接；尚未得到 open 结果。"),
    ExternalReceiptHandoffSubmitted => ("open exited successfully and handoff was submitted; this does not establish app connection or authentication. Operate and close the external app itself.", "open 已正常退出，交接已提交；不代表 App 已连通或认证。请在外部 App 操作与关闭。"),
    ExternalReceiptHandoffUnknown => ("The owned open child was cancelled; handoff may already have happened. The entire Mac app is not terminated; check the external app.", "已取消所持有的 open 子进程；交接可能已发生。不会终止整个 Mac App，请在外部 App 检查。"),
    ExternalProbeWorkerFailed => ("Could not start client path probing; no external program started.", "无法启动客户端路径探测；没有启动任何外部程序。"),
    ExternalReviewRetired => ("Review expired; no external client started.", "审核已失效；未启动任何外部客户端。"),
    ExternalProbeLost => ("Path probe did not complete; not started.", "路径探测未完成；未启动。"),
    ExternalUnreviewablePath => ("Actual client path cannot be reviewed losslessly; not started.", "客户端实际路径无法无损审核；未启动。"),
    ExternalTemplateStale => ("Saved template changed or cannot be checked; external client not started. Choose again.", "保存模板已变化或不可核对；未启动外部客户端，请重新选择。"),
    ExternalSavedProbeFailed => ("Could not start client path probing; no program started.", "无法启动客户端路径探测；没有启动程序。"),
    ExternalHostPlaceholder => ("Hostname / IP (no username, URL, or port)", "主机名 / IP（不含用户名、URL 或端口）"),
    ExternalPortPlaceholder => ("Select protocol first", "先选择协议"),
    ExternalTitle => ("External remote desktop (experimental)", "外部远程桌面（实验性）"),
    ExternalScope => ("Starts only a locally installed external client explicitly selected here. No built-in RDP/VNC, terminal pane or SSH; no passwords/private keys/arbitrary command arguments or automatic fallback.", "只启动明确选择的本机外部客户端；不是内置 RDP/VNC、终端窗格或 SSH。无密码/私钥/任意命令参数，不自动回退。"),
    ExternalWorkerFailed => ("Could not create the background launch worker; not started.", "无法创建后台启动 worker；未启动。"),
    ExternalDismissUnknown => ("Acknowledge unknown status and close receipt", "确认状态未知并关闭记录"),
    ExternalDismissReceipt => ("Close launch receipt", "关闭启动记录"),
    ExternalCancelOwned => ("Cancel owned launcher/client process", "取消所持有的启动/客户端进程"),
    ExternalReviewWarning => ("Confirm the client source is trusted, its absolute path and target are correct. Authentication belongs to the external client. NexaTerm cannot verify that the remote session actually connected.", "请确认客户端来源可信、绝对路径及目标正确；认证由外部客户端负责。本应用无法验证远端是否真的连接。"),
    ExternalConfirmStart => ("Confirm and start this external client", "确认并启动此外部客户端"),
    ExternalEditReview => ("Revoke review and edit parameters", "撤销审核，修改参数"),
    ExternalChooseProtocol => ("Protocol (explicit runner selection still required)", "协议（必须再明确选择 runner）"),
    ExternalHostPort => ("Host / port", "主机 / 端口"),
    ExternalProbing => ("Probing known installation paths (no client is executed).", "正在探测固定安装路径（不会执行任何客户端）。"),
    ExternalPathPresent => ("Path exists; version/connectivity not verified", "路径存在，尚未验证版本/连通性"),
    ExternalPathAbsent => ("Not found / path cannot be fully reviewed", "未找到 / 路径不可完整审核"),
    ExternalChooseRunner => ("Choose this known type and path", "选择此已知类型及路径"),
    ExternalSavedRunnerUnavailable => ("The template-selected client is unavailable; no alternative client will be selected.", "模板指定的客户端不可用；不会改选其他客户端。"),
    ExternalNoRunner => ("No known runner path can be listed on this platform; no other program will be started.", "此平台没有可列出的已知 runner 路径；不会启动其他程序。"),
    ExternalTigerVerify => ("Manually verify this really is TigerVNC (not another program with the same name) and is one of the following versions. NexaTerm will not run --version automatically.", "请自行确认安装的确实是 TigerVNC（非其他同名程序），且版本为以下系列。本应用不会自动执行 --version。"),
    ExternalPrepare => ("Review target and external client", "审核目标与外部客户端"),
    ExternalCancelSetup => ("Cancel without starting", "取消，不启动"),
    ExternalPickTemplate => ("Choose a local RDP/VNC template", "选择本机 RDP/VNC 模板"),
    ExternalTemplateDirectory => ("Local external remote desktop templates (manage in Session templates)", "本机外部远程桌面模板（管理：会话模板）"),
    ExternalDetachTemplate => ("Detach template and return to manual configuration", "脱离模板，返回手工配置"),
    ExternalLoadingTemplates => ("Reading local templates…", "读取本机模板…"),
    ExternalTemplateFailed => ("Template expired or cannot be checked; client not started. Detach and select again.", "模板已失效或无法核对；未启动客户端。请脱离后重新选择。"),
    ExternalNoTemplates => ("No local RDP/VNC templates.", "没有本机 RDP/VNC 模板。"),
    ExternalSelectAtLaunch => ("Explicitly choose at launch", "启动时明确选择"),
    ExternalTemplateReviewWarning => ("Still explicitly choose the current trusted client, absolute path, and required version; no fallback when the preferred client is unavailable.", "仍须明确选择当前可信客户端、绝对路径及必要版本；偏好不可用时不回退。"),
    ExternalTemplateInvalid => ("Invalid template type; not started.", "模板类型无效；未启动。"),
    ExternalReviewedTarget => ("Reviewed target", "已审核目标"),
    ExternalReviewTarget => ("Review target", "审核目标"),
    ExternalProgramPath => ("Absolute executable", "绝对程序"),
    ExternalAppPath => ("Absolute app", "绝对 App"),
    ExternalTemplateLabel => ("Template", "模板"),
    ExternalRunnerPreference => ("Client preference", "客户端偏好"),
    ExternalSavedRdp => ("RDP (external)", "RDP（外部）"),
    ExternalSavedVnc => ("VNC (external)", "VNC（外部）"),

    StartupPolicyTitle => ("Workspace startup", "工作区启动"),
    StartupPolicySummary => ("Configure parked startup restore and optional persistent layout recording.", "设置启动停放布局恢复和可选持久布局记录。"),
    StartupPolicyRestore => ("Restore a parked workspace at next launch", "下次启动恢复断开的工作区"),
    StartupPolicyRisk => ("Only a complete current snapshot with unchanged saved SSH targets is restored. No connections, authentication, private-key reads, commands or old remote directories are restored automatically. Changed, omitted or unsupported tabs require manual review; current workspace is not changed.", "只恢复保存连接均已核对的完整当前 SSH 快照。不会自动连接、认证、读取私钥、执行命令或恢复旧远端目录。变化、省略或不支持的标签须手动审核；当前工作区不变。"),
    StartupPolicyDisk => ("Saved preference", "已保存的偏好"),
    StartupPolicyDraft => ("Draft (requires explicit save; restore applies next normal launch)", "草稿（须明确保存；恢复在下次普通启动生效）"),
    StartupPolicyRestoreOn => ("Restore disconnected panes", "恢复断开的窗格"),
    StartupPolicyRestoreOff => ("Manual review only (default)", "仅手动审核（默认）"),
    StartupPolicySave => ("Save workspace preferences", "保存工作区偏好"),
    StartupPolicyClose => ("Close (discard unsaved changes)", "关闭（放弃未保存修改）"),
    StartupPolicySaved => ("Preferences saved. Current layout is unchanged; prior persistent recorder stops new writes.", "偏好已保存；当前布局不变，旧持久记录器停止新写入。"),
    StartupPolicyUnavailable => ("Policy unavailable; original file retained. Reload, or close and reopen Preferences.", "无法读取策略；保留原文件。请重新读取，或关闭后重新打开偏好设置。"),
    StartupPolicyUnknown => ("Save not confirmed. Reload actual policy before changing it again; no automatic retry.", "保存未确认。重新读取实际策略后再修改；不会自动重试。"),
    StartupPolicyReloadRequired => ("Unconfirmed; reload actual policy", "未确认；须重新读取实际策略"),
    StartupPolicyRecord => ("Persistent workspace layout recording", "持久工作区布局记录"),
    StartupPolicyRecordRisk => ("Opt-in only. Starts after a successful nonempty current Save or exact parked startup restore. Changing this policy stops new writes under the previous revision; accepted writes may finish. Current-window session recording is independent. No automatic connection or credentials.", "仅主动启用。成功保存非空当前布局或精确恢复启动停放布局后才开始。修改此策略会停止旧版本授权的新写入；已接受的写入可能完成。本窗口单次记录独立。无自动连接或凭据。"),
    StartupPolicyRecordOn => ("Record layouts", "记录布局"),
    StartupPolicyRecordOff => ("Do not record layouts", "不记录布局"),
    RecorderArmRejected => ("Persistent recording was not armed: exact policy or layout is unavailable. No new write.", "未启用持久记录：精确策略或布局无法确认。未发起新写入。"),
    RecorderPolicyArmed => ("Persistent recording armed for this reviewed layout. No connections are started; layout only.", "已为审核通过的布局启用持久记录；不会发起连接。仅记录布局。"),
    RecorderSessionArmed => ("Saved layout and armed recording for this window only.", "已保存布局并启用仅本窗口自动记录。"),
    RecorderManualSaved => ("Saved current layout only; no credentials, remote paths, active sessions or transfers.", "已保存当前布局；不含凭据、远端路径、运行会话或传输。"),
    RecorderPolicyUnavailableAfterSave => ("Layout saved. Persistent recording policy could not be read; recording not armed.", "布局已保存。无法读取持久记录策略；未启用自动记录。"),
    RecorderStopPolicy => ("Stop this window's persistent recording", "停止本窗口持久记录"),
    RecorderStopSession => ("Stop this window's session recording", "停止本窗口单次记录"),
    RecorderWaiting => ("Waiting for accepted layout write; no new writes", "等待已接受的布局写入；不发起新写入"),
    RecorderStopped => ("Layout recording stopped; no new writes.", "已停止布局记录；不发起新写入。"),
    RecorderSaved => ("Automatic layout checkpoint confirmed.", "自动布局快照已确认保存。"),
    RecorderPolicyRejected => ("Recording stopped: policy changed or lock unavailable, no write admitted. Acknowledge and reload.", "已停止记录：策略已变化或锁不可用，未接受写入。请确认并重新读取。"),
    RecorderSnapshotRejected => ("Recording stopped: snapshot changed or unavailable, no write admitted. Acknowledge and reload.", "已停止记录：快照已变化或不可用，未接受写入。请确认并重新读取。"),
    RecorderUnknown => ("Recording stopped: write result unknown; may have saved. Acknowledge and reload; no retry.", "已停止记录：写入结果未知，可能已保存。请确认并重新读取；不重试。"),
    RecorderCaptureFailed => ("Recording stopped: current layout could not be captured. An accepted write may still finish.", "已停止记录：当前布局无法捕获；已接受的写入仍可能完成。"),
    RecorderPausedEmpty => ("Recording paused: no supported saved SSH layout; useful checkpoint retained.", "记录已暂停：无受支持的已保存 SSH 布局；保留原快照。"),
    RecorderResumed => ("Nonempty supported layout available; recording may resume under the same authority.", "已有非空受支持布局；可按原授权继续记录。"),
    RecorderAcknowledgeUnknown => ("Unknown write: acknowledge and reload", "写入未知：确认并重新读取"),
    RecorderAcknowledge => ("Acknowledge recording result and reload", "确认记录结果并重新读取"),
    RecorderReloaded => ("Recording result acknowledged and disk re-read; review snapshot before saving again. No automatic retry.", "已确认记录结果并重新读取磁盘；再次保存前请审核快照。无自动重试。"),
    RecorderReadFailed => ("Snapshot reload failed; recording result remains unresolved.", "重新读取快照失败；记录结果仍待确认。"),
    RecorderSaveCurrent => ("Confirm Save (arms recording if enabled in Preferences)", "确认保存（若偏好已启用则开始持久记录）"),
    RecorderSaveSession => ("Save and record this window only", "保存并仅记录本窗口"),
    FinalCloseTitle => ("Finish workspace snapshot before closing", "关闭前完成工作区快照"),
    FinalCloseWaiting => ("Waiting for accepted layout recording, then at most one final save. Please keep this window open; no new terminal or file actions.", "等待已接受的布局记录，随后最多执行一次最终保存。请保持窗口打开；不发起新的终端或文件操作。"),
    FinalCloseCheckpointRejected => ("Earlier checkpoint was not admitted. No final write started; return or explicitly leave without a confirmed snapshot.", "先前检查点未被接受。未发起最终写入；请返回，或明确选择无已确认快照关闭。"),
    FinalCloseCheckpointUnknown => ("Earlier checkpoint result is unknown; it may have saved. No automatic retry. Return or explicitly leave without a confirmed snapshot.", "先前检查点结果未知，可能已保存。不自动重试。请返回，或明确选择无已确认快照关闭。"),
    FinalCloseCaptureUnconfirmed => ("Earlier layout capture failed. No final write started; return or explicitly leave without a confirmed snapshot.", "先前布局捕获失败。未发起最终写入；请返回，或明确选择无已确认快照关闭。"),
    FinalCloseRejected => ("Final snapshot write was not admitted. Return or explicitly leave without a confirmed snapshot.", "最终快照写入未被接受。请返回，或明确选择无已确认快照关闭。"),
    FinalCloseUnknown => ("Final snapshot write result is unknown; it may have saved. No automatic retry.", "最终快照写入结果未知，可能已保存。不自动重试。"),
    FinalCloseReadback => ("Current disk snapshot could not be verified after recording. No confirmed final close.", "记录结束后无法核对磁盘当前快照；最终关闭未确认。"),
    FinalCloseReviewChanged => ("Window, layout, drafts, or close guards changed. Return and review again; previous consent cannot close this window.", "窗口、布局、草稿或关闭条件已变化。请返回重新审核；原确认不可关闭当前窗口。"),
    FinalCloseReturn => ("Return to workspace (recording stops)", "返回工作区（停止记录）"),
    FinalCloseLeaveUnconfirmed => ("Explicitly close without confirmed final snapshot", "明确关闭（无已确认最终快照）"),
    FinalCloseReturnedAfterReceipt => ("Close cancelled; a historical final capture was confirmed. Window remains open and recording stopped.", "关闭已取消；历史最终捕获已有确认回执。窗口仍打开，记录已停止。"),
    FinalCloseReturned => ("Close cancelled. Recording stopped; unresolved results require acknowledgement and reload.", "关闭已取消。记录已停止；未确认结果须确认并重新读取。"),
    StartupManualAvailable => ("A local workspace snapshot is available. Use Workspace snapshot to review manually.", "检测到本机工作区快照，请使用「工作区快照」手动审核后恢复。"),
    StartupReadFailed => ("Cannot read workspace snapshot; original retained", "无法读取工作区快照，保留原文件"),
    StartupNoCurrent => ("No current workspace snapshot to restore. Use Workspace snapshot for manual review.", "没有可恢复的当前工作区快照；可使用「工作区快照」手动审核。"),
    StartupEmpty => ("The current workspace snapshot is empty. No automatic fallback to a previous snapshot; use manual review.", "当前工作区快照为空。不会自动回退上一份；请手动审核。"),
    StartupOmitted => ("The current snapshot omits tabs. No partial automatic restore; use manual review.", "当前快照含省略标签，不自动部分恢复；请手动审核。"),
    StartupOldDirectory => ("The snapshot contains old remote directory metadata. Manual review required; no directory or connection restored.", "快照包含旧远端目录元数据，须手动审核；未恢复目录或连接。"),
    StartupOversize => ("The current snapshot exceeds the 20-pane automatic restore limit. Select complete tabs through manual review.", "当前快照超过自动恢复 20 窗格限制；请手动审核完整标签。"),
    StartupMissingCatalog => ("The connection catalog is missing. No panes restored; use manual review.", "连接库缺失；未恢复窗格，请手动审核。"),
    StartupChanged => ("One or more saved SSH targets changed or are unavailable. No automatic partial restore; use manual review.", "一个或多个保存的 SSH 目标已变更或不可用。不自动部分恢复；请手动审核。"),
    StartupRestoreFailed => ("Startup restore was not performed; original configuration retained. Use manual review", "启动恢复未执行，保留原配置；请手动审核"),
    StartupOwnerChanged => ("Workspace changed during startup review; no panes were created.", "启动审核期间工作区已变化；未创建窗格。"),
    StartupRestoredParked => ("Restored the reviewed workspace layout. All SSH panes remain disconnected; manually connect the selected pane.", "已恢复审核通过的工作区布局。所有 SSH 窗格仍断开；请选择窗格后手动连接。"),

    TransferSettings => ("File transfers", "文件传输"),
    TransferSettingsSummary => ("Set the global dispatch limit. Existing jobs finish without interruption.", "设置全局派发并发上限，已提交任务继续执行。"),
    TransferSettingsPolicy => ("1–10 concurrent submitted jobs across the workspace. One job per connection generation and direction; FIFO and pause remain enforced.", "工作区同时提交 1–10 项；每个连接代次、每个方向仍最多 1 项，保留 FIFO 与暂停规则。"),
    TransferSettingsRunning => ("Current dispatch limit", "当前派发上限"),
    TransferSettingsDisk => ("Saved dispatch limit", "已保存派发上限"),
    TransferSettingsDraft => ("Choose the new limit", "选择新上限"),
    TransferSettingsUnknown => ("Settings could not be saved or verified. The current dispatch limit is unchanged; reload before retrying.", "设置保存或核验未确认。当前派发上限不变，重新读取后再操作。"),
    TransferSettingsApplied => ("Saved. The next dispatch uses the new limit; accepted jobs are not cancelled.", "已保存，下一次派发使用新上限；不会取消已提交任务。"),
    ShellSetupCustomExecutable => ("Absolute path of a custom executable", "自选程序的绝对路径"),
    ShellSetupWorkingDirectory => ("Absolute local working-directory path", "本地工作目录的绝对路径"),
    ShellSetupTemplateUnavailable => ("Cannot read saved local templates; detected or custom executables are still selectable.", "无法读取本机保存模板；仍可选择已检测或自选程序。"),
    ShellSetupPriorProbeBusy => ("Previous local path verification is not finished; close and retry. No program started.", "之前的本地路径核对尚未结束；可关闭后重试，未启动程序。"),
    ShellSetupReviewRevoked => ("Review revoked; no program started.", "审核已撤销；尚未启动任何程序。"),
    ShellSetupProbeIncomplete => ("Path detection incomplete; no program started.", "路径探测未完成；未启动程序。"),
    ShellSetupProbeFailed => ("Cannot complete local path verification; no program started.", "无法完成本地路径核对；未启动程序。"),
    ShellSetupReviewStale => ("Original review expired; no program started.", "原审核已失效；未启动程序。"),
    ShellSetupArgPlaceholder => ("Independent argument; may explicitly be empty", "单独参数，可明确留空"),
    ShellSetupInvalidPathArgs => ("Paths or individual arguments invalid or beyond limits; no program started.", "路径或独立参数超限/无效；未启动程序。"),
    ShellSetupProbeStillRunning => ("Local path verification in progress; retry later. No program started.", "本地路径核对正在进行，请稍后重试；未启动程序。"),
    ShellSetupWaitingPicker => ("Waiting for system path selection; old review revoked.", "等待系统选择路径；旧审核已撤销。"),
    ShellSetupClosePicker => ("Close picker (no launch)", "关闭选择器（未启动）"),
    ShellSetupTitle => ("Select local Shell / program", "选择本地 Shell / 程序"),
    ShellSetupIntro => ("Only locating program paths, no program executed. Review each time and explicitly confirm in the actual pane.", "仅查找程序路径，未执行任何程序。每次必须核对并在实际窗格点击确认。"),
    ShellSetupDetecting => ("Locating local installations and saved templates…", "正在查找本机安装及保存模板…"),
    ShellSetupReviewEnvironment => ("View and review environment values for this launch", "查看并审核本次环境变量值"),
    ShellSetupParkPane => ("Create pane awaiting confirmation (no launch yet)", "创建待确认窗格（尚不启动）"),
    ShellSetupBackEdit => ("Back to edit", "返回修改"),
    ShellSetupDetectedPrograms => ("Detected programs", "已检测到的程序"),
    ShellSetupSavedTemplates => ("Saved local templates", "本机保存模板"),
    ShellSetupCustomProgram => ("Custom absolute executable path", "自选绝对路径程序"),
    ShellSetupChooseExecutable => ("Choose executable file…", "选择程序文件…"),
    ShellSetupChooseCwd => ("Choose working directory…", "选择工作目录…"),
    ShellSetupResetCwd => ("Restore template directory", "恢复使用模板目录"),
    ShellSetupOverrideCwd => ("Override working directory for this launch", "仅本次覆盖工作目录"),
    ShellSetupOneShotCwd => ("For this launch only; not saved to template.", "仅用于本次启动，不保存到模板。"),
    ShellSetupPickOneShotCwd => ("Choose working directory for this launch…", "选择本次工作目录…"),
    ShellSetupArgWarning => ("One independent argument per row; adding an empty row explicitly adds an empty argument. Do not enter passwords or tokens; nothing is saved.", "每行一个独立参数；明确添加空行即一个空参数。不要填写密码或令牌，不会保存。"),
    ShellSetupRemove => ("Remove", "删除"),
    ShellSetupAddArg => ("Add one argument", "添加一项参数"),
    ShellSetupCheckingPath => ("Verifying paths…", "正在核对路径…"),
    ShellSetupReviewExecutable => ("Review executable and arguments", "审核程序与参数"),
    ShellSetupClose => ("Close (no launch)", "关闭（未启动）"),
    ShellTemplateCreate => ("Create", "新增"),
    ShellTemplateEdit => ("Edit", "编辑"),
    ShellTemplateDuplicate => ("Duplicate", "复制"),
    ShellTemplateInvalidFields => ("Template fields invalid or beyond limits; nothing written.", "模板字段超限或无效；未写入。"),
    ShellTemplateReviewRevoked => ("Template review revoked; nothing written.", "模板审核已撤销；未写入。"),
    ShellTemplateSaved => ("Template write completed; no program started.", "模板写入已完成；没有启动程序。"),
    ShellTemplateStale => ("Template changed or write-locked; previous review not admitted. Reopen to read.", "模板已变化或处于写入锁定，未接纳旧审核；请重新打开读取。"),
    ShellTemplateUnknown => ("Write not confirmed and may have been written; reload and inspect, no automatic retry.", "写入未确认，可能已写入；请重新读取核对，不自动重试。"),
    ShellTemplateNotStarted => ("Cannot start local write task; nothing written.", "无法启动本地写入任务；未写入。"),
    ShellTemplateLabelPlaceholder => ("Local template name", "本机模板名称"),
    ShellTemplateExecutablePlaceholder => ("Absolute executable path", "程序绝对路径"),
    ShellTemplateCwdPlaceholder => ("Absolute working directory path", "工作目录绝对路径"),
    ShellTemplateArgPlaceholder => ("Independent argument; may explicitly be empty", "独立参数，可明确留空"),
    ShellTemplateOtherProbeBusy => ("Another local metadata check is in progress; retry later.", "其他本地元数据核对仍在进行；请稍后重试。"),
    ShellTemplateProbeIncomplete => ("Template verification task incomplete; nothing written.", "模板核对任务未完成；未写入。"),
    ShellTemplateReviewExpired => ("Old review expired; nothing written.", "旧审核已失效；未写入。"),
    ShellTemplateNameInvalid => ("Template name or reviewed fields invalid; nothing written.", "模板名称或审核字段无效；未写入。"),
    ShellTemplatePreviousProbe => ("Previous local verification is in progress; nothing written.", "之前的本地核对仍在进行；未写入。"),
    ShellTemplateReload => ("Close and reopen the selector to read the actual latest templates.", "请关闭后重新打开选择器，读取真实最新模板。"),
    ShellTemplateWriting => ("Writing local template… Do not close the window.", "正在写入本机模板…请勿关闭窗口。"),
    ShellTemplateAcknowledge => ("Receipt checked", "已核对回执"),
    ShellTemplateCreateButton => ("New template", "新建模板"),
    ShellTemplateEditButton => ("Edit template", "编辑模板"),
    ShellTemplateDuplicateButton => ("Duplicate template", "复制模板"),
    ShellTemplateDeleteButton => ("Delete template", "删除模板"),
    ShellTemplateDeleteReviewTitle => ("Confirm deletion of local template", "确认删除本机模板"),
    ShellTemplateDeleteWarning => ("Delete only this template record, not the executable, working directory or files. Running processes are not stopped.", "仅删除此模板记录，不删除程序、工作目录或文件，不停止已经运行的进程。"),
    ShellTemplateConfirmDelete => ("Confirm deleting this template", "确认删除此模板"),
    ShellTemplateSaveWithoutArgs => ("Save template (without arguments)", "保存模板（不保存参数）"),
    ShellTemplateSaveFixedArgs => ("Save template (fixed arguments)", "保存模板（固定参数）"),
    ShellTemplatePlaintextWarning => ("Optional: explicitly save all custom arguments above in plaintext to the local template. Arguments may include passwords, tokens or commands; do not save sensitive values. Not saved by default.", "可选：明确将上方全部自选参数明文保存到本机模板。参数可能包含密码、令牌或命令；不要保存敏感值。默认不保存。"),
    ShellTemplateConfirmPlaintext => ("Confirm saving the above arguments in plaintext", "确认明文保存上述参数"),
    ShellTemplateBackEdit => ("Back to edit", "返回修改"),
    ShellTemplateFieldName => ("Template name", "模板名称"),
    ShellTemplateChooseExecutable => ("Choose executable file…", "选择程序文件…"),
    ShellTemplateChooseCwd => ("Choose working directory…", "选择工作目录…"),
    ShellTemplatePriorPlaintextWarning => ("Original template contains plaintext arguments; not loaded or copied by default. Explicitly load to review each item.", "原模板有明文参数，默认不载入、不复制。可明确载入后逐项核对。"),
    ShellTemplateRevealPrior => ("Load old plaintext arguments for review", "载入旧明文参数以审核"),
    ShellTemplateArgWarning => ("Independent arguments, one input each; explicit empty row means empty argument.", "独立参数，每项单独输入；明确空行表示空参数。"),
    ShellTemplateRemove => ("Remove", "删除"),
    ShellTemplateAddArg => ("Add argument", "添加参数"),
    ShellTemplateCheckingPath => ("Verifying paths…", "正在核对路径…"),
    ShellTemplateReviewTemplate => ("Review template", "审核模板"),
    ShellTemplateCancel => ("Cancel and return (nothing written)", "取消并返回（未写入）"),
    ShellPathPickerBusy => ("Previous system path picker still running; complete or cancel it first.", "之前的系统路径选择仍在进行，请先完成或取消。"),
    ShellPathPickerWaiting => ("Waiting for system path selection; old review revoked, no program started.", "等待系统选择路径；旧审核已撤销，未启动程序。"),
    ShellPathPickExecutable => ("Select a local executable file", "选择本机程序文件"),
    ShellPathPickWorkingDirectory => ("Select local working directory", "选择本地工作目录"),
    ShellPathPickerFilled => ("Selected path entered; review again.", "已填入所选路径；请重新审核。"),
    ShellPathPickerCancelled => ("No path selected; old review revoked.", "未选择路径；旧审核已撤销。"),
    ShellPathPickerInvalid => ("Only a single displayable absolute local path is accepted; field unchanged.", "仅接受单个可显示的本地绝对路径；未修改字段。"),
    ShellEnvKeyPlaceholder => ("Variable name", "变量名"),
    ShellEnvValuePlaceholder => ("Value for this launch (may be empty)", "本次值（可为空）"),
    ShellEnvIntro => ("Environment overrides for this launch (optional; not saved and do not alter system environment)", "本次环境变量覆盖（可选；不会保存或改变系统环境）"),
    ShellEnvWarning => ("Environment variables affect program execution and can be read by child processes or the system. Do not enter passwords, tokens or other secrets; review exact values.", "环境变量会影响程序执行，可被子进程或系统读取。不要输入密码、令牌等秘密；请在审核时核对精确值。"),
    ShellEnvRemove => ("Remove", "删除"),
    ShellEnvAdd => ("Add environment variable", "添加环境变量"),
    ShellPaneWarning => ("The program may execute instructions in arguments, startup scripts or inherit local environment. Environment variables affect execution and can be read by child processes or the system. Do not enter passwords or tokens in arguments or variables. Program signature has not been verified.", "程序可能执行参数中的指令、启动脚本或继承本机环境；环境变量会影响程序执行并可能被子进程或系统读取。不要在参数或变量中填写密码或令牌。未校验程序签名。"),
    ShellPaneReviewCancelled => ("Local Shell review cancelled or layout invalid; not started. Select again.", "本地 Shell 审核已取消或布局失效；未启动，请重新选择。"),
    ShellPaneEnvReviewRequired => ("Explicitly view environment values in the current focused pane first; not started.", "请在当前聚焦窗格先明确查看本次环境值；未启动。"),
    ShellPaneTemplateChanged => ("Saved template changed or could not be verified; not started. Select again.", "保存模板已变化或无法核对；未启动，请重新选择。"),
    ShellPaneReviewRejected => ("Local Shell review not admitted; no automatic retry.", "本地 Shell 审核未获准；未自动重试。"),
    ShellPaneReviewPrompt => ("Review the complete executable, directory and each argument, then explicitly start this pane.", "核对完整程序、目录与各参数后再明确启动当前窗格。"),
    ShellPaneRevealEnvironment => ("View and review environment values for this launch", "查看并审核本次环境值"),

    MobaIndependentOnly => ("MobaXterm import drafts may only create independent direct connections.", "MobaXterm 导入草稿仅允许创建独立直连配置。"),
    MobaDirectSaveOnly => ("Import draft permits saving only a direct connection; no connection or other route configuration.", "导入草稿只允许仅保存直连配置；不会连接或设置其他路由。"),
    MobaAuthRequired => ("Explicitly select SSH authentication method.", "请明确选择 SSH 认证方式。"),
    MobaRenameRequired => ("Duplicate name or identical metadata detected; explicitly enter a different new connection name.", "检测到同名或相同元数据，请明确填写不同的新连接名称。"),
    MobaDraftTitle => ("MobaXterm single new draft (not saved)", "MobaXterm 单项新建草稿（未保存）"),
    MobaDraftRename => ("Source or existing configuration contains duplicate names or identical metadata; explicitly enter a different name.", "来源或现有配置存在同名/相同元数据，请明确填写不同的新名称。"),
    MobaDraftDuplicateTarget => ("Same target found; save only if a separate configuration is needed.", "已发现相同目标；仅在确实需要独立新配置时保存。"),
    MobaDraftKeyReference => ("Original record contains a private-key reference; original path will not be used. If choosing private-key authentication, enter the local key path again.", "原记录包含私钥引用；不会使用原路径。如果选择私钥认证，请重新填写本地私钥路径。"),
    MobaDraftTrust => ("Explicitly select authentication and obtain the SHA256 host fingerprint through a trusted independent channel.", "必须明确选择认证方式并从可信独立渠道获得 SHA256 主机指纹。"),
    MobaInvalidPath => ("Select an absolute, ordinary .mxtsessions or .ini file.", "请选择绝对普通 .mxtsessions 或 .ini 文件。"),
    MobaUnsafeFile => ("Symlinks, reparse points and special files are unsupported; select an ordinary file.", "不支持链接、重解析点或特殊文件，请选择普通文件。"),
    MobaFileUnavailable => ("Cannot safely read selected file.", "无法安全读取所选文件。"),
    MobaFileChanged => ("Selected file changed while reading; preview again.", "所选文件在读取时发生变化，请重新预览。"),
    MobaFileLimit => ("File exceeds preview resource limits; choose a smaller session export file.", "文件超出预览资源限制，请选择较小的会话导出文件。"),
    MobaInvalidEncoding => ("Invalid or unsupported file encoding.", "文件编码无效或不受支持。"),
    MobaNoSessions => ("No MobaXterm Bookmark sessions found.", "没有找到 MobaXterm Bookmark 会话。"),
    MobaSerial => ("Serial", "串口"),
    MobaUnknownProtocol => ("Unknown/other protocol", "未知/其他协议"),
    MobaWindows1252 => ("Windows-1252 compatibility decode", "Windows-1252 兼容解码"),
    MobaPossibleDuplicate => ("Possible duplicate target; review", "目标可能重复，需核对"),
    MobaDuplicateName => ("Duplicate name; rename required", "同名，必须改名"),
    MobaDuplicateMetadata => ("Identical connection metadata; rename required", "相同连接元数据，必须改名"),
    MobaInvalidRecord => ("Invalid record format", "记录格式无效"),
    MobaInvalidName => ("Invalid name", "名称无效"),
    MobaInvalidFolder => ("Invalid source folder label", "来源目录标签无效"),
    MobaInvalidHost => ("Invalid address", "地址无效"),
    MobaInvalidPort => ("Invalid port", "端口无效"),
    MobaInvalidUsername => ("Invalid username", "用户名无效"),
    MobaFieldLimit => ("Field exceeds limit", "字段超出限制"),
    MobaUnsupportedProtocol => ("This protocol is not supported by this import entry", "本导入入口暂不支持此协议"),
    MobaKeyNotImported => ("Original private-key path not imported", "原私钥路径未导入"),
    MobaDrivePlaceholder => ("Original path contains drive placeholder; not expanded", "原路径含盘符占位符，未展开"),
    MobaCommandNotImported => ("Original startup command not imported or executed", "原启动命令不导入或执行"),
    MobaGatewayBlocked => ("Original SSH jump/gateway not supported for import; direct connection blocked", "原 SSH 跳板/网关不支持导入，已阻止直连"),
    MobaProxyBlocked => ("Original proxy not supported for import; direct connection blocked", "原代理不支持导入，已阻止直连"),
    MobaX11NotImported => ("Original X11 forwarding not imported", "原 X11 转发不导入"),
    MobaUsernameRequired => ("SSH username required", "需填写 SSH 用户名"),
    MobaPinRequired => ("Trusted host fingerprint required", "需可信主机指纹"),
    MobaSelectAuth => ("Explicit authentication choice required", "需明确选择认证方式"),
    MobaSelectLocalKey => ("Select local key path again if using private-key authentication", "选择私钥时须重新指定本地路径"),
    MobaNetworkReview => ("This route requires manual review through the ordinary new-connection entry", "此路由需从普通新建入口手动审核"),
    MobaPreviewCancelled => ("Import preview cancelled; select file again.", "导入预览已取消；请重新选择文件。"),
    MobaDraftCancelled => ("Import draft cancelled; select file again.", "导入草稿已取消；请重新选择文件。"),
    MobaChooseFile => ("Select MobaXterm session export file (.mxtsessions/.ini)", "选择 MobaXterm 会话导出文件（.mxtsessions/.ini）"),
    MobaChooseFailed => ("Cannot choose a single session export file.", "无法选择单个会话导出文件。"),
    MobaRecheckFailed => ("Cannot recheck source file; preview again.", "无法再次核对来源文件，请重新预览。"),
    MobaSourceChanged => ("Source file or connection conflicts changed; preview again.", "来源文件或连接冲突已变化，请重新预览。"),
    MobaPreviewTitle => ("MobaXterm import preview", "MobaXterm 导入预览"),
    MobaCancel => ("Cancel", "取消"),
    MobaChoosing => ("Selecting and reading session file…", "选择并读取会话文件…"),
    MobaRechecking => ("Rechecking selected row and file digest…", "正在重新核对选中行与文件摘要…"),
    MobaReviewGuard => ("Generate one new draft at a time. No saving, connection or import of original authentication material; original folder is only a label. Entries with jump hosts or proxies cannot be directly imported.", "每次只生成一项新建草稿。不会保存、连接或导入原认证材料；原目录仅为标签。已配置跳板或代理的条目不可直接导入。"),
    MobaPreviousPage => ("Previous page", "上一页"),
    MobaNextPage => ("Next page", "下一页"),
    MobaNoName => ("No valid name", "无有效名称"),
    MobaMissingUser => ("Username required", "待填写用户"),
    MobaNeedsInput => ("More input needed", "需补充信息"),
    MobaRouteReview => ("Manual route review needed; cannot create draft", "需人工检查路由，不可生成草稿"),
    MobaUnsupported => ("Unsupported", "不支持"),
    MobaMalformed => ("Invalid record", "记录无效"),
    MobaCreateDraft => ("Create new draft", "生成新建草稿"),
    MobaImportButton => ("Import MobaXterm…", "MobaXterm 导入…"),

    PortableInvalidPath => ("Select an absolute, ordinary .nxpbackup file path.", "请选择绝对普通 .nxpbackup 文件路径。"),
    PortableUnsafeFile => ("Symlinks, reparse points and special files are rejected.", "拒绝链接、重解析点或特殊文件。"),
    PortableUnavailableFile => ("Cannot safely access the selected location.", "不能安全访问选择的位置。"),
    PortableChangedFile => ("Selected file or directory changed; select again.", "所选文件或目录已变化，请重新选择。"),
    PortableFileLimit => ("Encrypted file exceeds 4 MiB.", "加密文件超过 4 MiB 限制。"),
    PortableInvalidEnvelope => ("File is not a native encrypted backup.", "文件不符合原生加密备份格式。"),
    PortableOccupied => ("Destination exists; it will not be overwritten.", "目标已经存在；不会覆盖。"),
    PortableWriteUnknown => ("Write not fully confirmed; partial or complete ciphertext may remain. Inspect manually; no automatic deletion or retry.", "写入未获完整确认，可能有部分或完整密文残留；请手动核对，不自动删除或重试。"),
    PortableNeedV6 => ("Existing connection catalog requires separate explicit “Upgrade to V6 for metadata import/export” confirmation; no automatic upgrade.", "现有连接库须先单独确认“升级 V6 以便导入/导出资料”；不会自动升级。"),
    PortableStaleCatalog => ("Connection catalog changed; review again.", "连接库已变化；请重新审阅。"),
    AdvancedSshReviewWarning => ("Review the exact saved endpoint, proxy (if present), trusted fingerprint and all advanced options. No network before confirmation; no default fallback. Credentials are one attempt only.", "核对保存连接、代理（若有）、可信指纹和全部高级设置。确认前不连接；不回退旧设置；凭据仅单次使用。"),
    EphemeralProxyPreview => ("One-time advanced proxy settings · preview", "单次高级代理设置 · 预览"),
    EphemeralProxyReviewOnly => ("V6 catalog required. These settings are one-time only. Nothing is saved or connected in this review. Proxy credentials are sent before SSH pin verification; SSH credentials only after a fresh exact pin check.", "要求 V6 连接库。本次高级设置仅用于单次连接；本审核不保存或连接。代理凭据在 SSH 指纹验证前发送；SSH 凭据仅在重新验证精确指纹后发送。"),
    EphemeralProxyVerifyPreview => ("Verify exact catalog preview", "验证精确连接库预览"),
    EphemeralProxyVerifiedPreview => ("Catalog and runtime settings verified at review time. Opening the review pane is inert; separate confirmation and credential entry are required.", "审核时连接库及本次运行设置已验证。打开审核窗格不会连接；随后仍需单独确认及输入凭据。"),
    EphemeralProxyLaunchBlocked => ("Catalog and runtime settings verified at review time. Connection is not available until synchronous focus and credential-lifecycle validation is complete. No worker or credentials were started.", "审核时连接库及本次运行设置已验证。焦点与凭据生命周期的同步验证完成前暂不开放连接；未启动连接线程或读取凭据。"),
    EphemeralTransferNotDispatched => ("No credential handoff admitted", "尚未允许凭据交接"),
    EphemeralTransferProxyPossible => ("Proxy credentials may have been submitted; SSH authentication not admitted", "代理凭据可能已提交；尚未允许 SSH 认证"),
    EphemeralTransferSshPossible => ("Proxy credentials and SSH authentication may have been submitted", "代理凭据和 SSH 认证可能已提交"),
    EphemeralTransferRevoked => ("Review revoked; no replay", "审核已撤销，不重放"),
    EphemeralTransferReceipt => ("Conservative transfer receipt, not delivery confirmation", "保守交接回执，不代表送达确认"),
    EphemeralProxyOpenReview => ("Open one-time connection review", "打开单次连接审核"),
    EphemeralProxyPrepareCredentials => ("Confirm settings · prepare credentials (no network)", "确认本次设置 · 准备凭据（不连接）"),
    AdvancedSshReviewPin => ("Trusted SHA256 fingerprint", "可信 SHA256 主机指纹"),
    AdvancedSshEncoding => ("Terminal encoding", "终端编码"),
    AdvancedSshAuthMethod => ("Authentication", "认证"),
    AdvancedSshPrivateKey => ("Local private key", "本地私钥"),
    AdvancedSshPassword => ("One-time password", "单次密码"),
    AdvancedSshConnectTimeout => ("Connect timeout", "连接超时"),
    AdvancedSshAuthTimeout => ("Auth timeout", "认证超时"),
    AdvancedSshKeepalive => ("Keepalive", "保活间隔"),
    AdvancedSshReviewCancelled => ("Advanced SSH review cancelled or layout changed; choose the saved connection again.", "SSH 高级设置审核已取消或布局变化，请重新选择保存连接。"),
    AdvancedSshReviewRefused => ("Advanced SSH review refused; no ordinary connection or credential fallback.", "SSH 高级设置审核未通过；未尝试普通连接或凭据回退。"),
    AdvancedSshWaiting => ("Advanced SSH: awaiting explicit review", "SSH 高级设置：等待明确审核"),
    AdvancedSshClosed => ("Advanced SSH: closed or cancelled", "SSH 高级设置：已关闭或取消"),
    AdvancedSshConfirm => ("Confirm advanced SSH connection", "确认高级 SSH 连接"),
    AdvancedSshReconnect => ("Review and reconnect advanced SSH", "重新审核并连接高级 SSH"),
    AdvancedSshCancel => ("Cancel review", "取消审核"),
    AdvancedSshRawLog => ("Raw bytes (legacy encoding and ANSI controls; may end mid-character)", "原始字节（原编码与 ANSI 控制；可能在字符中间截止）"),
    AdvancedSshRawLogSelect => ("Explicitly select raw byte capture", "明确选择原始字节记录"),
    AdvancedSshRawLogStart => ("Confirm risks and start raw byte capture", "确认风险并开始原始字节记录"),
    AdvancedSshLegacyPolicy => ("Native legacy defaults (UTF-8, original combined startup deadline and keepalive).", "原生默认设置（UTF-8、原有合并启动超时和保活间隔）。"),
    AdvancedSshDuplicatePreserved => ("Duplicate preserves the source advanced options. Edit the independently saved copy to change them.", "复制时原样保留高级设置；独立保存后再编辑副本。"),
    AdvancedSshDirectOnly => ("Advanced settings require a saved SSH profile with direct or one no-auth proxy route, without jump or vault binding.", "高级设置仅支持保存直连 SSH 或单个无认证代理，不支持跳板、认证代理或凭据库绑定。"),
    AdvancedSshEnable => ("Enable advanced settings…", "启用高级设置…"),
    AdvancedSshEdit => ("Edit advanced settings…", "编辑高级设置…"),
    AdvancedSshDraftExplanation => ("Explicit options only. Apply affects this form draft; save separately. No connection test or network shown here.", "仅明确设置。应用只修改表单草稿，需另行保存；这里不测试连接或发出网络请求。"),
    AdvancedSshConnectRange => ("Connect timeout (1000–300000 ms)", "连接超时（1000–300000 ms）"),
    AdvancedSshAuthRange => ("Authentication timeout (1000–300000 ms)", "认证超时（1000–300000 ms）"),
    AdvancedSshKeepaliveRange => ("Keepalive (5000–600000 ms)", "保活间隔（5000–600000 ms）"),
    AdvancedSshEncodingUnsupported => ("ISO-2022-JP is not supported; no silent UTF-8 substitution.", "不支持 ISO-2022-JP；不会静默改用 UTF-8。"),
    AdvancedSshApply => ("Apply validated settings to draft", "应用已校验设置至草稿"),
    AdvancedSshResetExplicit => ("Explicitly reset to native legacy defaults", "明确恢复原生默认设置"),
    AdvancedSshDraftApplied => ("Advanced options applied to draft. Save to persist.", "高级设置已应用至草稿；保存后持久化。"),
    AdvancedSshDraftStale => ("Advanced settings edit scope changed; cancel this draft and reopen.", "高级设置编辑上下文已变化，请取消本次草稿并重新打开。"),
    AdvancedSshDraftReset => ("Draft reset to native defaults. Save to persist.", "草稿已恢复原生默认设置；保存后持久化。"),
    AdvancedSshMultiPaneUnsupported => ("Advanced SSH unavailable in this layout or batch; open a single reviewed tab instead.", "此布局或批量连接暂不支持 SSH 高级设置；请独立审核后打开单标签。"),
    AdvancedSshSavedPolicy => ("Advanced SSH", "SSH 高级设置"),
    PortableAdvancedConflict => ("Same endpoint/user has a different advanced SSH policy; import blocked.", "同一主机与用户存在不同 SSH 高级设置，禁止导入。"),
    PortableLegacyPolicy => ("Native legacy SSH policy (no explicit advanced options)", "原生默认 SSH 设置（无明确高级选项）"),
    PortableMetadataVersion => ("Portable metadata version", "便携元数据版本"),
    PortableAdvancedPreserved => ("Import preserves the exact reviewed advanced options. No connection starts.", "导入将原样保留已审核的高级设置，不会启动连接。"),
    PortableAdvancedUnsupported => ("Portable backup v1 cannot preserve advanced SSH settings; export selection refused.", "便携备份 v1 无法保留 SSH 高级设置，已拒绝本次导出选择。"),
    PortableUnsafeMetadata => ("Selected metadata includes unsupported fields or characters; adjust selection.", "选中元数据含不支持的字段或字符，请调整选择。"),
    PortableConflict => ("Name, target or fingerprint conflicts; review again.", "名称、目标或指纹存在冲突，请重新审阅。"),
    PortableTrustRequired => ("Independently confirm the exact trusted host fingerprint.", "需要独立确认准确的可信主机指纹。"),
    PortableAuthRequired => ("Explicit authentication choice and local private-key selection required.", "需要明确认证方式及本机私钥选择。"),
    PortableGroupConflict => ("Current group plan cannot be applied.", "当前分组方案不可应用。"),
    PortablePreferenceConflict => ("Existing appearance or recent-history settings cannot be overwritten.", "当前外观或最近记录设置不可覆盖。"),
    PortableExplicitNewCatalog => ("Explicit confirmation required to create a missing connection catalog.", "缺失连接库必须明确确认创建。"),
    PortableNothingSelected => ("No applicable content selected.", "没有选中可应用的内容。"),
    PortablePortableLimit => ("Portable configuration limits exceeded.", "超出便携配置限制。"),
    PortableUnprocessed => ("Portable configuration not processed; original connection catalog unchanged.", "便携配置未处理；原连接库保持不变。"),
    PortableRouteBlocked => ("Proxy/jump cannot be automatically imported", "代理/跳板无法自动导入"),
    PortableVaultBound => ("Vault binding requires independent local configuration", "凭据库绑定需本机独立配置"),
    PortableExistingExact => ("Identical configuration already exists", "已有完全相同配置"),
    PortableSameName => ("Duplicate name; choose an explicit new name", "同名，须明确新名称"),
    PortableSameTarget => ("Same target; independent confirmation required", "同目标，须独立确认"),
    PortableProtectedTarget => ("Target has a protected binding/route", "目标存在受保护绑定/路由"),
    PortableHostPinConflict => ("Target fingerprint conflict", "目标指纹冲突"),
    PortableSourceTargetDuplicate => ("Duplicate source target", "来源目标重复"),
    PortableSourcePinConflict => ("Source fingerprint conflict", "来源指纹冲突"),
    PortablePromptPassword => ("Enter password each time", "每次输入密码"),
    PortableChoosePrivateKey => ("Re-select local private key", "须本机重选私钥"),
    PortableVaultManualRebind => ("Vault binding, no automatic import", "凭据库绑定，不自动导入"),
    PortableDirect => ("Direct", "直连"),
    PortableProxyBlocked => ("Proxy, not imported", "代理，不导入"),
    PortableJumpBlocked => ("Jump host, not imported", "跳板，不导入"),
    PortableLight => ("Light", "浅色"),
    PortableDark => ("Dark", "深色"),
    PortableSystem => ("Follow system", "跟随系统"),
    PortableNone => ("None", "无"),
    PortableReviewRevoked => ("Encrypted backup review revoked; configuration not applied.", "加密备份审阅已撤销；未应用配置。"),
    PortableMcpWriteWait => ("MCP plaintext file is being written; wait for receipt.", "MCP 明文文件正在写入，请等待收据。"),
    PortableWriteWait => ("Encrypted file is being written; wait for explicit receipt.", "加密文件正在写入，请等待明确收据。"),
    PortableCancelled => ("Cancelled; configuration not applied.", "已取消；未应用配置。"),
    PortableNoDestination => ("No save location selected.", "未选择保存位置。"),
    PortableBackupPassword => ("Independent backup passphrase (at least 12 characters)", "独立备份口令（至少12字符）"),
    PortableRepeatPassword => ("Re-enter backup passphrase", "再次输入备份口令"),
    PortablePasswordInvalid => ("Backup passphrases must match and contain at least 12 characters; finish IME composition before confirming.", "备份口令须一致且至少12字符；结束输入法组合后确认。"),
    PortableEncrypting => ("Encrypting reviewed metadata; no file will be written.", "正在加密已审阅元数据；不会写文件。"),
    PortableEncryptFailed => ("Encryption incomplete; no file written.", "加密未完成，未写入任何文件。"),
    PortableChooseBackupFile => ("Select a native encrypted .nxpbackup file", "选择一个原生加密 .nxpbackup 文件"),
    PortableNoBackupFile => ("No encrypted file selected.", "未选择加密文件。"),
    PortableEnterBackupPassword => ("Enter the independent passphrase for this file", "输入此文件的独立备份口令"),
    PortableDecrypting => ("Authenticating and decrypting; no import or connection.", "正在认证解密；不会导入或连接。"),
    PortableDecryptFailed => ("Incorrect password, damaged ciphertext or unsupported version; configuration unchanged. Explicitly select a file again.", "密码错误、密文损坏或版本不支持；未改动配置，请明确重新选择文件。"),
    PortableCatalogUnavailable => ("Connection catalog unavailable.", "连接库不可用。"),
    PortableChooseKeyPath => ("Select local SSH private-key path (will not read it)", "选择本机 SSH 私钥路径（不会读取）"),
    PortableRowIncomplete => ("Supply a new name, independently verified exact fingerprint, authentication and duplicate-target confirmation.", "请补齐新名称、独立核验的精确指纹、认证和重复目标确认。"),
    PortableUngrouped => ("Ungrouped", "不分组"),
    PortableRestoreEmptyTree => ("Restore source group tree into empty catalog", "空库恢复源组树"),
    PortableKeepLocal => ("Keep local", "保留本地"),
    PortableCreateCatalog => ("Explicitly create a new catalog", "明确创建新库"),
    PortableExistingV6Cas => ("Existing V6 catalog CAS", "已存在 V6 库 CAS"),
    PortablePreparingImport => ("Building the local import plan; connection catalog not written.", "正在构建本地导入计划；未写入连接库。"),
    PortableApplyThemeRestart => ("Appearance applies after restart.", "重启后应用外观。"),
    VaultPairRecoveryWarning => ("Recovery of V6 saved credential bindings requires profiles.json and nexaterm-native-vault-v1.enc from the same quiescent state, and the ability to unlock. Save these files separately after exiting the application with no other writes; configuration or ordinary export alone cannot recover credentials. This operation creates no backup.", "以后若要恢复 V6 已绑定凭据，需要同一静止状态的 profiles.json、加密凭据库 nexaterm-native-vault-v1.enc 及解锁能力。请在退出应用、无其他写入时另存对应文件；仅配置或普通导出不能恢复凭据，本操作不创建备份。"),
    PortableUpgradeAction => ("Upgrade to V6 for metadata import/export", "升级 V6 以便导入/导出资料"),
    PortableUpgradeConfirm => ("Confirm independent upgrade to V6", "确认独立升级为 V6"),
    PortableUpgradeCatalogClosed => ("Connection catalog closed.", "连接库已关闭。"),
    PortableUpgradeReviewFailed => ("Cannot review upgrade.", "无法审阅升级。"),
    PortableUpgradeNotConfirmed => ("Upgrade not confirmed; review the current catalog again.", "升级未确认；请重新核对当前连接库。"),
    PortableUpgradeSuccess => ("Connection catalog explicitly upgraded to V6. No import, export or backup file write has occurred; select the desired operation again.", "连接库已明确升级为 V6。尚未导入、导出或写入备份文件，请重新选择所需操作。"),
    PortableUpgradeSnapshotWarning => ("Only the local catalog format changes from V5 to V6 (incompatible versions). Older V5 readers cannot open the upgraded catalog. Exit the application and separately save the current V5 file while no writes occur; an old snapshot excludes later changes.", "此操作仅将本机连接库格式从 V5 升级至 V6（版本不兼容）。旧 V5 读取器不能打开升级后的库；升级前可退出应用并在无写入时另存当前 V5 文件，旧快照不包含之后的改动。"),
    PortableUpgradeNoSideEffects => ("No credential binding or credential read, key read, file selection, import/export or network operation.", "不会创建凭据关联或读取凭据，不读取密钥、选择文件、执行导入/导出或联网。"),
    PortableUpgradeReselect => ("Cancellation leaves the catalog unchanged; after confirmation, explicitly select and review the desired operation again.", "取消不改连接库；确认后须重新选择并审阅所需操作。"),
    PortableMcpOffline => ("MCP offline snapshot", "MCP 离线快照"),
    McpLiveEntry => ("Manual local MCP", "MCP 本机服务（手动）"),
    McpLiveTitle => ("Manual loopback MCP", "手动回环 MCP 服务"),
    McpLiveIntro => ("Read-only selected connection metadata (ID, name, host, port, username, immediate group name and favorite state). No fingerprints, credentials, terminal data or SSH/SFTP tools. Local bearer access only, not process identity. No automatic start or persistent service.", "仅选中连接的 ID、名称、主机、端口、用户名、直接所属组名和收藏状态；不含指纹、凭据、终端数据或 SSH/SFTP 工具。仅本机令牌访问，客户端名称不证明进程身份。不自动启动或持久运行。"),
    McpLivePort => ("Numeric local port, 1–65535", "本机端口（1–65535）"),
    McpLiveRecipient => ("Intended local MCP client name", "明确的本机 MCP 客户端名称"),
    McpLiveReview => ("Review full metadata and endpoint", "审阅完整元数据及端点"),
    McpLiveConfirm => ("Confirm selected metadata and start", "确认上述元数据并启动"),
    McpLiveReviewWarning => ("Fixed 127.0.0.1, at most 10 minutes, immutable reviewed metadata. Changes are not imported. The exact saved catalog is rechecked before binding and disclosure. Only the reviewed generation may use its token.", "固定 127.0.0.1，最多10分钟；冻结已审阅元数据，不自动纳入后续修改。绑定前及令牌披露前重新核对已保存连接库，仅当前审阅代次有效。"),
    McpLiveSelectionInvalid => ("Select 1–64 valid SSH rows, a numeric port and a client name; finish input composition first.", "请明确选中1–64项有效 SSH 连接、数字端口及客户端名称，并先结束输入法组合。"),
    McpLiveCatalogStale => ("Saved catalog changed or cannot be verified; no new disclosure.", "已保存连接库变化或不可核对，未进行新的披露。"),
    McpLiveStarting => ("Checking exact catalog and binding; token not revealed.", "正在核对连接库并绑定；尚未披露令牌。"),
    McpLiveReady => ("Authenticated loopback listener ready; metadata-only.", "已就绪：认证回环监听，仅元数据。"),
    McpLiveClipboardWarning => ("Copying reveals the bearer to the system clipboard. Anyone with the bearer may read the selected metadata until revoked/expired. Copied data cannot be recalled. Choose raw bearer OR JSON config once per generation; rotate for a new token.", "复制将向系统剪贴板披露令牌。持有令牌者在撤销或到期前可访问选中元数据；已复制数据无法收回。每代只能选择复制原令牌或 JSON 配置一次，需新令牌请轮换。"),
    McpLiveCopy => ("Copy one-shot bearer", "明确复制本代令牌"),
    McpLiveCopied => ("Bearer submitted to system clipboard once; no client delivery confirmation.", "令牌已提交至系统剪贴板一次；未确认客户端收到。"),
    McpLiveConfigPreview => ("Streamable HTTP client JSON (placeholder only). Compatible client setup is manual; no SSE or stdio mode.", "Streamable HTTP 客户端 JSON（仅占位符预览）。请手工配置兼容客户端，不支持 SSE 或 stdio 模式。"),
    McpLiveCopyConfig => ("Copy one-shot client JSON with bearer", "明确复制含本代令牌的客户端 JSON"),
    McpLiveConfigCopied => ("Client JSON with bearer submitted to clipboard once; no client launch, file write or delivery confirmation.", "含令牌的客户端 JSON 已提交剪贴板一次；未启动客户端、写入配置文件或确认对方收到。"),
    McpLiveRotated => ("Old generation revoked; new token not revealed.", "旧代令牌及会话已撤销；新令牌尚未披露。"),
    McpLiveRotate => ("Rotate / revoke old token and session", "轮换并撤销旧令牌及会话"),
    McpLivePending => ("Waiting for exact current-generation receipt…", "等待当前代次的明确收据…"),
    McpLiveStop => ("Stop / revoke service", "停止并撤销服务"),
    McpLiveStopping => ("Stopping and joining the owned listener; wait for receipt.", "正在停止并等待所属监听任务退出，请等待明确收据。"),
    McpLiveCloseWait => ("Local MCP is stopping; wait for the worker to finish before closing.", "本机 MCP 正在停止，请等待所属工作器退出后关闭。"),
    McpLiveStopped => ("Listener stopped and joined; bearer revoked. Already copied data cannot be recalled.", "监听任务已停止并退出，令牌已撤销。已复制的数据无法收回。"),
    McpLiveStoppedStale => ("Saved catalog changed; listener stopped and joined, bearer revoked. No new disclosure.", "已保存连接库变化；监听任务已停止退出，令牌已撤销，未进行新披露。"),
    McpLiveLeaseExpired => ("Lease expired; listener stopped and joined, bearer revoked.", "授权到期，监听任务已停止退出，令牌已撤销。"),
    McpLiveWorkerFailure => ("Listener worker failed and joined; bearer revoked. No automatic restart.", "监听工作器异常并已退出，令牌已撤销；不会自动重启。"),

    McpLiveUnverified => ("Worker exited, but no verified listener-join receipt was obtained. Do not treat this as confirmed stop.", "工作器已退出，但未取得监听任务明确退出收据；不要视为已确认停止。"),
    McpLiveStartFailed => ("Start failed; no bearer was disclosed. No automatic retry.", "启动失败，未披露令牌；不会自动重试。"),
    McpLiveBindFailed => ("Exact local port could not be exclusively bound. No fallback port or bearer.", "精确本机端口无法独占绑定；未使用替代端口或披露令牌。"),
    McpLiveCancelled => ("Review/start cancelled; no bearer disclosed.", "已取消审阅或启动，未披露令牌。"),
    McpLiveUnavailable => ("The reviewed operation was not admitted; no new disclosure.", "审阅操作未被接收，未进行新的披露。"),
    McpLiveReceipt => ("Acknowledge receipt", "确认收据"),
    McpLiveScopeLost => ("Original view changed; stopping and discarding any late token receipt.", "原审阅界面已变化；正在停止并丢弃迟到令牌收据。"),

    PortableEncryptedBackup => ("Export encrypted connection metadata (no credentials)", "导出加密连接资料（不含凭据）"),
    PortableRestoreEncrypted => ("Import encrypted connection metadata (no credentials)", "导入加密连接资料（不含凭据）"),
    PortableWebDavRestore => ("WebDAV encrypted restore", "WebDAV 加密恢复"),
    PortablePreviousPage => ("Previous page", "上一页"),
    PortableNextPage => ("Next page", "下一页"),
    PortableTitle => ("Encrypted connection metadata backup", "加密连接元数据备份"),
    PortableCancel => ("Cancel", "取消"),
    PortableIntro => ("Portable connection metadata only; no SSH/API passwords, private-key files/paths, vault references or automatic connections. Native encrypted format is incompatible with older Tauri versions.", "仅便携连接元数据；不包含 SSH/API 密码、私钥文件/路径、Vault 引用或自动连接。原生加密格式不兼容旧版 Tauri。"),
    PortableChoosingFile => ("Selecting and reading a bounded ordinary ciphertext file…", "正在选择并读取有界普通密文文件…"),
    PortableWritingFile => ("Exclusively creating and verifying a new ciphertext file; wait for receipt.", "正在独占创建并校验新密文文件；请等待收据。"),
    PortableWriteReview => ("File not yet created. Create a new file only; reject existing destination. Failure may leave partial ciphertext; no automatic deletion or retry.", "尚未创建文件。仅创建新文件，目标存在即拒绝；失败可能留下部分密文，不自动删除或重试。"),
    PortableConfirmWrite => ("Confirm writing a new encrypted file", "确认写入新密文文件"),
    PortableIncludesAppearance => ("Includes explicitly selected appearance.", "含已明确选择的外观。"),
    PortableImportGuard => ("Existing configuration will not be overwritten; no private-key reads, commands or login. Reject if target catalog changes.", "现有配置不覆盖，不读取私钥、不执行命令、不登录。目标连接库变化即拒绝。"),
    PortableConfirmApply => ("Confirm one local configuration commit", "确认一次提交本地配置"),
    PortableDecryptReview => ("Authenticate and decrypt only this exact ciphertext snapshot; do not re-read the path or import automatically.", "仅将这一份已读取密文快照认证解密，不重新读取路径或自动导入。"),
    PortableAuthDecrypt => ("Authenticate, decrypt and review", "认证解密并审阅"),
    PortableSelectAll => ("Explicitly select all connections and groups", "明确选中全部连接和分组"),
    PortableIncludeDirOn => ("✓ Include remote initial directory", "✓ 包含远程初始目录"),
    PortableIncludeDirOff => ("□ Include remote initial directory", "□ 包含远程初始目录"),
    PortableIncludeThemeOn => ("✓ Include catalog appearance", "✓ 包含目录库外观"),
    PortableIncludeThemeOff => ("□ Include catalog appearance", "□ 包含目录库外观"),
    PortableIncludeRecentOn => ("✓ Include recent-history display count", "✓ 最近记录显示数量"),
    PortableIncludeRecentOff => ("□ Include recent-history display count", "□ 最近记录显示数量"),
    PortableReviewSelection => ("Review explicit selection", "审阅明确选择"),
    PortableEncryptionReview => ("The following metadata will be encrypted. Bindings and routes are non-restorable hints only; their credentials are never included.", "以下元数据会加密。绑定及路由仅为不可自动恢复提示，绝不包含其凭据。"),
    PortableAwaitPicker => ("Waiting for system selection…", "等待系统选择…"),
    PortableReviewChooseSave => ("Reviewed; choose a new save file", "已审阅；选择新的保存文件"),
    PortableReviewWebDav => ("Reviewed; set WebDAV encrypted-backup destination", "已审阅；设置 WebDAV 加密备份目标"),
    PortableStrongPassword => ("Use a strong independent passphrase. No recovery; do not reuse SSH, Vault or WebDAV passwords.", "使用独立强口令。无找回功能，不与 SSH/Vault/WebDAV 口令共用。"),
    PortableConfirmEncrypt => ("Confirm passphrase and encrypt in background", "确认口令并后台加密"),
    PortableDestinationChanged => ("Destination or passphrase input state changed; select again.", "保存目标或口令输入状态已变化，请重新选择。"),
    PortableImportReview => ("Only create new connections; block conflicts without automatic overwrite. Independently confirm trusted fingerprint, authentication and any required local key path for every row.", "仅创建新连接；阻止冲突不会自动覆盖。必须逐行独立确认可信主机指纹、认证和需要的本机私钥路径。"),
    PortableSelected => ("Selected", "已选"),
    PortableUnselected => ("Not selected", "未选"),
    PortableNotImportable => ("Cannot import", "不可导入"),
    PortableReviewRow => ("Review this connection", "审阅此连接"),
    PortableCancelSelection => ("Cancel selection", "取消选择"),
    PortableNoGroup => ("New records ungrouped", "新记录不分组"),
    PortableNewRoot => ("Create independent root group and source group tree", "新建独立根组及源分组树"),
    PortableRestoreEmpty => ("Restore source group tree only into an empty catalog", "仅在空连接库复原分组树"),
    PortableRootPlaceholder => ("Enter a new independent root group name; do not merge with existing groups.", "填写新的独立根组名称，不合并已有组。"),
    PortableApplyThemeOn => ("✓ Apply appearance settings", "✓ 应用外观设置"),
    PortableApplyThemeOff => ("□ Apply appearance settings", "□ 应用外观设置"),
    PortableApplyRecentOn => ("✓ Apply recent-history count", "✓ 应用最近记录数量"),
    PortableApplyRecentOff => ("□ Apply recent-history count", "□ 应用最近记录数量"),
    PortableCreateV5On => ("✓ Explicitly create missing catalog (V5)", "✓ 明确创建缺失连接库（V5）"),
    PortableCreateV5Off => ("□ Explicitly create missing catalog (V5)", "□ 明确创建缺失连接库（V5）"),
    PortablePrepareCommit => ("Prepare one local commit", "准备一次本地提交"),
    PortableNewName => ("New connection name", "新连接名称"),
    PortableIndependentPin => ("Independently verified SHA256 host fingerprint (not auto-filled)", "独立核验的 SHA256 主机指纹（不自动填入）"),
    PortableAuthAckOn => ("✓ Explicitly confirm this authentication method", "✓ 明确确认此认证方式"),
    PortableAuthAckOff => ("□ Explicitly confirm this authentication method", "□ 明确确认此认证方式"),
    PortableSelectLocalKey => ("Re-select local SSH private-key path", "重新选择本机 SSH 私钥路径"),
    PortableDuplicateAckOn => ("✓ A separate configuration for this target is needed", "✓ 确需同目标独立新配置"),
    PortableDuplicateAckOff => ("□ A separate configuration for this target is needed", "□ 确需同目标独立新配置"),
    PortableFavoriteOn => ("✓ Restore favorite", "✓ 恢复收藏标记"),
    PortableFavoriteOff => ("□ Restore favorite", "□ 恢复收藏标记"),
    PortableAddReviewed => ("Add to reviewed import selection", "加入已审阅导入选择"),
    PortableDiscardRow => ("Discard this row", "放弃此行"),
    DavAnonymous => ("Explicit anonymous access", "明确匿名"),
    DavCancelWait => ("Cancel request, wait for receipt", "取消请求，等待收据"),
    DavCancel => ("Cancel", "取消"),
    DavManifestPassword => ("Independent service password for this manifest GET", "本次 manifest GET 的独立服务密码"),
    DavNotAdmitted => ("Network task not admitted; no automatic retry.", "网络任务未获准启动；没有自动重试。"),
    DavConflict => ("Remote condition conflict (412); explicitly observe again; no retry.", "远端条件冲突（412），请明确重新观察；不重试。"),
    DavCredentialOwner => ("Wrong account or review scope; request not admitted.", "认证账号或本次审核范围错误；未通过请求准入。"),
    DavCancelledBeforeDispatch => ("Cancelled before request dispatch.", "请求发送前取消。"),
    DavCancelledPotentiallySent => ("Cancellation requested; network action may have been sent.", "已请求取消，网络动作可能已发出。"),
    DavTimedOut => ("Request timed out; remote state may have changed.", "请求超时，远端状态可能已改变。"),
    DavTransportFailure => ("Connection/response failure; remote state may have changed.", "连接/响应失败，远端状态可能已改变。"),
    DavHashMismatch => ("Ciphertext hash or length mismatch; stop.", "密文哈希或长度不一致，停止。"),
    DavInvalidEnvelope => ("Invalid remote ciphertext envelope; stop.", "远端密文封装无效，停止。"),
    DavStrongEtag => ("Remote manifest lacks exact strong ETag; rejected.", "远端 manifest 没有精确强 ETag，拒绝。"),
    DavInvalidManifest => ("Remote manifest protocol or format mismatch; rejected.", "远端 manifest 协议或格式不匹配，拒绝。"),
    DavInvalidTargetRequest => ("Remote target or request failed strict validation; stop.", "远端目标或请求未通过严格校验；停止。"),
    DavMissing => ("Missing", "缺失"),
    DavObservedMissing => ("Observed: manifest 404; first publish allows create-only.", "已观察：manifest 404；首次发布仅允许 create-only。"),
    DavAdmission => ("Admission", "准入"),
    DavCreateObject => ("Create object", "创建对象"),
    DavVerifyObject => ("Read-back verification", "读回校验"),
    DavCommitManifest => ("Commit manifest", "提交 manifest"),
    DavNotAttempted => ("Not attempted", "未尝试"),
    DavConditionRejected => ("Condition rejected", "条件拒绝"),
    DavMayHaveChanged => ("May have changed", "可能已改变"),
    DavCreatedReported => ("Server reported creation", "服务报告已创建"),
    DavVerified => ("Complete read-back verified", "完整读回已验证"),
    DavManifestMayHaveChanged => ("May have changed (explicitly observe again)", "可能已改变（明确重新观察）"),
    DavObserveNoReceipt => ("Observation worker gave no complete receipt; request may have been sent.", "观察工作线程未给出完整收据；请求可能已发出。"),
    DavDownloadNoReceipt => ("Download worker gave no complete receipt; no data imported.", "下载工作线程未给出完整收据；不导入任何数据。"),
    DavPublishNoReceipt => ("Publish worker gave no complete receipt; object/manifest state unknown. Explicitly observe again; no retry.", "发布工作线程未给出完整收据；对象/manifest 状态未知，需明确重新观察，不重试。"),
    DavCancellationRequested => ("Cancellation requested; wait for exact network receipt; do not retry.", "已请求取消；等待准确网络收据，不能重试。"),
    DavCancelled => ("Cancelled; local connection configuration not applied.", "已取消；未应用本地连接配置。"),
    DavCloseWait => ("Wait for or explicitly acknowledge WebDAV operation receipt before closing.", "请等待或明确确认 WebDAV 操作收据后关闭。"),
    DavObjectPutPassword => ("Independent input: create object PUT", "独立输入：创建对象 PUT"),
    DavVerifyGetPassword => ("Independent input: read-back object GET", "独立输入：读回对象 GET"),
    DavManifestPutPassword => ("Independent input: conditional manifest PUT", "独立输入：条件 manifest PUT"),
    DavNoRemoteBackup => ("Remote manifest missing; no encrypted backup to download.", "远端 manifest 缺失；没有可下载的加密备份。"),
    DavObjectGetPassword => ("Independent service password for this immutable object GET", "本次 immutable object GET 的独立服务密码"),
    DavObjectTargetInvalid => ("Observed manifest cannot produce an exact object target; not downloaded.", "已观察 manifest 不能生成精确对象目标；未下载。"),
    DavBackupPassword => ("Enter the independent encryption passphrase for this backup", "输入此备份的独立加密口令"),
    DavRuntimeUnavailable => ("Network runtime did not start; no request sent.", "网络运行时未启动；未发出请求。"),
    DavReadRevoked => ("Read result revoked; do not continue download, publish or import.", "读取结果已撤销；不继续下载、发布或导入。"),
    DavPublishStageMismatch => ("Publish receipt stage mismatch; no retry. Explicitly observe remote state.", "发布收据阶段不匹配；不重试，请明确观察远端状态。"),
    DavReviewRevoked => ("WebDAV review revoked; local connection configuration not applied.", "WebDAV 审阅已撤销；未应用本地连接配置。"),
    DavInvalidUrl => ("Invalid destination URL; HTTPS or explicit numeric-loopback HTTP only, without credentials, query or fragment.", "目标 URL 无效；仅 HTTPS 或明确数字回环 HTTP，不含凭据/查询/片段。"),
    DavEncryptPassword => ("Independent backup passphrase (at least 12 characters)", "独立备份口令（至少12字符）"),
    DavEncryptPasswordRepeat => ("Re-enter backup passphrase", "再次输入备份口令"),
    DavEncryptionFailed => ("Encryption not completed; no WebDAV request sent.", "加密未完成；未发送任何 WebDAV 请求。"),
    DavDecryptFailed => ("Incorrect password, damaged ciphertext or unsupported version; local catalog unchanged; no automatic redownload.", "密码错误、密文损坏或版本不支持；本地连接库未变，不自动重新下载。"),
    DavIntro => ("Independent WebDAV encrypted namespace. No automatic synchronization, directory creation, retry or credential storage. Server directory must already exist. Service password and backup passphrase are independent.", "WebDAV 独立加密命名空间。无自动同步、目录创建、重试或凭据保存；服务器目录须事先建立。服务密码与备份加密口令独立。"),
    DavReviewDestination => ("Explicit remote encrypted backup destination (no request sent)", "明确远端加密备份目标（未发送请求）"),
    DavReviewSource => ("Explicit remote restore source (no request sent)", "明确远端恢复来源（未发送请求）"),
    DavRootUrl => ("WebDAV root URL (HTTPS only; numeric-loopback HTTP for tests only)", "WebDAV 根 URL（仅 HTTPS；数字回环 HTTP 仅测试）"),
    DavCollection => ("Collection identifier: 1–64 bytes, lowercase letters, digits, - and _; not an arbitrary path", "collection 标识：1–64 字节，小写字母、数字、-、_；不是任意路径"),
    DavAnonymousOn => ("✓ Explicit anonymous access", "✓ 明确匿名"),
    DavAnonymousOff => ("□ Explicit anonymous access", "□ 明确匿名"),
    DavBasicUserPrompt => ("Explicit service username; each network operation requires separate password entry, never stored.", "明确服务用户名；密码将在各网络操作前分别输入，不保存。"),
    DavValidateReview => ("Validate target and review exact paths", "校验目标并审阅精确路径"),
    DavConfirmEncrypt => ("Confirm independent backup passphrase and encrypt in background", "确认独立备份口令并后台加密"),
    DavEncrypting => ("Encrypting reviewed metadata in background; no request sent.", "正在后台加密已审阅元数据；尚未发出请求。"),
    DavObserveImport => ("This step only reads remote manifest; no download or import.", "此步骤只读取远端 manifest，不下载或导入。"),
    DavConfirmManifestGet => ("Explicitly send one manifest GET", "明确发送一次 manifest GET"),
    DavDownloadReview => ("Download only the immutable ciphertext object from this exact observation; length and SHA256 must match exactly. No automatic import.", "只下载这次精确观察的不可变密文对象；长度和SHA256必须完全匹配。不是自动导入。"),
    DavAnonymousRequest => ("This request is explicitly anonymous.", "本次请求为明确匿名。"),
    DavConfirmDownload => ("Explicitly download this observed ciphertext", "明确下载此已观察密文"),
    DavNativeWriteDisabled => ("WebDAV v1 remote writing is disabled: some servers accept conflicting conditional requests, risking lost concurrent backups. Existing remote backups can still be restored; use local encrypted export for new backups.", "WebDAV v1 远端写入已禁用：部分服务器会接受相互冲突的条件请求，可能丢失并发备份。仍可恢复已有远端备份；新增备份请使用本地加密导出。"),
    DavPublishReview => ("Fixed order: request create-only object PUT, verify with complete GET, then send conditional manifest PUT. No cross-client atomicity guarantee. Keep old objects; no resend or deletion on conflict or unknown outcome.", "顺序固定：请求仅创建对象的 PUT、完整 GET 验证、最后发送条件 manifest PUT。不保证跨客户端原子性。旧对象保留；冲突或结果未知不重发、不删除。"),
    DavConfirmPublish => ("Explicitly publish this encrypted backup (conditional requests)", "明确发布该加密备份（条件请求）"),
    DavDownloading => ("Download immutable ciphertext GET", "下载不可变密文 GET"),
    DavPublishing => ("Conditional publish requests", "条件发布请求"),
    DavCancelledWait => ("Cancelled; wait for real receipt; no retry.", "已取消；等待真实收据，不会重试。"),
    DavRunningReviewed => ("Independent network worker executing explicitly reviewed operation; no automatic retry on failure.", "独立网络工作线程正在执行已明确审阅操作；失败不会自动重试。"),
    DavPublishRetention => ("Publish may have created an object or updated a pointer; retain the receipt even if window/pane changes.", "发布可能已创建对象或更新指针；即使窗口/窗格变化也保留收据。"),
    DavDecryptReview => ("Remote ciphertext transfer hash verified; content is not authenticated yet. Enter independent encryption passphrase; no service password required.", "远端密文传输哈希已验证，但内容仍未认证。请输入独立加密口令；不需要服务密码。"),
    DavConfirmDecrypt => ("Authenticate, decrypt and enter local difference review", "认证解密并进入本地差异审阅"),
    DavDecrypting => ("Authenticating and decrypting; no network requests or local configuration changes.", "正在认证解密；不会发出网络请求或应用连接配置。"),
    DavReceipt => ("WebDAV operation receipt", "WebDAV 操作收据"),
    DavAcknowledge => ("Explicitly acknowledge receipt", "明确确认已读收据"),
    DavInvalidTarget => ("Invalid target (will not send)", "目标无效（不会发送）"),
    DavAnonymousOperation => ("This operation is explicitly anonymous.", "本次操作明确匿名。"),
    DavServicePasswords => ("Enter separate one-time Basic service passwords for this operation. No copying, reuse, caching or fallback.", "分别输入本次一次性 Basic 服务密码；不会复制、复用、缓存或回退。"),

    Preferences => ("Preferences", "设置"),
    PreferencesPolicy => ("Choose a settings category. Opening a category does not start connections, access credentials or apply changes.", "请选择设置分类。打开分类不会启动连接、访问凭据或应用修改。"),
    PreferencesLanguage => ("Application language, with explicit save.", "界面语言，明确保存后生效。"),
    PreferencesShortcuts => ("Configure actual keyboard routes without changing terminal input or restarting.", "配置实际快捷键路由，不改变终端输入或重启。"),
    PreferencesDisplay => ("Global terminal display defaults for next launch. Per-pane live appearance remains in the terminal context menu.", "下次启动使用的全局终端显示默认值。窗格实时外观仍在终端右键菜单。"),
    PreferencesClose => ("Close Preferences", "关闭设置"),
    PreferencesExpired => ("Settings selection expired or the category is unavailable. Reopen Preferences.", "设置选择已失效或分类不可用，请重新打开设置。"),
    VaultReceiptMismatch => ("Operation receipt does not match; it may have committed. Lock requested; do not retry directly.", "操作回执不匹配，可能已提交；已请求锁定，请勿直接重试。"),
    VaultReceiptUnknown => ("Worker receipt type or credential revision does not match; outcome unknown. Do not retry directly.", "后台回执类型或凭据修订不匹配，结果未知，请勿直接重试。"),
    VaultRetiredCommitted => ("Operation committed but the original review was retired; this is not a current success. Acknowledge, then unlock again to inspect.", "本次操作已提交但原审核已退役，结果不会当作当前成功；请知悉后重新解锁检查。"),
    VaultRetiredResult => ("Result was retired; old metadata will not be displayed.", "本次结果已退役，不显示旧元数据。"),
    VaultMetadataRefreshed => ("Metadata refreshed.", "元数据已刷新。"),
    VaultUnexpectedBinding => ("Unexpected credential binding receipt; reload configuration explicitly. No automatic retry.", "未预期的凭据关联回执；请重新读取配置，不自动重试。"),
    VaultRekeyed => ("Master password changed and vault locked. Unlock again using the new password.", "主密码已更换，凭据库已锁定。请用新密码重新解锁。"),
    VaultCreated => ("Native vault created and unlocked.", "原生凭据库已创建并解锁。"),
    VaultUnlocked => ("Native vault unlocked.", "原生凭据库已解锁。"),
    VaultInserted => ("Credential added.", "凭据已录入。"),
    VaultReplaced => ("Credential replaced (new revision).", "凭据已替换（新修订）。"),
    VaultRemoved => ("Credential deleted.", "凭据已删除。"),
    VaultCompleted => ("Operation completed.", "操作已完成。"),
    VaultCancelledBeforeExecution => ("Operation was cancelled before execution. Waiting for lock receipt.", "操作在执行前已取消。等待锁定回执。"),
    VaultLockCommitted => ("Operation committed before cancellation/lock and cannot be undone; acknowledge, then unlock again to inspect.", "取消/锁定前操作已提交，不能撤回；请知悉后重新解锁检查。"),
    VaultRetiredUnconfirmed => ("Operation was retired without a successful commit receipt. No automatic retry.", "操作已退役，未收到提交成功回执；未自动重试。"),
    VaultWorkerUnknown => ("Worker stopped without a receipt; outcome unknown. Acknowledge and reopen the vault to inspect; do not retry directly.", "后台任务结束且没有回执；操作结果未知。请知悉后重新打开凭据库检查，勿直接重试。"),
    VaultSelectionChanged => ("Saved connection or credential changed; review again. Connection was not started.", "保存连接或凭据已变化，请重新审核；未启动连接。"),
    VaultReviewPane => ("Review the host, fingerprint and credential in the pane, then explicitly connect. This connection does not create or change a saved binding.", "核对窗格中的主机、指纹及凭据，再明确连接。本次连接不会创建或更改保存关联。"),
    VaultPaneRemoved => ("Vault pane was removed; authentication may have been sent. Acknowledge; do not retry directly.", "凭据库窗格已移除，认证可能已发出；请知悉，勿直接重试。"),
    VaultShellConfirmed => ("Credential login and remote shell were confirmed. Locking the vault now will not disconnect the authenticated terminal.", "本次凭据登录和远端 shell 已确认。现在锁定凭据库不会断开已认证终端。"),
    VaultShellUnconfirmed => ("Credential connection did not enter a shell; authentication may have been sent. Inspect the pane result and acknowledge; do not retry directly.", "本次凭据连接未进入 shell；认证可能已发出。请查看窗格结果并知悉，勿直接重试。"),
    VaultAuthCancelled => ("Credential review was cancelled; authentication was not started.", "凭据审核已取消，未启动认证。"),
    VaultWindowInactive => ("Window deactivated; inputs cleared and lock requested. Waiting for worker receipt.", "窗口已失活，已清空输入并请求锁定；等待后台回执。"),
    VaultLockRequested => ("Inputs cleared and lock requested; committed operations cannot be undone. Waiting for receipt.", "已清空输入并请求锁定；已提交操作不能撤回，等待回执。"),
    VaultBindingReloadRequired => ("Binding outcome requires reloading the actual connection configuration; old configuration cannot be used. You may also restart the application.", "关联结果需重新读取实际连接配置；不能回到旧配置。也可退出应用重新打开。"),
    VaultCloseWait => ("Wait for operation and lock receipts, then explicitly close. No automatic retry.", "请等待操作回执和锁定完成，再明确关闭；未自动重试。"),
    VaultWindowCloseWait => ("Vault is operating or locking. Wait for receipts before closing the window again.", "凭据库仍在操作或锁定中；请等待回执后再次关闭窗口。"),
    VaultAckBinding => ("Acknowledged. Explicitly reload the actual connection configuration. No automatic retry.", "已知悉。请明确重新读取实际连接配置；不会自动重试。"),
    VaultAckVault => ("Acknowledged. Explicitly unlock or refresh to inspect the actual state. No automatic retry.", "已知悉。请明确重新解锁/刷新检查实际状态；不会自动重试。"),
    VaultNewMaster => ("New master password", "新主密码"),
    VaultRepeatMaster => ("Re-enter master password", "再次输入主密码"),
    VaultMaster => ("Master password", "主密码"),
    VaultNewSecret => ("New credential value", "新凭据值"),
    VaultOldMaster => ("Old master password", "旧主密码"),
    VaultRepeatNewMaster => ("Re-enter new master password", "再次输入新主密码"),
    VaultNonsecretLabel => ("Label (not secret; do not enter a password)", "标签（非秘密，请勿填密码）"),
    VaultFocusLost => ("Review lost focus; inputs cleared. Choose again.", "审核失焦，输入已清空；请重新选择。"),
    VaultReviewCancelled => ("Review cancelled; inputs cleared.", "已取消审核，输入已清空。"),
    VaultReviewChanged => ("Review or focus changed; inputs cleared. Operation was not started.", "审核或焦点已变化，已清空输入；未启动操作。"),
    VaultInvalidInput => ("Invalid input, cleared. Secret: 1–4096 bytes; label: 1–128 bytes without control characters; new master password must be at least 12 characters and entries must match.", "输入无效，已清空。秘密值 1–4096 字节、标签 1–128 字节无控制字符，新主密码至少12字符且两次一致。"),
    VaultInitializing => ("Initializing native vault…", "初始化原生凭据库…"),
    VaultLocked => ("Locked", "已锁定"),
    VaultMetadataOnly => ("Unlocked (metadata only)", "已解锁（仅元数据）"),
    VaultLocking => ("Locking; waiting for worker receipt…", "锁定中，等待后台回执…"),
    VaultWorkerClosed => ("Worker not running", "后台未运行"),
    VaultTitle => ("Native vault", "原生凭据库"),
    VaultIntro => ("Independent local master-password vault. Does not read legacy/system keys or show secrets; only used for this direct SSH connection after explicit selection. New or changed master passwords must be at least 12 characters. Use a strong password; forgotten passwords cannot be recovered.", "独立本机主密码库；不读取旧版/系统密钥，不显示秘密，只在明确选择后用于本次直连 SSH。新建/更换主密码至少12字符，请使用强主密码，忘记无法找回。"),
    VaultBusy => ("Worker operation in progress. Cancellation/lock still requires an explicit receipt.", "后台操作中，取消/锁定后仍须等待明确回执。"),
    VaultLockCancel => ("Lock / cancel operation", "锁定／取消操作"),
    VaultClose => ("Close vault", "关闭凭据库"),
    VaultAcknowledge => ("Acknowledge (no automatic retry)", "已知悉（不自动重试）"),
    VaultFirstUse => ("Select Create for first use; select Unlock if a vault exists. Creating never overwrites an existing file.", "首次使用请选择创建；已有凭据库请选择解锁。创建不会覆盖现有文件。"),
    VaultCreate => ("Create", "创建"),
    VaultUnlock => ("Unlock", "解锁"),
    VaultRefreshMetadata => ("Refresh metadata", "刷新元数据"),
    VaultChangeMaster => ("Change master password", "更换主密码"),
    VaultEnterCredential => ("Add a credential (store by type; no host connection)", "录入新凭据（按类型保存，不连接任何主机）"),
    VaultCancelSelection => ("Cancel selection", "取消选择"),
    VaultReplace => ("Replace", "替换"),
    VaultOneShotSsh => ("One-shot SSH…", "本次SSH…"),
    VaultSaveBinding => ("Save binding…", "保存关联…"),
    VaultDelete => ("Delete…", "删除…"),
    VaultRekeyWarning => ("Automatically locks after successful change; explicitly unlock with the new master password.", "更换成功后自动锁定；须显式用新主密码解锁。"),
    VaultReplaceDeleteWarning => ("Explicitly replace or delete the selected revision. Old values are not shown; no automatic retry.", "明确替换或删除所选修订；不会显示旧值，不自动重试。"),
    VaultConfirm => ("Explicit confirmation", "明确确认"),
    VaultCancelClear => ("Cancel and clear", "取消并清空"),
    VaultSshPassword => ("SSH password", "SSH 密码"),
    VaultKeyPassphrase => ("Private key passphrase", "私钥口令"),
    VaultProxyUsername => ("Proxy username", "代理用户名"),
    VaultProxyPassword => ("Proxy password", "代理密码"),
    VaultReviewCreate => ("Create native master-password vault (no overwrite)", "创建原生主密码库（不覆盖）"),
    VaultReviewUnlock => ("Unlock once", "本次解锁"),
    VaultReviewInsert => ("Confirm adding a new credential", "确认录入新凭据"),
    VaultReviewReplace => ("Confirm replacing this credential revision", "确认替换此凭据修订"),
    VaultReviewDelete => ("Confirm deleting this credential revision (irreversible)", "确认删除此凭据修订（不可撤回）"),
    VaultReviewRekey => ("Confirm changing master password", "确认更换主密码"),
    VaultBindingReviewChanged => ("Connection configuration or credential review changed; nothing written. Select again.", "连接配置或凭据审核已变化，未写入；请重新选择。"),
    VaultBindingReviewCancelled => ("Review cancelled; connection configuration was not written.", "审核已取消，未写入连接配置。"),
    VaultBindingSelectionRetired => ("Credential selection was retired; nothing written. Unlock again and review.", "凭据选择已退役，未写入；请重新解锁审核。"),
    VaultRevisionExhausted => ("Configuration revision exhausted; nothing written.", "配置修订号已耗尽，未写入。"),
    VaultBindingBusy => ("Saving binding in background; lock/close must wait for an explicit receipt.", "后台保存关联中；锁定/关闭需等待明确回执。"),
    VaultBindingReloaded => ("Current connection configuration reloaded. This does not establish prior operation success; no automatic retry.", "已重新读取当前连接配置；不据此声称先前操作成功，不会自动重试。"),
    VaultBindingCancelled => ("Binding review cancelled; no committed receipt received.", "关联审核已取消，未收到已提交回执。"),
    VaultBindingRetired => ("Binding committed but review was retired. Acknowledge and explicitly reload actual configuration; no automatic retry.", "关联已提交但审核已退役；请知悉并明确重新读取实际配置，不自动重试。"),
    VaultBindingUnknown => ("Binding receipt unknown or mismatched. Acknowledge and explicitly reload actual configuration; do not retry directly.", "关联回执未知或不匹配；请知悉并明确重新读取实际配置，勿直接重试。"),
    VaultBindingsTitle => ("Saved SSH credential bindings", "保存的 SSH 凭据关联"),
    VaultBindingsIntro => ("Only exact credential ID/revision is stored; every login still requires unlock and explicit review. Never silently switch to a new credential or ordinary password.", "仅保存精确凭据 ID/修订；每次登录仍需解锁并明确审核，不会静默改用新凭据或普通密码。"),
    VaultBindingReloadWarning => ("Actual connection configuration must be reloaded; old configuration cannot be used. You may also restart the application.", "需要重新读取实际连接配置；不能继续使用旧配置。可退出并重新打开应用。"),
    VaultReloadActual => ("Reload actual connection configuration", "重新读取实际连接配置"),
    VaultReloadConfig => ("Reload connection configuration", "重新读取连接配置"),
    VaultV5Warning => ("Still V5. Saved bindings require explicit upgrade; older applications cannot read V6. Save a separate pre-upgrade V5 snapshot while there are no writes; rollback excludes subsequent changes.", "当前仍为 V5。只有明确升级才启用保存关联；旧版本应用不能读取 V6。如需回退，请在无写入时另存升级前的 V5 配置；回退不包含升级后的更改。"),
    VaultReviewV6 => ("Review enabling V6…", "审核启用 V6…"),
    VaultV6Eligibility => ("First save at least one direct SSH password connection; empty configuration, private-key or proxy connections will not be migrated.", "先保存至少一个直连 SSH 密码连接；不会迁移空配置或私钥/代理连接。"),
    VaultReferenceUnverified => ("Unverified (locked or metadata not refreshed)", "未核验（未解锁或元数据未刷新）"),
    VaultReferencePresent => ("Current metadata contains this exact reference (reverified at login)", "当前元数据列表含此精确引用（登录时仍重新核验）"),
    VaultReferenceMissing => ("Current metadata lacks this reference (possibly replaced/deleted or a different vault); explicitly rebind or unbind", "当前元数据列表无此引用（可能已替换/删除或不同凭据库）；必须明确换绑或解绑"),
    VaultReviewBoundLogin => ("Review this bound connection…", "审核本次已绑定连接…"),
    VaultUnbind => ("Remove binding…", "解除关联…"),
    VaultPreviousPage => ("Previous page", "上一页"),
    VaultNextPage => ("Next page", "下一页"),
    VaultNoEligible => ("No eligible saved direct password connection.", "无可关联的保存直连密码连接。"),
    VaultBindingReview => ("Explicit review (nothing written yet)", "明确审核（尚未写入）"),
    VaultNoOldReference => ("Previous binding: none", "原关联：无"),
    VaultSaveReferenceWarning => ("Store only the exact reference; no authentication or connection. Future use requires unlock and explicit review of this host. Recovery requires matching configuration and encrypted vault from the same quiescent state, and the ability to unlock; configuration or ordinary export alone is insufficient.", "只保存精确引用，不认证、不连接；以后必须解锁并明确核对此主机。恢复关联需同一静止状态的配置和加密凭据库及解锁能力；仅配置或普通导出不足。"),
    VaultConfirmBindingWrite => ("Confirm this write", "确认此项写入"),
    VaultCancelBindingReview => ("Cancel review", "取消审核"),

    ForwardActive => ("Active", "在途"),
    ForwardCompleted => ("Completed", "完成"),
    ForwardTasksReceipts => ("Tasks and receipts", "任务与回执"),
    ForwardNewAttemptFrom => ("New independent attempt (source)", "新建独立尝试（来源）"),
    MacroReplayStopped => ("Playback stopped", "回放停止"),
    MacroChannelNotExecution => ("Channel acceptance does not mean remote command execution succeeded.", "通道接受不代表远端命令执行成功。"),
    MacroDelay => ("Delay", "延迟"),
    MacroSendOnce => ("One send, append CR", "一次发送，追加 CR"),
    MacroWait => ("Wait", "等待"),
    DisplayMeasuredGrid => ("verified logical grid", "实测逻辑网格"),
    DisplayNominalGrid => ("nominal grid; measured on launch when available", "名义网格；启动时可用则实测"),
    DisplayUnverifiedFont => ("font measurement unavailable; legacy nominal fallback", "字体测量不可用；沿用旧名义网格"),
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
    DisplayCursorPolicy => ("Default cursor shape (remote control may override or hide it)", "默认光标形状（远端控制仍可覆盖或隐藏）"),
    DisplayBlink => ("Default cursor blinking (remote control may override it)", "默认光标闪烁（远端控制仍可覆盖）"),
    DisplayBlinkOn => ("Blink", "闪烁"),
    DisplayBlinkOff => ("Static", "静态"),
    DisplayPaneFontPolicy => ("Font size (12–16 px) changes only this connected pane and reflows its grid, preserving the connection. The selected installed face is measured again. Apply font geometry separately from colors/cursor; reconnect restores startup defaults.", "字号（12–16 px）仅修改当前已连接窗格并重新排布网格，保留连接；重新测量已选的安装字体。与配色／光标分开应用，重连恢复启动默认。"),
    DisplayPaneFontUnavailable => ("Live font family/size unavailable until this pane has an exact measured visible grid.", "当前窗格尚无准确的可见实测网格，暂不可实时改字体／字号。"),
    DisplayPaneFontApply => ("Apply pane font", "应用本窗格字体"),
    DisplayPaneFamily => ("Verified installed family", "已验证的安装字体"),
    DisplayPaneFamilyPolicy => ("Bounded installed mono-family choices; change family at the current size, then reopen to change size. ASCII monospace is verified; other glyphs can use platform fallback. Reconnect restores startup defaults.", "已安装等宽字体的有界候选；在当前字号切换字体，再重新审核字号。已验证 ASCII 等宽；其他字形可使用平台回退。重连恢复启动默认。"),
    DisplayPaneFontPending => ("Waiting for exact pane resize and visible frame…", "等待本窗格准确尺寸处理和可见画面…"),
    DisplayPaneFontApplied => ("Verified resized pane frame; connection preserved. Remote protocol delivery is not a remote acknowledgement.", "已验证本窗格尺寸画面，连接保持。协议发送不代表远端确认。"),
    DisplayPaneFontUncertain => ("Pane geometry review changed or exact visible frame was not verified. Inspect current font and size; no automatic retry.", "窗格布局审核已变化或未验证准确可见画面。请检查当前字体及字号，不会自动重试。"),
    DisplayPaneFontRejected => ("Live font request not admitted; reopen the review.", "实时字体请求未获准；请重新打开审核。"),
    DisplayPaneBlinkPolicy => ("Changes only this pane's palette and default cursor shape/blink. Remote overrides take priority. Preserves content, history, connection, font and size; reconnect restores launch defaults.", "仅修改当前窗格配色、默认光标形状和闪烁，远端显式覆盖优先。保留内容、历史、连接、字体及尺寸；重连恢复本次启动默认值。"),
    DisplayDirtyClose => ("Unsaved display settings. Save or explicitly cancel before closing window.", "存在未保存的显示设置。请保存或明确取消后关闭窗口。"),
    DisplayDirtySuffix => (" · Unsaved changes", " · 有未保存修改"),
    DisplayDiscardClose => ("Close (discard unsaved changes)", "关闭（放弃未保存修改）"),
    DisplayDiskReadFailed => ("Disk settings: read failed", "磁盘设置：读取失败"),
    DisplayFontSize => ("Font size (px)", "字号（px）"),
    DisplayNative => ("Native preview default", "原生预览默认"),
    DisplayPolicy => ("This page changes global terminal display for next launch only. Current connections are not disconnected, rearranged or cleared. On launch, an installed monospace font is verified; otherwise the legacy nominal grid is used. A verified live pane can change its size separately; family changes require startup selection.", "本页仅修改下次启动的全局终端显示，不会断开、重排或清除当前连接。启动时验证本机等宽字体，无法验证则沿用旧名义网格。已验证的实时窗格可单独调整字号；字体族仍由启动选择。"),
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
    HistoryNewSnippetPolicy => ("New local plaintext draft only. Enter a name and explicitly Save; no previous recipient, CR, copying or sending. Do not save passwords or tokens.", "仅创建新的本地明文草稿。请填写名称并明确保存；不继承历史目标、不追加回车、不复制或发送。不要保存密码或令牌。"),
    HistoryNewSnippetTooLong => ("This history command exceeds the snippet limit. No truncation.", "此历史命令超出片段长度上限；不会截断。"),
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
    AiSuggestionTitle => ("Untrusted command candidates", "未验证命令候选"),
    AiSuggestionIntro => ("Only completed replies with closed, explicit single-line shell fences. No script flattening, execution, automatic API call or command-library write. Local flags are heuristic; absence of warnings is not proof of safety.", "仅完整回复中的明确闭合单行 Shell 代码块。不拆拼脚本、不执行、不自动调用 API、不写入命令库。本地风险提示为启发式；未发现风险不代表安全。"),
    AiSuggestionOmitted => ("Other blocks may be omitted for unsupported syntax/dialect, incompleteness, size, duplicate, invisible/control characters or potential credentials. Original reply remains untrusted.", "不支持的语法/终端类型、未闭合、多行、超限、重复、不可见/控制字符或疑似凭据的内容会被省略。原始回复仍未经验证。"),
    AiSuggestionReview => ("Review candidate", "审阅候选"),
    AiSuggestionCopy => ("Explicitly copy reviewed candidate", "明确复制已审阅候选"),
    AiSuggestionSender => ("Open command sender draft; clear this AI result", "打开命令发送草稿并清除此 AI 回执"),
    AiSuggestionSenderWarning => ("This opens a fresh local draft for the original connected SSH pane only, with no target selected. On successful opening, this completed AI result is explicitly cleared and the AI panel closes. Save the conversation separately first if needed. No sending or history write; independently select, edit, review and confirm in the sender.", "仅为原已连接 SSH 窗格打开新本地草稿，目标不预选。成功打开后明确清除此已完成 AI 回执并关闭 AI 面板；如需保留会话，请先单独保存。不发送、不写历史；须在发送台独立选择、编辑、审核及确认。"),
    AiSuggestionSenderFailed => ("New sender draft was not opened; the AI result is retained. Review the candidate again.", "未打开新发送草稿；原 AI 回执保留，请重新审阅候选。"),
    AiSuggestionSnippet => ("Open new snippet draft; clear this AI result", "打开新命令片段草稿并清除此 AI 回执"),
    AiSuggestionSnippetWarning => ("Opens a new local snippet editor only, with no title, metadata or send target. On successful opening the completed AI result is explicitly cleared; save the conversation separately first if needed. No snippet is stored until you explicitly Save. Never paste secrets; local checks are limited.", "仅打开新本地命令片段编辑器，标题、元数据及发送目标均为空。成功打开后明确清除此已完成 AI 回执；需要时先另存会话。明确保存前不会写入片段。请勿输入秘密，检测能力有限。"),
    AiSuggestionSnippetFailed => ("New snippet draft was not opened; the AI result is retained. Review the candidate again.", "未打开新片段草稿；原 AI 回执保留，请重新审阅候选。"),
    AiSuggestionSnippetEditor => ("AI-origin draft · review the exact text and enter your own metadata. Save creates one local snippet only. No send target or command history in this presentation.", "AI 来源草稿 · 核对精确文本，自行填写元数据。保存仅新建一个本地片段；本界面无发送目标和命令历史。"),
    AiSuggestionSnippetInvalid => ("AI-origin command must remain an eligible single line without detected sensitive text. Draft retained; nothing saved.", "AI 来源命令须保持合规单行并且无已检测到的敏感文本。草稿保留，未保存。"),
    AiSenderDraftNotice => ("AI-origin local draft, original pane only. No target was preselected; independently review current text. History is disabled for this draft, including after edits. Possible credentials and unsupported command text are refused.", "AI 来源本地草稿，仅限原窗格。未预选目标，请独立核对当前文本。此草稿及其编辑均禁用历史记录；疑似凭据及不支持的命令文本均拒绝。"),

    AiSuggestionCancel => ("Cancel candidate review", "取消候选审阅"),
    AiSuggestionCopied => ("Reviewed candidate submitted to system clipboard once. Nothing was sent to a terminal.", "已审阅候选已提交至系统剪贴板一次。未向终端发送任何内容。"),
    AiSuggestionStale => ("Original result or terminal/view changed; candidate action unavailable.", "原始结果或终端/界面已变化；候选操作不可用。"),
    AiSuggestionCopyWarning => ("Exact text below, still untrusted. Copying exposes it to the system clipboard; manually review before any use. No terminal execution or transmission.", "下方是精确原文，仍未经验证。复制将内容交给系统剪贴板；实际使用前请人工核对。不会执行或发送到终端。"),
    AiSuggestionNoFlags => ("No specific local flag matched; risk remains unknown.", "未匹配特定本地风险规则；风险仍未知。"),
    AiSuggestionDeletion => ("Possible deletion", "可能删除数据"),
    AiSuggestionDisk => ("Possible disk/device write", "可能写入磁盘或设备"),
    AiSuggestionDownload => ("Downloads and executes script", "下载并执行脚本"),
    AiSuggestionPower => ("Possible shutdown/reboot", "可能关机或重启"),
    AiSuggestionNetwork => ("Possible network/service change", "可能改变网络或服务"),
    AiSuggestionPermission => ("Possible permission/auth change", "可能改变权限或认证"),
    AiSuggestionComposition => ("Shell composition/redirection", "包含 Shell 组合或重定向"),
    AiSuggestionMutation => ("Possible file/system modification", "可能修改文件或系统"),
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
    DockerPolicy => ("Remote Linux rootful unix:///var/run/docker.sock only; rootless, no permissions, no Docker and jump routes are unsupported. No escalation, fallback or retry. Inventory is read-only; container operations need a fresh inventory and explicit review followed by confirmation.", "仅远端 Linux rootful unix:///var/run/docker.sock；rootless/无权限/无 Docker/跳板路线不支持。不提权、不回退、不重试。库存为只读；容器操作需要新库存、明确审核及再次确认。"),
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
    MixedPaneA => ("Pane A · ", "窗格 A · "),
    MixedPaneB => ("Pane B · ", "窗格 B · "),
    MixedPaneC => ("Pane C · ", "窗格 C · "),
    MixedPaneD => ("Pane D · ", "窗格 D · "),
    MixedPairTitle => ("Two SSH panes · Independent review", "双窗格 SSH · 独立审核"),
    MixedQuadTitle => ("Four SSH panes · Independent review", "四窗格 SSH · 独立审核"),
    MixedOpenPair => ("Open pair (review each pane)", "打开双窗格（分别审核）"),
    MixedOpenQuad => ("Open quad (review each pane)", "打开四窗格（分别审核）"),
    MixedAdvancedBadge => ("Advanced SSH (separate review)", "高级 SSH（独立审核）"),
    MixedConnectCurrentPane => ("Review and connect this pane", "审核并连接此窗格"),
    MixedIndependentReview => ("Only this pane connects; other panes remain independent and each requires its own review.", "仅连接当前窗格；其他窗格保持独立，均须单独审核。"),
    MixedWaiting => ("SSH: pane awaits independent review", "SSH：混合窗格等待独立审核"),
    MixedLayoutChanged => ("Mixed panes or layout changed; review again.", "混合窗格或布局已变化，请重新审核。"),
    MixedLayoutUnavailable => ("Current layout is unavailable; select again.", "当前布局不可用，请重新选择。"),
    MixedPairRequired => ("Mixed pair review requires exactly two panes.", "仅支持双窗格混合审核。"),
    MixedQuadRequired => ("Mixed quad review requires exactly four panes.", "仅支持四窗格混合审核。"),
    MixedReviewIdentityChanged => ("Mixed pane order or review identity changed.", "混合窗格顺序或审核身份已变化。"),
    MixedPrepareFailed => ("Could not prepare mixed SSH panes. Select and review again. Details", "无法准备混合 SSH 窗格，请重新选择并审核。详情"),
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
    AdvancedTestNoTerminal => ("Advanced test uses applied timing; no terminal or encoding test.", "高级连接测试使用已应用的超时设置；不打开终端或测试编码。"),
    AdvancedTestConnectTimedOut => ("Connect/handshake timed out; no SSH authentication started.", "连接或握手超时，未启动 SSH 认证。"),
    AdvancedTestAuthTimedOutBefore => ("Authentication timed out before any auth request.", "认证超时，未启动认证请求。"),
    AdvancedTestAuthTimedOutPossibly => ("Authentication timed out; a request may have been submitted. No retry.", "认证超时，认证请求可能已发出；未重试。"),
    AdvancedTestCancelling => ("Cancellation requested; waiting for the actual authentication receipt.", "已请求取消，等待实际认证回执。"),
    AdvancedTestCancelledBefore => ("Advanced test cancelled before authentication.", "高级测试已取消，未启动认证。"),
    AdvancedTestCancelledPossibly => ("Advanced test cancelled; an authentication request may have been submitted. No retry.", "高级测试已取消，认证请求可能已发出；未重试。"),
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
    ProtocolTemplates => ("Session templates", "会话模板"),
    ProtocolTemplatesTitle => ("Local session templates · Telnet / Serial / RDP / VNC", "会话模板 · 本机 Telnet / 串口 / RDP / VNC"),
    ProtocolTemplatesNotice => ("Manage local templates only. No passwords, client paths or commands are saved. Launch from the corresponding protocol entry. SSH groups are separate.", "只管理本机模板，不保存密码、客户端路径或命令；连接请从相应协议入口启动。与 SSH 分组互相独立。"),
    ProtocolTemplatesSearch => ("Search name, protocol, endpoint or group", "搜索名称、协议、地址、分组"),
    ProtocolTemplatesClose => ("Close catalog", "关闭目录"),
    ProtocolKindTelnet => ("Telnet (plaintext)", "Telnet（明文）"),
    ProtocolKindSerial => ("Serial", "串口"),
    ProtocolKindExternalRdp => ("RDP (external)", "RDP（外部）"),
    ProtocolKindExternalVnc => ("VNC (external)", "VNC（外部）"),
    ProtocolKindStrictVnc => ("VNC (strict TLS, native)", "VNC（严格 TLS，原生）"),
    ProtocolKindStrictRdp => ("RDP (strict NLA, native)", "RDP（严格 NLA，原生）"),
    ProtocolOptionEnter => ("Enter", "回车"),
    ProtocolOptionBackspace => ("Backspace", "退格"),
    ProtocolOptionAccess => ("Access", "访问权限"),
    ProtocolOptionResolution => ("Fixed resolution", "固定分辨率"),
    ProtocolOptionDataBits => ("Data bits", "数据位"),
    ProtocolOptionParity => ("Parity", "校验"),
    ProtocolOptionStopBits => ("Stop bits", "停止位"),
    ProtocolOptionFlow => ("Flow control", "流控"),
    ProtocolOptionInteractive => ("Interactive (separate connection review still required)", "交互（仍须连接时另行审核）"),
    ProtocolOptionNone => ("None", "无"),
    ProtocolOptionOdd => ("Odd", "奇"),
    ProtocolOptionEven => ("Even", "偶"),
    ProtocolOptionSoftware => ("Software", "软件"),
    ProtocolOptionHardware => ("Hardware", "硬件"),
    ProtocolOptionCrlf => ("CRLF", "CRLF"),
    ProtocolOptionCr => ("CR", "CR"),
    ProtocolOptionLf => ("LF", "LF"),
    ProtocolOptionDel => ("DEL", "DEL"),
    ProtocolOptionCtrlH => ("Ctrl+H", "Ctrl+H"),
    ProtocolOption1 => ("1", "1"),
    ProtocolOption2 => ("2", "2"),
    ProtocolOption5 => ("5", "5"),
    ProtocolOption6 => ("6", "6"),
    ProtocolOption7 => ("7", "7"),
    ProtocolOption8 => ("8", "8"),
    ProtocolOptionXga => ("1024x768", "1024x768"),
    ProtocolOptionHd => ("1280x720", "1280x720"),
    ProtocolOptionFullHd => ("1920x1080", "1920x1080"),
    ProtocolRunnerAtLaunch => ("Choose explicitly at launch", "启动时明确选择"),
    ProtocolRunnerPreference => ("Client preference", "客户端偏好"),
    ProtocolSummarySan => ("SAN", "SAN"),
    ProtocolSummaryCa => ("CA DER SHA-256", "CA DER SHA-256"),
    ProtocolSummaryLeaf => ("Leaf DER SHA-256", "叶证书 DER SHA-256"),
    ProtocolInvalidStrictRdp => ("Invalid strict NLA RDP metadata.", "严格 NLA RDP 元数据无效。"),
    ProtocolInvalidStrictVnc => ("Invalid strict TLS VNC metadata.", "严格 TLS VNC 元数据无效。"),
    ProtocolReadNotStarted => ("Could not read protocol templates.", "无法读取协议模板。"),
    ProtocolReadFailed => ("Template read failed; original file retained.", "模板读取失败；保留原文件。"),
    ProtocolReadAgain => ("Close and reopen the catalog to read the actual latest templates.", "请关闭目录后重新打开，读取实际最新模板。"),
    ProtocolWriting => ("Writing local protocol templates… Do not close the window.", "正在写入本机协议模板…请勿关闭窗口。"),
    ProtocolSaved => ("Template metadata saved; no connection was started.", "模板元数据已保存；没有启动连接。"),
    ProtocolFailedOrUnknown => ("Save failed or outcome is unconfirmed; read again to verify. No automatic retry.", "保存失败或结果未确认；重新读取核对，不自动重试。"),
    ProtocolWriteNotStarted => ("Write was not started.", "写入未启动。"),
    ProtocolReceiptAck => ("Receipt checked", "已核对回执"),
    ProtocolReceiptWaiting => ("Waiting for the protocol template write receipt to be checked.", "等待核对协议模板写入回执。"),
    ProtocolReading => ("Reading…", "读取中…"),
    ProtocolUnavailable => ("Catalog unavailable or writing; check the receipt.", "目录不可用或写入中；请核对回执。"),
    ProtocolCancelEdit => ("Cancel editing", "取消编辑"),
    ProtocolDeletePrompt => ("Delete", "删除"),
    ProtocolDeleteMetadataOnly => ("Only metadata will be deleted.", "仅删除元数据。"),
    ProtocolDeleteConfirm => ("Confirm deletion", "确认删除"),
    ProtocolV3MigrationWarning => ("Permanently upgrade the local protocol template catalog to V3? Older app versions cannot read V3. Back up the existing catalog file first, if one exists. Existing template IDs, metadata, groups, favorites and recent-use records are preserved; if no catalog exists, a new empty V3 is created. No network connection or VNC template will be created, and external VNC templates will not be converted.", "永久升级本机协议模板目录至 V3？旧版本应用无法读取 V3。如已有目录文件，请先备份。保留现有模板 ID、元数据和已有分组/收藏/最近使用记录；无现有目录时新建空 V3。不会建立网络连接或创建 VNC 模板，也不会转换外部 VNC 模板。"),
    ProtocolV3MigrationConfirm => ("Confirm permanent local catalog upgrade", "确认永久升级本机目录"),
    ProtocolV4MigrationWarning => ("Permanently upgrade the local V3 protocol template catalog to V4? Older app versions cannot read V4 (even without any RDP templates). Back up the original V3 catalog file first. The upgrade preserves existing template IDs, metadata, groups, favorites and recent-use records. It does not connect to the network, create templates or convert external RDP.", "永久升级本机 V3 协议模板目录至 V4？旧版本应用无法读取 V4（即使没有 RDP 模板）。请先备份原 V3 目录文件；升级保留原模板 ID、元数据、分组、收藏及最近使用记录，不连接网络、不创建模板、不转换外部 RDP。"),
    ProtocolV4MigrationConfirm => ("V3 backed up; confirm permanent upgrade", "已备份 V3，确认永久升级"),
    ProtocolNewStrictRdp => ("New strict NLA RDP template", "新建严格 NLA RDP 模板"),
    ProtocolNewStrictVnc => ("New strict TLS VNC template", "新建严格 TLS VNC 模板"),
    ProtocolEditKeepId => ("Edit this template (keep ID)", "编辑此模板（保留 ID）"),
    ProtocolDuplicateNewId => ("Duplicate this template (new ID; original stays unchanged)", "复制此模板（新 ID，原模板不变）"),
    ProtocolSaveMetadata => ("Confirm save metadata", "确认保存元数据"),
    ProtocolNameNoSecrets => ("Name (do not enter secrets)", "名称（勿填秘密）"),
    ProtocolSerialName => ("Serial port name (text only; does not open device)", "串口名（仅存文字，不打开设备）"),
    ProtocolNumericEndpoint => ("Canonical numeric IP:port (bracket IPv6; no DNS resolution)", "规范数字 IP:端口（IPv6 用方括号；不解析域名）"),
    ProtocolHostIp => ("Hostname / IP", "主机名 / IP"),
    ProtocolSan => ("Canonical TLS DNS/IP SAN", "规范 TLS DNS/IP SAN"),
    ProtocolCaHash => ("Public CA DER SHA-256 (64 lowercase hex digits; no certificate, path or password)", "公开 CA DER SHA-256（64 位小写十六进制；勿填证书、路径或口令）"),
    ProtocolCaReview => ("Only metadata is saved; select the matching public CA manually and review again before connecting.", "只保存元数据；连接时仍须手动选择匹配的公开 CA、重新审核。"),
    ProtocolLeafHash => ("Public server leaf certificate DER SHA-256 (64 lowercase hex digits)", "公开服务器叶证书 DER SHA-256（64 位小写十六进制）"),
    ProtocolRdpMetadataOnly => ("Only strict NLA metadata is saved; username, domain, password and certificate files are not saved. This catalog cannot start a connection; use the native RDP entry and review separately.", "仅保存严格 NLA 元数据；用户名、域、密码及证书文件不保存。此目录不能直接建立连接；请从原生 RDP 入口另行审核。"),
    ProtocolBaud => ("Baud rate", "波特率"),
    ProtocolPort => ("Port", "端口"),
    ProtocolLabelExists => ("Name already exists; use a new name.", "名称已存在；请使用新名称。"),
    ProtocolReviewTemplate => ("Review template", "审核模板"),
    ProtocolNew => ("New", "新建"),
    ProtocolReviewV3 => ("Review V3 catalog upgrade (separate upgrade required before strict native desktop templates)", "审核 V3 目录升级（严格原生桌面模板前须单独升级）"),
    ProtocolReviewV4 => ("Review V4 catalog upgrade (separate upgrade required before strict RDP)", "审核 V4 目录升级（严格 RDP 前须单独升级）"),
    ProtocolRowChanged => ("Template changed.", "模板已变化"),
    ProtocolMoveGroup => ("Move to group", "移动到分组"),
    ProtocolAddFavorite => ("Add favorite", "收藏"),
    ProtocolRemoveFavorite => ("Remove favorite", "取消收藏"),
    ProtocolDeleteTemplate => ("Delete template", "删除模板"),
    ProtocolGroupRoot => ("Ungrouped (root)", "未分组（根目录）"),
    ProtocolGroupLabel => ("Group", "分组"),
    ProtocolDuplicate => ("Duplicate", "复制"),
    ProtocolEdit => ("Edit", "编辑"),
    ProtocolGroupCancel => ("Cancel group operation", "取消分组操作"),
    ProtocolGroupEditMove => ("Edit / move group", "编辑 / 移动分组"),
    ProtocolGroupNew => ("New group", "新建分组"),
    ProtocolGroupName => ("Group name", "分组名称"),
    ProtocolGroupColor => ("Color (#RRGGBB)", "颜色（#RRGGBB）"),
    ProtocolGroupParent => ("Parent", "上级"),
    ProtocolGroupSave => ("Confirm save group", "确认保存分组"),
    ProtocolGroupReview => ("Review group", "审核分组"),
    ProtocolGroupMovingTemplate => ("Move template", "移动模板"),
    ProtocolGroupTarget => ("Target", "目标"),
    ProtocolGroupMoveConfirm => ("Confirm move template", "确认移动模板"),
    ProtocolGroupDeleteConfirm => ("Confirm delete group and keep templates", "确认删除分组并保留模板"),
    ProtocolGroupInvalid => ("Invalid group", "分组无效"),
    ProtocolGroupNewChild => ("New subgroup", "新建子组"),
    ProtocolGroupDelete => ("Delete group", "删除分组"),
    ProtocolSearchComposing => ("Composing text; finish typing before selecting.", "输入中，完成输入后选择。"),
    ProtocolSearchResults => ("Search results (at most 50)", "搜索结果（最多 50 项）"),
    ProtocolSearchEmpty => ("No matching templates, or unsupported search text.", "没有匹配模板，或搜索内容不受支持。"),
    ProtocolGroupNewRoot => ("New root group", "新建根分组"),
    ProtocolFavorites => ("Favorites", "收藏"),
    ProtocolFavoritesEmpty => ("No favorite templates yet.", "尚无收藏模板。"),
    ProtocolRecentUse => ("Recent use", "最近使用"),
    ProtocolUngrouped => ("Ungrouped", "未分组"),
    ProtocolCatalogEmpty => ("No local protocol templates yet.", "尚无本机协议模板。"),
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
pub(crate) enum VaultText {
    VaultAdmissionRejected([String; 1]),
    VaultRefreshRejected([String; 1]),
    VaultOperationFailed([String; 1]),
    VaultPaneTitle([String; 1]),
    VaultStartFailed([String; 1]),
    VaultUnavailable([String; 1]),
    VaultPickConnection([String; 1]),
    VaultMetadataCount([String; 1]),
    VaultReference([String; 2]),
    VaultReviewReference([String; 4]),
    VaultUpgradeCompleted([String; 1]),
    VaultUpgradeUnconfirmed([String; 1]),
    VaultUnbound([String; 2]),
    VaultUnbindUnconfirmed([String; 1]),
    VaultBindingAdmissionRejected([String; 1]),
    VaultBindingReloadFailed([String; 1]),
    VaultBindingSaved([String; 2]),
    VaultBindingCommitChanged([String; 1]),
    VaultBindingFailed([String; 1]),
    VaultV6Revision([String; 1]),
    VaultBindingCount([String; 1]),
    VaultPickBinding([String; 1]),
    VaultUpgradeReview([String; 1]),
    VaultPinRevision([String; 2]),
    VaultOldReference([String; 1]),
    VaultNewReference([String; 2]),
    VaultUnbindReview([String; 1]),
}
impl VaultText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::VaultAdmissionRejected([a]), Locale::English) => {
                format!("Operation was not admitted ({a}); review again.")
            }
            (Self::VaultAdmissionRejected([a]), Locale::SimplifiedChinese) => {
                format!("本次操作未获准（{a}），请重新审核。")
            }
            (Self::VaultRefreshRejected([a]), Locale::English) => {
                format!("{a} Metadata refresh was not admitted; refresh manually.")
            }
            (Self::VaultRefreshRejected([a]), Locale::SimplifiedChinese) => {
                format!("{a} 元数据刷新未获准，请手动刷新。")
            }
            (Self::VaultOperationFailed([a]), Locale::English) => format!(
                "Operation failed: {a}. No success receipt was received; check the current state."
            ),
            (Self::VaultOperationFailed([a]), Locale::SimplifiedChinese) => {
                format!("操作失败：{a}。未收到成功回执，请检查当前状态。")
            }
            (Self::VaultPaneTitle([a]), Locale::English) => format!("{a} · Vault"),
            (Self::VaultPaneTitle([a]), Locale::SimplifiedChinese) => format!("{a} · 凭据库"),
            (Self::VaultStartFailed([a]), Locale::English) => {
                format!("Cannot start the native vault: {a}")
            }
            (Self::VaultStartFailed([a]), Locale::SimplifiedChinese) => {
                format!("无法启动原生凭据库：{a}")
            }
            (Self::VaultUnavailable([a]), Locale::English) => format!("Unavailable: {a}"),
            (Self::VaultUnavailable([a]), Locale::SimplifiedChinese) => format!("无法使用：{a}"),
            (Self::VaultPickConnection([a]), Locale::English) => {
                format!("Choose a saved direct connection for credential {a} (up to 100)")
            }
            (Self::VaultPickConnection([a]), Locale::SimplifiedChinese) => {
                format!("为凭据 {a} 选择本次直连保存连接（最多100条）")
            }
            (Self::VaultMetadataCount([a]), Locale::English) => {
                format!("Credential metadata ({a})")
            }
            (Self::VaultMetadataCount([a]), Locale::SimplifiedChinese) => {
                format!("凭据元数据（{a}）")
            }
            (Self::VaultReference([a, b]), Locale::English) => format!("ID {a} · revision {b}"),
            (Self::VaultReference([a, b]), Locale::SimplifiedChinese) => {
                format!("ID {a} · 修订 {b}")
            }
            (Self::VaultReviewReference([a, b, c, d]), Locale::English) => {
                format!("{a} · {b} · ID {c} revision {d}")
            }
            (Self::VaultReviewReference([a, b, c, d]), Locale::SimplifiedChinese) => {
                format!("{a} · {b} · ID {c} 修订 {d}")
            }
            (Self::VaultUpgradeCompleted([a]), Locale::English) => format!(
                "V6 explicitly enabled (revision {a}); no credentials were bound. Older versions cannot read V6."
            ),
            (Self::VaultUpgradeCompleted([a]), Locale::SimplifiedChinese) => {
                format!("已明确启用 V6（修订 {a}）；没有绑定任何凭据。旧版本不能读取 V6。")
            }
            (Self::VaultUpgradeUnconfirmed([a]), Locale::English) => {
                format!("Upgrade unconfirmed: {a}. Explicitly reload connection configuration.")
            }
            (Self::VaultUpgradeUnconfirmed([a]), Locale::SimplifiedChinese) => {
                format!("升级未获确认：{a}。请明确重新读取连接配置。")
            }
            (Self::VaultUnbound([a, b]), Locale::English) => format!(
                "Removed binding for {a} (revision {b}). Credential was not deleted. Future login requires manual password; no automatic connection."
            ),
            (Self::VaultUnbound([a, b]), Locale::SimplifiedChinese) => format!(
                "已解除 {a} 的关联（修订 {b}）。未删除凭据，之后仅手动密码登录，不会自动连接。"
            ),
            (Self::VaultUnbindUnconfirmed([a]), Locale::English) => {
                format!("Unbind unconfirmed: {a}. Explicitly reload connection configuration.")
            }
            (Self::VaultUnbindUnconfirmed([a]), Locale::SimplifiedChinese) => {
                format!("解除未获确认：{a}。请明确重新读取连接配置。")
            }
            (Self::VaultBindingAdmissionRejected([a]), Locale::English) => {
                format!("Binding was not admitted ({a}); nothing written. Review again.")
            }
            (Self::VaultBindingAdmissionRejected([a]), Locale::SimplifiedChinese) => {
                format!("关联未获准（{a}），未写入；请重新审核。")
            }
            (Self::VaultBindingReloadFailed([a]), Locale::English) => format!(
                "Cannot reload connection configuration: {a}. Quit and reopen the application; old configuration will not be used."
            ),
            (Self::VaultBindingReloadFailed([a]), Locale::SimplifiedChinese) => {
                format!("无法重新读取连接配置：{a}。请退出并重新打开应用；不继续使用旧配置。")
            }
            (Self::VaultBindingSaved([a, b]), Locale::English) => format!(
                "Saved exact credential binding for {a} (configuration revision {b}). No host was connected."
            ),
            (Self::VaultBindingSaved([a, b]), Locale::SimplifiedChinese) => {
                format!("已保存 {a} 的精确凭据关联（配置修订 {b}）；未连接任何主机。")
            }
            (Self::VaultBindingCommitChanged([a]), Locale::English) => format!(
                "Binding commit receipt received, but current configuration then changed or could not be verified: {a}. Acknowledge and explicitly reload."
            ),
            (Self::VaultBindingCommitChanged([a]), Locale::SimplifiedChinese) => format!(
                "关联已收到提交回执，但当前配置随后变化/无法核验：{a}。请知悉并明确重新读取。"
            ),
            (Self::VaultBindingFailed([a]), Locale::English) => format!(
                "Binding not completed: {a}. No success receipt received; no automatic retry."
            ),
            (Self::VaultBindingFailed([a]), Locale::SimplifiedChinese) => {
                format!("关联未完成：{a}。未收到成功回执，不自动重试。")
            }
            (Self::VaultV6Revision([a]), Locale::English) => {
                format!("V6 · configuration revision {a}")
            }
            (Self::VaultV6Revision([a]), Locale::SimplifiedChinese) => format!("V6 · 配置修订 {a}"),
            (Self::VaultBindingCount([a]), Locale::English) => format!("{a} saved bindings"),
            (Self::VaultBindingCount([a]), Locale::SimplifiedChinese) => {
                format!("已保存关联 {a} 条")
            }
            (Self::VaultPickBinding([a]), Locale::English) => format!(
                "Choose which connection to bind to {a}; review first, nothing written yet."
            ),
            (Self::VaultPickBinding([a]), Locale::SimplifiedChinese) => {
                format!("为 {a} 选择要保存关联的连接；先审核，尚未写入。")
            }
            (Self::VaultUpgradeReview([a]), Locale::English) => format!(
                "Upgrade catalog of {a} saved connections to V6, retaining IDs, configuration, groups and theme without storing any credential bindings. Older V5 applications cannot read the new catalog; removing the last binding does not downgrade. Save a separate pre-upgrade V5 snapshot while no writes occur; older applications can recover only that snapshot, excluding subsequent changes."
            ),
            (Self::VaultUpgradeReview([a]), Locale::SimplifiedChinese) => format!(
                "将 {a} 条保存连接的目录升级为 V6，保留 ID、配置、分组和主题，不保存任何凭据关联。旧版 V5 应用不能读取新目录；解绑最后一个关联也不会降级。请在无写入时另存升级前的 V5 配置；旧版仅能恢复该快照，不包含后续更改。"
            ),
            (Self::VaultPinRevision([a, b]), Locale::English) => {
                format!("Trusted fingerprint {a} · configuration revision {b}")
            }
            (Self::VaultPinRevision([a, b]), Locale::SimplifiedChinese) => {
                format!("可信指纹 {a} · 配置修订 {b}")
            }
            (Self::VaultOldReference([a]), Locale::English) => format!(
                "Previous binding: {a} (only replace the reference; do not delete the old credential)"
            ),
            (Self::VaultOldReference([a]), Locale::SimplifiedChinese) => {
                format!("原关联：{a}（只替换引用，不删除旧凭据）")
            }
            (Self::VaultNewReference([a, b]), Locale::English) => format!("New binding: {a} · {b}"),
            (Self::VaultNewReference([a, b]), Locale::SimplifiedChinese) => {
                format!("新关联：{a} · {b}")
            }
            (Self::VaultUnbindReview([a]), Locale::English) => format!(
                "Remove previous binding: {a}; does not delete vault record, permits future manual password entry, no automatic connection."
            ),
            (Self::VaultUnbindReview([a]), Locale::SimplifiedChinese) => {
                format!("解除原关联：{a}；不会删除凭据库记录，允许以后手动输入密码；不会自动连接。")
            }
        }
    }
}

pub(crate) enum PortableText {
    MetadataUpgradeReview([String; 1]),
    Written([String; 3]),
    ImportSummary([String; 4]),
    IndependentGroup([String; 1]),
    Imported([String; 3]),
    SealedTarget([String; 2]),
    ImportPrepared([String; 2]),
    ReadFile([String; 3]),
    SelectedCounts([String; 2]),
    ConnectionChoice([String; 2]),
    GroupChoice([String; 2]),
    SourceReview([String; 5]),
    ExportRow([String; 6]),
    RemoteDir([String; 1]),
    ExportGroup([String; 3]),
    ExplicitTarget([String; 1]),
    SourceSettings([String; 2]),
    ImportRevision([String; 5]),
    ImportRow([String; 6]),
    ImportGroup([String; 3]),
    NewRow([String; 4]),
    SelectedKeyPath([String; 1]),
}
impl PortableText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::MetadataUpgradeReview([a]), Locale::English) => {
                format!("Independent upgrade: {a} current connection metadata entries.")
            }
            (Self::MetadataUpgradeReview([a]), Locale::SimplifiedChinese) => {
                format!("独立升级：当前 {a} 项连接资料。")
            }
            (Self::Written([a, b, c]), Locale::English) => {
                format!("Encrypted backup written to a new file: {a} ({b} B, SHA256 {c}).")
            }
            (Self::Written([a, b, c]), Locale::SimplifiedChinese) => {
                format!("加密备份已写入新文件：{a}（{b} B，SHA256 {c}）。")
            }
            (Self::ImportSummary([a, b, c, d]), Locale::English) => {
                format!("Groups: {a}; appearance: {b}; recent-history count: {c}; {d}.")
            }
            (Self::ImportSummary([a, b, c, d]), Locale::SimplifiedChinese) => {
                format!("分组：{a}；外观：{b}；最近记录数量：{c}；{d}。")
            }
            (Self::IndependentGroup([a]), Locale::English) => {
                format!("New independent root group {a}")
            }
            (Self::IndependentGroup([a]), Locale::SimplifiedChinese) => {
                format!("新独立根组 {a}")
            }
            (Self::Imported([a, b, c]), Locale::English) => format!(
                "Committed {a} new connections and {b} source group mappings in one transaction. Existing configuration not overwritten; no connection. {c}"
            ),
            (Self::Imported([a, b, c]), Locale::SimplifiedChinese) => {
                format!("已一次提交 {a} 项新连接、{b} 个源组映射。既有配置未覆盖，不会连接。{c}")
            }
            (Self::SealedTarget([a, b]), Locale::English) => {
                format!("Encrypted {a} B, destination: {b}")
            }
            (Self::SealedTarget([a, b]), Locale::SimplifiedChinese) => {
                format!("已加密 {a} B，目标：{b}")
            }
            (Self::ImportPrepared([a, b]), Locale::English) => {
                format!("Prepared one atomic import: {a} new connections. {b}")
            }
            (Self::ImportPrepared([a, b]), Locale::SimplifiedChinese) => {
                format!("已准备一次原子导入：{a} 项新连接。{b}")
            }
            (Self::ReadFile([a, b, c]), Locale::English) => {
                format!("Read explicit file: {a} · {b} B · SHA256 {c}")
            }
            (Self::ReadFile([a, b, c]), Locale::SimplifiedChinese) => {
                format!("已读取明确文件：{a} · {b} B · SHA256 {c}")
            }
            (Self::SelectedCounts([a, b]), Locale::English) => {
                format!("Selected {a} connections and {b} groups (source catalog must be V6).")
            }
            (Self::SelectedCounts([a, b]), Locale::SimplifiedChinese) => {
                format!("选中 {a} 个连接、{b} 个分组（源连接库须为 V6）。")
            }
            (Self::ConnectionChoice([a, b]), Locale::English) => {
                format!("{a} Connection: {b}")
            }
            (Self::ConnectionChoice([a, b]), Locale::SimplifiedChinese) => {
                format!("{a} 连接：{b}")
            }
            (Self::GroupChoice([a, b]), Locale::English) => format!("{a} Group: {b}"),
            (Self::GroupChoice([a, b]), Locale::SimplifiedChinese) => {
                format!("{a} 分组：{b}")
            }
            (Self::SourceReview([a, b, c, d, e]), Locale::English) => format!(
                "Source revision {a}: {b} connections, {c} groups (including ancestors). Appearance: {d}; recent-history count: {e}."
            ),
            (Self::SourceReview([a, b, c, d, e]), Locale::SimplifiedChinese) => format!(
                "来源 revision {a}：{b} 连接、{c} 分组（含祖先）。外观：{d}；最近记录数量：{e}。"
            ),
            (Self::ExportRow([a, b, c, d, e, f]), Locale::English) => {
                format!("{a} · {b}@{c} · {d} · {e} · Group {f}")
            }
            (Self::ExportRow([a, b, c, d, e, f]), Locale::SimplifiedChinese) => {
                format!("{a} · {b}@{c} · {d} · {e} · 组 {f}")
            }
            (Self::RemoteDir([a]), Locale::English) => format!("Remote directory {a}"),
            (Self::RemoteDir([a]), Locale::SimplifiedChinese) => format!("远程目录 {a}"),
            (Self::ExportGroup([a, b, c]), Locale::English) => {
                format!("Group {a} · {b} · Parent {c}")
            }
            (Self::ExportGroup([a, b, c]), Locale::SimplifiedChinese) => {
                format!("组 {a} · {b} · 父组 {c}")
            }
            (Self::ExplicitTarget([a]), Locale::English) => {
                format!("Explicit destination: {a}")
            }
            (Self::ExplicitTarget([a]), Locale::SimplifiedChinese) => {
                format!("明确目标：{a}")
            }
            (Self::SourceSettings([a, b]), Locale::English) => format!(
                "Source settings: appearance {a}; recent-history count {b}. Apply only if explicitly selected and allowed by target."
            ),
            (Self::SourceSettings([a, b]), Locale::SimplifiedChinese) => {
                format!("源设置：外观 {a}；最近记录数量 {b}。仅明确选择且目标允许时应用。")
            }
            (Self::ImportRevision([a, b, c, d, e]), Locale::English) => format!(
                "Source revision {a} · target revision {b}; {c} rows, {d} groups, {e} reviewed rows."
            ),
            (Self::ImportRevision([a, b, c, d, e]), Locale::SimplifiedChinese) => {
                format!("源 revision {a} · 目标 revision {b}；{c} 行，{d} 组，已审阅选择 {e} 行。")
            }
            (Self::ImportRow([a, b, c, d, e, f]), Locale::English) => {
                format!("{a} · {b}@{c} · {d} · {e} · Group {f}")
            }
            (Self::ImportRow([a, b, c, d, e, f]), Locale::SimplifiedChinese) => {
                format!("{a} · {b}@{c} · {d} · {e} · 组 {f}")
            }
            (Self::ImportGroup([a, b, c]), Locale::English) => {
                format!("Group {a}: {b}, parent {c}")
            }
            (Self::ImportGroup([a, b, c]), Locale::SimplifiedChinese) => {
                format!("组 {a}：{b}，父组 {c}")
            }
            (Self::NewRow([a, b, c, d]), Locale::English) => format!(
                "New: {a}@{b} · {c}. Source fingerprint {d}; verify independently through a trusted channel and enter manually."
            ),
            (Self::NewRow([a, b, c, d]), Locale::SimplifiedChinese) => {
                format!("新建：{a}@{b} · {c}。来源指纹 {d}；从可信独立渠道核对后手动填写。")
            }
            (Self::SelectedKeyPath([a]), Locale::English) => {
                format!("Selected path (not read): {a}")
            }
            (Self::SelectedKeyPath([a]), Locale::SimplifiedChinese) => {
                format!("选择路径（未读取）：{a}")
            }
        }
    }
}

pub(crate) enum DavText {
    BasicUser([String; 1]),
    HttpStatus([String; 1]),
    ObservedManifest([String; 4]),
    ServerAccepted([String; 5]),
    PublishStopped([String; 6]),
    PublishRuntimeUnavailable([String; 1]),
    PublishReceiptMismatch([String; 1]),
    PublishSummary([String; 3]),
    SourceReview([String; 3]),
    ObserveExport([String; 1]),
    NewObject([String; 3]),
    CreateObjectReview([String; 1]),
    ManifestReview([String; 2]),
    Running([String; 1]),
    NormalizedTarget([String; 1]),
    ManifestUrl([String; 1]),
}
impl DavText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::BasicUser([a]), Locale::English) => format!("Basic user {a}"),
            (Self::BasicUser([a]), Locale::SimplifiedChinese) => format!("Basic 用户 {a}"),
            (Self::HttpStatus([a]), Locale::English) => {
                format!("HTTP {a} response did not satisfy the strict protocol; stop.")
            }
            (Self::HttpStatus([a]), Locale::SimplifiedChinese) => {
                format!("HTTP {a} 响应未满足本次严格协议；停止。")
            }
            (Self::ObservedManifest([a, b, c, d]), Locale::English) => {
                format!("Observed: snapshot {a} · {b} B · SHA256 {c} · strong ETag {d}")
            }
            (Self::ObservedManifest([a, b, c, d]), Locale::SimplifiedChinese) => {
                format!("已观察：snapshot {a} · {b} B · SHA256 {c} · 强 ETag {d}")
            }
            (Self::ServerAccepted([a, b, c, d, e]), Locale::English) => format!(
                "{a}\nServer reported acceptance HTTP {b} · snapshot {c} · {d} B · SHA256 {e}. Concurrent conditional requests may also be accepted or overwrite this pointer; no atomicity or automatic synchronization guarantee."
            ),
            (Self::ServerAccepted([a, b, c, d, e]), Locale::SimplifiedChinese) => format!(
                "{a}\n服务器报告接受 HTTP {b} · snapshot {c} · {d} B · SHA256 {e}。并发条件请求也可能被接受或覆盖此指针；不保证原子性，不自动同步。"
            ),
            (Self::PublishStopped([a, b, c, d, e, f]), Locale::English) => format!(
                "{a}\nStopped at: {b}; object {c}: {d}; manifest: {e}. {f} No automatic resend or object deletion."
            ),
            (Self::PublishStopped([a, b, c, d, e, f]), Locale::SimplifiedChinese) => format!(
                "{a}\n停止阶段：{b}；对象 {c}：{d}；manifest：{e}。{f} 不自动重发或删除对象。"
            ),
            (Self::PublishRuntimeUnavailable([a]), Locale::English) => {
                format!("{a}\nWorker runtime did not start; no network request sent.")
            }
            (Self::PublishRuntimeUnavailable([a]), Locale::SimplifiedChinese) => {
                format!("{a}\n工作线程运行时未启动；未发出网络请求。")
            }
            (Self::PublishReceiptMismatch([a]), Locale::English) => format!(
                "{a}\nPublish receipt type mismatch; remote state unknown. Explicitly observe again; no retry."
            ),
            (Self::PublishReceiptMismatch([a]), Locale::SimplifiedChinese) => {
                format!("{a}\n发布收据类型不匹配；远端状态未知，请明确重新观察，不重试。")
            }
            (Self::PublishSummary([a, b, c]), Locale::English) => {
                format!("{a}\nObject: {b}\nManifest: {c}")
            }
            (Self::PublishSummary([a, b, c]), Locale::SimplifiedChinese) => {
                format!("{a}\n对象：{b}\nmanifest：{c}")
            }
            (Self::SourceReview([a, b, c]), Locale::English) => format!(
                "Reviewed source revision {a}; {b} connections, {c} groups. Encrypt first; no network request yet."
            ),
            (Self::SourceReview([a, b, c]), Locale::SimplifiedChinese) => {
                format!("已审阅源 revision {a}；{b} 连接、{c} 组。先加密，尚不发送网络请求。")
            }
            (Self::ObserveExport([a]), Locale::English) => format!(
                "{a} B fully encrypted; this step only reads the remote manifest, no write."
            ),
            (Self::ObserveExport([a]), Locale::SimplifiedChinese) => {
                format!("{a} B 已完全加密；此步骤只读取远端 manifest，不写入。")
            }
            (Self::NewObject([a, b, c]), Locale::English) => {
                format!("New immutable object: {a} · {b} B · SHA256 {c}")
            }
            (Self::NewObject([a, b, c]), Locale::SimplifiedChinese) => {
                format!("新不可变对象：{a} · {b} B · SHA256 {c}")
            }
            (Self::CreateObjectReview([a]), Locale::English) => {
                format!("Create object: {a} · If-None-Match: *")
            }
            (Self::CreateObjectReview([a]), Locale::SimplifiedChinese) => {
                format!("创建对象：{a} · If-None-Match: *")
            }
            (Self::ManifestReview([a, b]), Locale::English) => {
                format!("Final manifest: {a} · {b}")
            }
            (Self::ManifestReview([a, b]), Locale::SimplifiedChinese) => {
                format!("最终 manifest：{a} · {b}")
            }
            (Self::Running([a]), Locale::English) => format!("Running: {a}"),
            (Self::Running([a]), Locale::SimplifiedChinese) => format!("正在执行：{a}"),
            (Self::NormalizedTarget([a]), Locale::English) => format!("Normalized target: {a}"),
            (Self::NormalizedTarget([a]), Locale::SimplifiedChinese) => {
                format!("已规范化目标：{a}")
            }
            (Self::ManifestUrl([a]), Locale::English) => format!("Exact manifest URL: {a}"),
            (Self::ManifestUrl([a]), Locale::SimplifiedChinese) => {
                format!("准确 manifest URL：{a}")
            }
        }
    }
}

pub(crate) enum MobaText {
    DraftSource([String; 2]),
    Summary([String; 8]),
    Row([String; 4]),
    SourceFolder([String; 1]),
    SourceDuplicate([String; 1]),
    ExistingDuplicate([String; 1]),
}
impl MobaText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::DraftSource([a, b]), Locale::English) => format!(
                "Source line {a}: {b}. Save visible connection configuration only; no authentication material imports, commands, connection tests or automatic connections."
            ),
            (Self::DraftSource([a, b]), Locale::SimplifiedChinese) => format!(
                "来源第 {a} 行：{b}。仅保存可见的连接配置；不会导入认证材料、执行命令、进行连接测试或自动连接。"
            ),
            (Self::Summary([a, b, c, d, e, f, g, h]), Locale::English) => format!(
                "{a} total; SSH needs input {b} ({c} eligible drafts); unsupported {d}; malformed {e}. Source conflicts {f}, existing conflicts {g}. Encoding: {h}."
            ),
            (Self::Summary([a, b, c, d, e, f, g, h]), Locale::SimplifiedChinese) => format!(
                "共 {a} 项；SSH 待补充 {b}（可生成草稿 {c}）；不支持 {d}；损坏 {e}。来源内冲突 {f}，现有冲突 {g}。编码：{h}。"
            ),
            (Self::Row([a, b, c, d]), Locale::English) => format!("Line {a} · {b} · {c}{d}"),
            (Self::Row([a, b, c, d]), Locale::SimplifiedChinese) => {
                format!("第 {a} 行 · {b} · {c}{d}")
            }
            (Self::SourceFolder([a]), Locale::English) => format!("Source folder: {a}"),
            (Self::SourceFolder([a]), Locale::SimplifiedChinese) => format!("来源目录：{a}"),
            (Self::SourceDuplicate([a]), Locale::English) => format!("Within source: {a}"),
            (Self::SourceDuplicate([a]), Locale::SimplifiedChinese) => format!("来源内：{a}"),
            (Self::ExistingDuplicate([a]), Locale::English) => {
                format!("Existing connection: {a}")
            }
            (Self::ExistingDuplicate([a]), Locale::SimplifiedChinese) => {
                format!("现有连接：{a}")
            }
        }
    }
}

pub(crate) enum ShellSetupText {
    ShellSetupExecutable([String; 1]),
    ShellSetupSavedExecutableCwd([String; 2]),
}
impl ShellSetupText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::ShellSetupExecutable([a]), Locale::English) => format!("Actual executable: {a}"),
            (Self::ShellSetupExecutable([a]), Locale::SimplifiedChinese) => {
                format!("实际程序：{a}")
            }
            (Self::ShellSetupSavedExecutableCwd([a, b]), Locale::English) => {
                format!("Saved executable: {a}; directory: {b}")
            }
            (Self::ShellSetupSavedExecutableCwd([a, b]), Locale::SimplifiedChinese) => {
                format!("保存程序：{a}；目录：{b}")
            }
        }
    }
}

pub(crate) enum ShellTemplateText {
    Source([String; 1]),
    Executable([String; 1]),
    Cwd([String; 1]),
    ArgCount([String; 1]),
    CommitDescription([String; 2]),
    DeleteDescription([String; 1]),
    ReviewExecutable([String; 1]),
    ReviewCwd([String; 1]),
    FormTitle([String; 1]),
    ReviewType([String; 1]),
    ReviewName([String; 1]),
}
impl ShellTemplateText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::Source([a]), Locale::English) => format!("Source: {a}"),
            (Self::Source([a]), Locale::SimplifiedChinese) => format!("来源：{a}"),
            (Self::Executable([a]), Locale::English) => {
                format!("Actual executable: {a}")
            }
            (Self::Executable([a]), Locale::SimplifiedChinese) => {
                format!("实际程序：{a}")
            }
            (Self::Cwd([a]), Locale::English) => format!("Working directory: {a}"),
            (Self::Cwd([a]), Locale::SimplifiedChinese) => format!("工作目录：{a}"),
            (Self::ArgCount([a]), Locale::English) => {
                format!("Independent arguments ({a} items)")
            }
            (Self::ArgCount([a]), Locale::SimplifiedChinese) => {
                format!("独立参数（{a} 项）")
            }
            (Self::CommitDescription([a, b]), Locale::English) => {
                format!("{a} local Shell template: {b}")
            }
            (Self::CommitDescription([a, b]), Locale::SimplifiedChinese) => {
                format!("{a}本机 Shell 模板：{b}")
            }
            (Self::DeleteDescription([a]), Locale::English) => {
                format!("Delete local Shell template: {a}")
            }
            (Self::DeleteDescription([a]), Locale::SimplifiedChinese) => {
                format!("删除本机 Shell 模板：{a}")
            }
            (Self::ReviewExecutable([a]), Locale::English) => {
                format!("Executable: {a}")
            }
            (Self::ReviewExecutable([a]), Locale::SimplifiedChinese) => {
                format!("程序：{a}")
            }
            (Self::ReviewCwd([a]), Locale::English) => format!("Directory: {a}"),
            (Self::ReviewCwd([a]), Locale::SimplifiedChinese) => format!("目录：{a}"),
            (Self::FormTitle([a]), Locale::English) => {
                format!("{a} local Shell template")
            }
            (Self::FormTitle([a]), Locale::SimplifiedChinese) => {
                format!("{a}本机 Shell 模板")
            }
            (Self::ReviewType([a]), Locale::English) => {
                format!("Type: {a}; save template only, no program launch.")
            }
            (Self::ReviewType([a]), Locale::SimplifiedChinese) => {
                format!("类型：{a}；仅保存模板，不启动程序。")
            }
            (Self::ReviewName([a]), Locale::English) => format!("Name: {a}"),
            (Self::ReviewName([a]), Locale::SimplifiedChinese) => format!("名称：{a}"),
        }
    }
}

pub(crate) enum ShellPaneText {
    Kind([String; 1]),
    Source([String; 1]),
    Executable([String; 1]),
    Cwd([String; 1]),
    ArgCount([String; 1]),
    EnvCount([String; 1]),
    HiddenEnv([String; 1]),
}
impl ShellPaneText {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::Kind([a]), Locale::English) => format!("Type: {a}"),
            (Self::Kind([a]), Locale::SimplifiedChinese) => format!("类型：{a}"),
            (Self::Source([a]), Locale::English) => format!("Source: {a}"),
            (Self::Source([a]), Locale::SimplifiedChinese) => format!("来源：{a}"),
            (Self::Executable([a]), Locale::English) => format!("Actual executable: {a}"),
            (Self::Executable([a]), Locale::SimplifiedChinese) => format!("实际程序：{a}"),
            (Self::Cwd([a]), Locale::English) => format!("Working directory: {a}"),
            (Self::Cwd([a]), Locale::SimplifiedChinese) => format!("工作目录：{a}"),
            (Self::ArgCount([a]), Locale::English) => {
                format!("Independent arguments ({a} items)")
            }
            (Self::ArgCount([a]), Locale::SimplifiedChinese) => {
                format!("独立参数（{a} 项）")
            }
            (Self::EnvCount([a]), Locale::English) => {
                format!("Environment overrides for this launch ({a} items, not saved)")
            }
            (Self::EnvCount([a]), Locale::SimplifiedChinese) => {
                format!("本次环境覆盖（{a} 项，不保存）")
            }
            (Self::HiddenEnv([a]), Locale::English) => format!("{a} = (value hidden)"),
            (Self::HiddenEnv([a]), Locale::SimplifiedChinese) => {
                format!("{a} = （值已隐藏）")
            }
        }
    }
}

/// Dynamic external desktop presentation. The code/label values remain raw;
/// neither process exit nor handoff is phrased as a confirmed remote login.
pub(crate) enum ExternalText<'a> {
    Exited { code: Option<i32>, success: bool },
    HandoffFailed { code: Option<i32> },
    TemplateReview { label: &'a str },
}
impl ExternalText<'_> {
    pub(crate) fn text(self, locale: Locale) -> String {
        match (self, locale) {
            (Self::Exited { code, success }, Locale::English) => format!(
                "The owned local launcher/client process exited ({}, exit code {}); remote authentication/connection/disconnection and descendants cannot be determined from this.",
                if success { "success" } else { "failure" },
                code.map_or("none".into(), |v| v.to_string())
            ),
            (Self::Exited { code, success }, Locale::SimplifiedChinese) => format!(
                "所持有的本地启动/客户端进程已退出（{}，退出码 {}）；无法据此判断远端认证/连接/断开或其后代进程。",
                if success { "正常" } else { "异常" },
                code.map_or("无".into(), |v| v.to_string())
            ),
            (Self::HandoffFailed { code }, Locale::English) => format!(
                "The open child process failed (exit code {}); no alternative app. Remote status is unknown.",
                code.map_or("none".into(), |v| v.to_string())
            ),
            (Self::HandoffFailed { code }, Locale::SimplifiedChinese) => format!(
                "open 子进程失败（退出码 {}）；不切换其他 App。远端状态未知。",
                code.map_or("无".into(), |v| v.to_string())
            ),
            (Self::TemplateReview { label }, Locale::English) => {
                format!("Local template: {label}; check its directory again before launch.")
            }
            (Self::TemplateReview { label }, Locale::SimplifiedChinese) => {
                format!("本机模板：{label}；启动前再次核对目录。")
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
    fn vault_receipts_preserve_reference_and_distinguish_unknown_from_committed() {
        for locale in [Locale::English, Locale::SimplifiedChinese] {
            let marker = "fixture:[id] 雪";
            let bound = VaultText::VaultBindingSaved([marker.into(), "17".into()]).text(locale);
            let unknown = UiMessage::VaultBindingUnknown.text(locale);
            let retired = UiMessage::VaultBindingRetired.text(locale);
            let rejected = VaultText::VaultBindingAdmissionRejected([marker.into()]).text(locale);
            assert!(bound.contains(marker) && bound.contains("17"));
            assert!(rejected.contains(marker));
            assert_ne!(unknown, retired);
            assert_ne!(unknown, bound);
            assert_ne!(retired, bound);
        }
        assert!(
            UiMessage::VaultBindingUnknown
                .text(Locale::English)
                .contains("unknown")
        );
        assert!(
            UiMessage::VaultBindingRetired
                .text(Locale::English)
                .contains("committed")
        );
        assert!(
            UiMessage::VaultV5Warning
                .text(Locale::English)
                .contains("cannot read V6")
        );
    }
    #[::core::prelude::v1::test]
    fn mixed_layout_review_localization_preserves_independent_review() {
        for (locale, pair, quad, only, peers, separate) in [
            (
                Locale::English,
                "Two",
                "Four",
                "Only this pane connects",
                "other panes",
                "each requires its own review",
            ),
            (
                Locale::SimplifiedChinese,
                "双窗格",
                "四窗格",
                "仅连接当前窗格",
                "其他窗格",
                "均须单独审核",
            ),
        ] {
            assert!(UiMessage::MixedPairTitle.text(locale).contains(pair));
            assert!(UiMessage::MixedQuadTitle.text(locale).contains(quad));
            assert_ne!(
                UiMessage::MixedPairTitle.text(locale),
                UiMessage::MixedQuadTitle.text(locale)
            );
            let prompt = UiMessage::MixedIndependentReview.text(locale);
            for required in [only, peers, separate] {
                assert!(prompt.contains(required));
            }
            assert_ne!(
                UiMessage::MixedOpenPair.text(locale),
                UiMessage::ConnectPair.text(locale)
            );
            assert_ne!(
                UiMessage::MixedOpenQuad.text(locale),
                UiMessage::ConnectQuad.text(locale)
            );
            assert_ne!(
                UiMessage::MixedPairRequired.text(locale),
                UiMessage::MixedQuadRequired.text(locale)
            );
            assert_ne!(
                UiMessage::MixedLayoutChanged.text(locale),
                UiMessage::MixedLayoutUnavailable.text(locale)
            );
        }
    }
    #[::core::prelude::v1::test]
    fn native_desktop_review_and_receipt_localization_retains_security_terms() {
        for (locale, no_downgrade, direct, no_retry, not_connected) in [
            (
                Locale::English,
                "no downgrade",
                "one direct connection",
                "no automatic retry",
                "Not connected",
            ),
            (
                Locale::SimplifiedChinese,
                "禁止降级",
                "一次直连",
                "不自动重试",
                "未连接",
            ),
        ] {
            assert!(
                UiMessage::NativeDesktopRdpSecurity
                    .text(locale)
                    .contains("NLA")
            );
            assert!(
                UiMessage::NativeDesktopRdpSecurity
                    .text(locale)
                    .contains(no_downgrade)
            );
            assert!(
                UiMessage::NativeDesktopVncSecurity
                    .text(locale)
                    .contains("X509Vnc")
            );
            assert!(
                UiMessage::NativeDesktopMinutesDirect
                    .text(locale)
                    .contains(direct)
            );
            assert!(
                UiMessage::NativeDesktopLeafLabel
                    .text(locale)
                    .contains("SHA-256")
            );
            assert!(
                UiMessage::NativeDesktopRdpFrameUnconfirmed
                    .text(locale)
                    .contains(no_retry)
            );
            assert!(
                UiMessage::NativeDesktopRdpTemplateChanged
                    .text(locale)
                    .contains(not_connected)
            );
        }
    }
    #[::core::prelude::v1::test]
    fn upgrade_warnings_preserve_recovery_and_independent_consent_in_both_languages() {
        for (locale, prior, future, no_backup, old_reader, reselect) in [
            (
                Locale::English,
                "no writes",
                "subsequent changes",
                "creates no backup",
                "cannot open",
                "select the desired operation again",
            ),
            (
                Locale::SimplifiedChinese,
                "无写入",
                "后续更改",
                "不创建备份",
                "不能打开",
                "重新选择所需操作",
            ),
        ] {
            assert!(UiMessage::VaultV5Warning.text(locale).contains(prior));
            assert!(
                VaultText::VaultUpgradeReview(["7".into()])
                    .text(locale)
                    .contains(future)
            );
            let pair = UiMessage::VaultPairRecoveryWarning.text(locale);
            assert!(
                pair.contains("profiles.json")
                    && pair.contains("nexaterm-native-vault-v1.enc")
                    && pair.contains(no_backup)
            );
            assert!(
                UiMessage::PortableUpgradeSnapshotWarning
                    .text(locale)
                    .contains(old_reader)
            );
            assert!(
                UiMessage::PortableUpgradeSuccess
                    .text(locale)
                    .contains(reselect)
            );
            assert!(
                PortableText::MetadataUpgradeReview(["7".into()])
                    .text(locale)
                    .contains("7")
            );
        }
    }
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
