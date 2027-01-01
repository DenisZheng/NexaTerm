# 实验性外部远程桌面启动器（核心切片）

固定参考：Tauri `98fb921538c98163c545f67cdf0bb770ae5327be`（`src-tauri/src/rdp.rs` 363–454、476–641、774–930、973–1256、1352–1540；`src-tauri/src/vnc.rs` 153–251、276–421、624–801；`src/features/connections/ConnectionDialog.tsx` 1973–2008、2237–2269）。Windows MSTSC/ActiveX、Linux FreeRDP、macOS app handoff、noVNC WebView/relay 是不同实现，不把一种当全平台协议。Tauri 的 `raw_runner_args`、`raw_rdp_settings`、custom template、自动 ActiveX → MSTSC fallback 不移植。`vnc.rs` 681–716 的预览脱敏不能证明真实启动参数安全；本实现没有这些输入接口。

本切片只实现 `session_core::external_desktop`，无 GUI/保存配置/自动启动，没有新增依赖，不接 SSH vault、不读取/传递已保存的密码、用户名或私钥。没有内置图形 pane、VNC relay、ActiveX、RDP/VNC 协议实现或实现完整连接生命周期。**下文所有平台能力均为计划/本地文件探测与外部启动合同，不是已验收的远程连接能力。**

## 核心合同

1. `probe_runners()` 返回固定安装位置及 `present()`，纯文件系统探测，绝不执行第三方 `--version`、扫描端口、解析凭据。仅已知类型；不存在则明确不可用。Linux 同名 `vncviewer` 需要用户明示其为 TigerVNC；不能仅凭文件名断言供应商。用户需要确认安装来源、绝对路径与 TigerVNC 1.15/1.16 系列（不是本程序验签或版本探测结果）。MAC App 只接受明确已安装的 `/Applications/Windows App.app` 或 `/Applications/Microsoft Remote Desktop.app`（`Contents/MacOS`、`Info.plist` 在），不使用系统默认 `.rdp` handler。
2. `prepare_launch(&probe, host, port, tiger_version)` 检查协议和平台、绝对安装路径、可执行文件身份/mtime/大小、DNS/IPv4/IPv6（VNC 首版除外）及非零 u16 port。URL、userinfo、路径、任意 flags、换行、控制字符、zone ID、模糊数字 IPv4、无效域名直接拒绝，避免 .rdp 行注入与 argv 选项注入。DNS、端口是用户确认的连接元数据，不是凭据。Linux/VNC 固定参数包含 endpoint，因此 OS 进程列表可能看到目标，切勿把 secret 填入 host。无自定义传参或 shell。
3. 未来 GPUI 必须显示 `LaunchPlan` 的实际 `kind()`、`executable()`、`application()`、`endpoint()` 和 `tiger_version()`，明确告知外部程序、认证/显示限制及资源共享默认关闭，用户确认后才 `confirm()` → `ReviewedLaunch::start()`。计划/审批是 move-only，不可批量复用；编辑、取消、弹窗替换必须丢弃旧计划，不可将旧确认用于新目标。启动时再次检验同一文件身份/路径，runner 变化则要求重新确认，绝不自动换另一个。文件身份核对不是对同用户恶意进程、第三方程序/插件签名或系统安装完整性的防御。
4. `RunnerProcess` 持有唯一 `Child`，`poll()` 只返回本机进程状态，`cancel()` 只 kill/wait 自己持有的进程，不按名字/PID 搜索全系统，不影响 sibling。`ProcessRunning`/`ProcessExited` 并不代表已连通/断开远端；外部客户端可能 fork/detach，App不控制其后代和真实连接。macOS `open` 子进程状态为 `HandoffPending` / `HandoffSubmitted` / `HandoffFailed`，取消时 `HandoffUnknown`，绝不杀已经启动或原本存在的客户端。进程等待在后台，不阻塞 GPUI；清理失败需保留 owner 与错误，不能假装成功。Drop 清理尽力而为，进程和异常退出后的完整平台回收仍须真机测试。

## 平台与安全范围

| 平台 | RDP 外部路径 | TigerVNC 外部路径 |
|---|---|---|
| Windows | 通过 Win32 GetSystemDirectoryW 获取 `mstsc.exe`（不用 PATH）；专用 .rdp + `/prompt` `/public`；严格服务端认证，CredSSP 支持启用、禁共享资源；不读取系统凭据库 | Program Files 中 TigerVNC/vncviewer.exe；须用户确认实际 TigerVNC 版本/来源 |
| Linux | `/usr/bin`、`/usr/local/bin` 的 xfreerdp/wlfreerdp（含 `3` 后缀）；X11/Wayland 各检查 DISPLAY/WAYLAND_DISPLAY。`/sec:nla` `/cert:deny`、禁剪贴板/驱动器/音频。首版只允许有实际本地控制台 stdin/stdout/stderr 的外部凭据提示；直接从无终端 GPUI 启动会明确返回 `CredentialPromptUnavailable`，需后续独立审查 GUI askpass，不将 headless 失败当完成 | 已知 `xtigervncviewer`、`tigervnc-viewer`、`vncviewer` 绝对安装位置；需 DISPLAY，包括可用的 XWayland；不声称原生 Wayland VNC |
| macOS | `/usr/bin/open -a <经确认的绝对 app 路径> <私有.rdp>`；仅 handoff，认证/窗口交由客户端；不能用 open exit 推断连接；App 位于固定 /Applications，其他安装位置暂不支持 | 仅 `/Applications/TigerVNC Viewer.app/Contents/MacOS/TigerVNC Viewer`，安装/版本须确认，不支持未知 RealVNC CLI |

TigerVNC 固定使用 `-SecurityTypes=X509Vnc,X509Plain`，不会回退经典 VNCAuth、None、匿名 TLS 或其他非 X509 认证；`Shared=1`，关闭双向剪贴板、主选择、自动重连。不接受旧服务器弱认证，也不伪称所有 VNC 实例可用。外部客户端实际信任库、证书 UI 和用户设置仍由客户端控制，NexaTerm 不替代其证书验证/授权及不能保证外部程序不使用其自有凭据。清除受已知 CLI 文档支持的 `VNC_USERNAME`、`VNC_PASSWORD`、`VNC_VIA_CMD`、`FREERDP_ASKPASS` 继承项；未把 App vault 内容复制到子进程环境或 argv；其余系统环境为显示服务所需，不是沙箱。外部程序没有收到任何 NexaTerm 已保存的秘密。

`.rdp` 只含固定白名单和规范化 endpoint；不含密码/用户名、RemoteApp、Gateway 或 raw settings。私有随机目录、create_new、同步关闭错误回执，Unix 目录及文件权限限定本用户；以当前文件真实 identity + mtime + size 识别创建对象，不递归删目录，不清理可观察到的替换/重解析路径。单进程不能把对恶意同 UID TOCTOU 的路径检查变成原子 compare-and-unlink；用户私有系统临时目录及操作系统 ACL 为边界。macOS LaunchServices handoff 结果后保留无密码文件 60 秒再尽力清理，App提前崩溃可能遗留该无密码文件；不能承诺客户端已消费它。Windows/macOS 真实客户端如何解释 `.rdp` 验收待做，不把 `enablecredsspsupport` 作为对所有客户端版本强制 NLA 的证明。

官方接口参考：
- Microsoft MSTSC [命令文档](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/mstsc)（connectionfile、/public、/prompt）。
- FreeRDP [实际命令参数源码](https://github.com/FreeRDP/FreeRDP/blob/master/client/common/cmdline.h)（sec:nla、cert:deny、clipboard、drives）及 [解析器](https://github.com/FreeRDP/FreeRDP/blob/master/client/common/cmdline.c) 的凭据 argv 风险说明。CLI flags 版本/真实 console 登录须逐平台实测。
- TigerVNC [官方 vncviewer 手册](https://tigervnc.org/doc/vncviewer.html)（host::port、SecurityTypes 包含弱默认、clipboard/primary 默认开启、Shared、ReconnectOnError；文档也列 VNC_USERNAME/PASSWORD 环境输入）。真实 Windows/Linux(macOS X11/GUI) 的 fallback/error UI、证书拒绝需用指定版本验证。

## 验收边界与后续

本切片自动测试仅合成：严格 endpoint/argv/rdp 内容、不可用与未确认版本、文件创建/原身份、实际本机 benign child argv capture/exit 7、spawn 错误、两个 sibling 的单进程 cancel/reap、handoff 状态。没有启动真实 RDP/VNC/SSH，未读取任何实际 `.rdp`、系统 VNC 配置、真实凭据或访问真实服务。需要 GPUI 显式入口/确认/错误与 child manager 接入，以及 Windows/macOS(Intel/ARM)/Linux(X11、Wayland/XWayland) 每个 runner 的真实互操作、客户端安装版本、证书错误、不支持认证、连接成功、取消/窗口关闭/进程退出与资源生命周期证据，不能标成全部对齐。Tauri A11 在 `2026-10-04` Windows fixture 验收通过，明确 macOS/Linux 未完成，不能作为 Native 证据。

### X11 独立切片（尚未实现）

Tauri `src-tauri/src/x11_forward.rs` 48–120、122–207、232–331：读取 xauth cookie，随机假 cookie，接收服务端 X11 SSH channel 后验证/重写 MIT-MAGIC-COOKIE-1 再转本地 Unix/TCP socket；`terminal/session.rs` 322–348、427–458 在 PTY 后 request_x11，拒绝/超时 fail closed。原实现 xauth spawn_blocking 超时不保证终止子进程，任意 TCP/Unix target 与 cloned config/Debug cookie/clear 后转发关闭需要额外审计，不能直接照搬。Native `session-core/src/transport.rs` 当前 Pin handler / PTY→shell 需单独接入。

同类参考 [NyaTerm 固定 6475556，transport/x11.rs](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-transport/src/x11.rs#L633-L704)：先验证每-session假 cookie再获取本地 X server，secret zeroization、生命周期句柄。参考其思路，仍应坚持本地真实 cookie 必需、禁非本地TCP/任意 Unix socket、显式用户 opt-in/受信任SSH host+连接代次、未授权/恶意/过量 channel fail closed、超时/取消/重连和连接 sibling 隔离。不实现或分发 X server。Linux X11 socket+xauth；macOS XQuartz launchd socket；Windows VcXsrv loopback+xauth。原 Tauri A13 只有 Windows VcXsrv 真实图形操作的维护者验收及 Linux 合成 fixture；Windows 出图不是 macOS/Linux 通过。X11 forwarding 让受信任的远端图形程序接近本机 X server，存在本地窗口输入/剪贴板/画面风险；不能通过 `xhost +` 或无 cookie 方式启动。

## GPUI 实验入口（后续独立切片）

`desktop/src/workspace/external_desktop_ui.rs` 实际侧栏入口“RDP / VNC（外部）”。开启仅提交后台固定安装路径元数据探测，没有执行 runner（包括 `--version`）、网络连接、读密码或创建 SSH pane。协议初始未选，必须先选择 RDP 或 VNC，再选列表中具体 runner 的类型、完整绝对路径（macOS 同时显示具体 App 路径）；不可用或路径不能无损审核则禁用。TigerVNC 同名程序不能判定供应商，必须人工确认确为可信安装的 1.15.x/1.16.x。没有自定义 runner/参数/脚本/密码/用户名/私钥输入。第二步只构造审核计划并显示 core 的规范化目标、确定路径、版本承诺及上述各平台安全/可用性限制；第三步重新明确点击确认才消耗 move-only approval。

审核绑定面板 token、审核 token、原始输入/协议/runner 索引/版本、当前 WindowId/TabId/pane/generation/files_context/close_epoch；输入改变、取消、窗口失活/焦点移出/IME 组合中或其他表面出现，旧按钮不得启动。Core 再检查实际 runner identity/路径，变更则显示需重新探测审核。`launcher_panel_open` / `launcher_surface_clear` 共用于 Telnet 与外部桌面，原有 AI、凭据库、显示、Monitor、Docker、定时任务、诊断、隧道、命令库、快照、文件、工作区会话入口等互斥门仍在实际 handler 内检查。MobaXterm、组连接、全局搜索等通过 profiles_visible/allows_open_connection/selection_idle 等共用门阻止。没有修改 ProfileStore/PaneSession schema 或给这些系统新增外部 runner target。

运行管理使用 `Admission` 一次性 CAS 与取消 revision；取消若在 admission 前完成，start closure 永远不调用。之后取消按一次确切所持有的 Child 处理，旧请求回执不能回答最新取消；控制失败保持 owner 并展示错误，只有新用户取消可重试，不自动重新启动。Worker 独立保存实际 child 与回执，切换/关闭底层 Terminal tab 或外部客户端夺取焦点不销毁已提交的启动记录。窗口关闭尝试先请求取消并等待终态；尚未得到回执不关闭窗口，回执丢失需明确承认状态未知；macOS open 成功仅为交接提交，不杀整个 App，不从 PID 或退出码推断远端连接/认证/断开。已结束记录须主动关闭，重新创建需完整审核，旧执行按钮不能重放。不保证管理已脱离 launcher 的后代进程；GPUI/系统进程强退只能 best-effort cancel 本地所持有 Child。

新增 UI 逻辑测试使用完全合成的 raw review、one-shot admission、cancel revision、控制失败/回执丢失、严格错误/交接文案，另以当前测试二进制作为无副作用 benign child 测试两个实际后台 owner 的独立取消，不启动真实 mstsc/FreeRDP/TigerVNC/open/X11/SSH。构建和测试结果应查运行日志；真实 GPUI 窗口布局、路径安装、客户端凭据提示、证书拒绝、平台真实互操作与窗口交接/退出仍待各平台验收。本切片明确保持 Linux 无真实本地控制台返回 `CredentialPromptUnavailable`，不称普通桌面启动的 FreeRDP GUI 登录已对齐。X11 仍独立未实现。

### English / Simplified Chinese presentation

The external RDP/VNC runner selection, local path probes, explicit
client/version/security review, saved template picker, and launch/cancel/
terminal receipt surfaces use typed English/Simplified Chinese presentation.
The 78 new static keys and three dynamic messages retain raw template labels,
selected endpoint, runner/version and executable/application paths; raw
protocol and approval/choice identities are unchanged. Stored notices are
typed and render under the current locale. A local process running/exiting,
macOS open handoff submitted/failed and unknown/lost receipt remain distinct
from authentication, remote connection, or termination of the external app.
No behavior, schema, runner detection/invocation, credential policy or
fallback rules change. Pure tests cover both locale receipt interpretations
and exact raw label/exit code preservation. The dynamic message source also
passed an independent extracted std-only fixture; complete desktop
compile/regression and real external-client acceptance remain separate.
