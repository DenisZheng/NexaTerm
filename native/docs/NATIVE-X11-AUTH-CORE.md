# 实验性 X11 forwarding 身份认证 / owner core（未接入）

**此独立 auth/lease 切片完成时没有原生 X11 功能入口、真实 X server provider、SSH X11 request/handler、凭据读取或实际跨平台互操作。** 后续真实 russh 请求/handler 的合成 transport 切片见 [NATIVE-X11-SSH-TRANSPORT.md](NATIVE-X11-SSH-TRANSPORT.md)，仍无生产 provider / GUI。 本切片 `session_core::x11` 只实现独立协议 admission/验证/重写/本地流生命周期，并可用于未来经过审查的 transport。实验性按钮仍应保持禁用，不以本地合成验证声称 Tauri 功能已完全对齐。

## 固定源码参考与为什么局部重用

- Tauri `98fb921538c98163c545f67cdf0bb770ae5327be`：[`src-tauri/src/x11_forward.rs`](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/src-tauri/src/x11_forward.rs#L48-L118) 通过 MIT-MAGIC-COOKIE-1 假 cookie -> 真实 cookie 替换、`read_exact` 和 `copy_bidirectional` 实现已有 forwarding；L122–207 的 xauth `spawn_blocking + timeout` 不保证超时杀掉本地子进程；L277–331 允许任意 TCP/Unix path；L342–425 通用长度解析。`clear()` 只清 config，既有已克隆 config 的 relay 不等于被撤销。`terminal/session.rs` L322–348 在认证前准备 xauth，L427–458 认证/PTY 后 request_x11，失败清理。`server_channel_open_x11` L142–155 直接 spawn 每个 incoming channel。参考它的标准请求及 cookie 替换语义，不移植任意 display/无界 task/日志与 clone secret。
- NyaTerm `6475556b04626acc5d33ef460af134be4e57b7ac`（Apache-2.0）：[`crates/nyaterm-transport/src/x11.rs`](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-transport/src/x11.rs#L633-L704) 在验证每 SSH session 的 fake cookie 后才获取本地 server/真实认证；L63–85、L445–504 有 redacted debug/零化/增量认证重写思路。仅参考架构和标准字段；本实现独立严格 11.0 + MIT cookie setup，未复制其 optional/no-auth cookie、display fallback 或 provider/外部运行时。
- [RFC 4254 §6.3](https://www.rfc-editor.org/rfc/rfc4254#section-6.3) 是未来 SSH channel request 与 X11 channel lifecycle 合同。该 RFC 建议用随机假 cookie 并在连接到来时验证替换；未请求时须拒绝 X11 channel。RFC 将已打开的 X11 channel 与 session channel 视为独立，本产品明确关闭该转发 owner 时会主动撤销既有 relay，属于更严格的本地资源授权策略，不能假设 SSH session close 自动关闭 X11 channel。Native 已使用 russh 0.61.1，不引入另一 SSH 栈。恒时 cookie 比较直接复用 Cargo.lock 内已有 `subtle 2.6.1`（锁文件只有 session-core 直接依赖引用变更，附 crate 原始 BSD-3-Clause license）；随机源用已有 `rand::rngs::SysRng`，零化用已有 `zeroize`，有界流和取消用已有 Tokio/tokio-util。

## 核心合同

1. `LocalDisplay::parse()` 只接受明确 Linux 本地 Unix 格式 `:N[.screen]` / `unix:N[.screen]`，规范化为 `:N.screen`；路径固定 `/tmp/.X11-unix/XN`，拒绝任意主机、TCP、URL、无效数字、任意路径、环境变量/default/fallback。`capability()` 是 **LinuxLocalUnixCore 或 DeferredPlatform**；不是本地 socket 存在/已连通判断。
2. `PreparedX11::prepare()` 仅 Linux build 支持，使用系统 CSPRNG 生成单 SSH 尝试 16-byte fake cookie，move-only、无 Debug/Clone/序列化。`request_cookie()` 返回非 Debug 的零化字符串 wrapper，仅可提交 fake cookie，从不提交真实 X authority。未来调用方必须先经过用户明确 opt-in、当前 SSH trusted-host fingerprint、当前 session generation；将其 weak `Dispatch` 注册到准确 handler。`activate_after_ack(Accepted)` 必须来源于匹配的 SSH request **实际 positive reply**；send future 成功不代表 request acknowledged。拒绝/未知/超时消费并撤销 token，重连不能复用 owner/fake cookie。
3. `Dispatch::try_channel()` 同步返回 move-only `ChannelLease`，可在 SSH handler 入口拒绝未激活、已关闭、超额、过期 owner，而不创建无限 task 或触碰本地 provider；上限每 owner 同时 4 个（含尚未读 setup 和 parked lease）。`ForwardOwner` 唯一拥有权、weak dispatch 不续命，撤销/Drop 设置 active=false、cancel token、关闭 semaphore；已持有但未运行的 lease 同样不能启动 provider。
4. `ChannelLease::relay()` 先有界 `read_exact` 12-byte header，要求 X11 11.0、`l`/`B` 字节序、MIT-MAGIC-COOKIE-1 18-byte name、16-byte auth data；仅有 48-byte固定栈零化 buffer，异常长度/协议/版本先拒绝，协议正确才读剩余 36 bytes，`subtle::ConstantTimeEq` 比较假 cookie。不会因为 missing/bad auth、错误长度、过期、未激活、setup timeout 触碰 real cookie/provider。后随数据不被过读。校验通过并再次检查 active/cancel 后，才在 cancellation-first `select!` 中 poll local acquire future。`LocalPeer` 必须返回确切 display、可取消 stream 与 move-only real cookie；拒绝错误 display、全零 cookie、与已让远端知晓的 fake cookie 相同的 real cookie。泛型 provider 属受信任调用方，不是生产连接器或任意 socket 配置入口。
5. 仅在对本地流写 setup 前用真实 cookie 替换假 cookie，归零 header reserved/padding，不向远端发送真实 cookie；真实 cookie/整个 setup buffer 写入后立即释放零化，无保存、Debug、错误正文或 payload 日志。读取 setup、获取资源、初始化本地流各 3 秒上限；relay 使用 Tokio 有界 `copy_bidirectional`，活跃 owner 关闭时取消并释放本地 stream，即使远端无 EOF。远端 stream shutdown best effort 200ms，未来 SSH transport **仍需明确发送准确 channel close 并处理 callback/handler 生命周期**。异步 provider 必须可取消，不能在 future Drop 后放任外部子进程、socket 或 detached task 活跃。一旦 acquisition 与取消并发进入，仍有极短已获准 local acquire 的竞态；cancellation-first select 丢弃该 future/stream，不保证已开始的 OS 操作从未发生。预撤销/未获授权/坏 cookie/未通过认证则绝不调用 provider。

## 平台、真实 connector 及权限后续

| 平台 | 此切片状态 | 将来验收范围 |
|---|---|---|
| Linux X11 | 本地 Unix syntax+协议 core；未接入 | 明确用户授权的本地 X11 socket，经 `symlink_metadata`/socket type、固定 `/tmp/.X11-unix` 可信路径、UID/peer identity 与实际 Xauthority 匹配审查；XWayland 也是实际 X11 server 而非原生 Wayland 协议。验证真实 server、xauth、GUI、剪贴板/本地输入风险、host pin、取消/重连 |
| macOS（Intel/ARM） | Deferred | 仅真实 XQuartz 安装及正确 launchd socket（不是任意 Unix path）；macOS 版本/架构、MIT cookie、Xauthority 与 display identity、实际窗口、关闭与 sibling 需独立测试 |
| Windows x64 | Deferred | 仅明确本地可信 X server（如 VcXsrv）+ loopback + 真实 xauth，拒绝 non-loopback/无 cookie/default localhost fallback，实际显示与资源关闭需独立真机验收；WSL/WSLg 不等同 Windows native X server |

实际 provider 尚未实现：必须在 fake auth 验证之后，从确认的当前本机 display 解析唯一确切 real cookie（不能像旧 Tauri 仅以 display number 匹配第一个条目），绑定 local display/authority identity，拒绝歧义、无 auth、错误协议或读取失败。审查系统可执行 `/usr/bin/xauth`（显式已知绝对路径，不遍历任意 PATH），使用结构化固定参数、短时有界 stdout/stderr、无秘密日志、可杀并回收所持有的确切子进程；不要执行 `xhost +`、改 Xauthority、自动创建无认证 server 或替用户修改 DISPLAY。后续 xauth numeric record/本地 display provider 应使用 synthetic fixture 验证，不读用户真实 Xauthority。本模块不运行/依赖 xauth。若实际平台缺失这些条件，明确不可用而不是降级。

未来 transport：在 `Pin` handler 上精确绑定 per-session weak Dispatch，明确用户批准的可信 host key、连接 generation 后发送 `request_x11(want_reply=true,single_connection=false,proto=MIT-MAGIC-COOKIE-1,fake_cookie,screen)` 并实际等待匹配 `ChannelMsg::Success`；拒绝/超时/未确认撤销。russh 0.61.1 的 owned String request boundary 必须确认不输出 fake token（现有 log max_level_info，但仍需源码审计）。incoming 未激活/超额应在 callback 同步关闭真实 SSH channel，不信 originator 字符串，不开放额外 listener、不自动注入 `DISPLAY` 或 shell 命令；已获 lease 的 worker 持有 exact channel，退出/reconnect/owner revoke 先停止 X11 再释放 SSH；SSH mux、jump、proxy、reverse forward、SFTP/exec 不能自动继承。明确关闭、重连、多个同 display pane、撕裂 channel/owner、响应匹配、负例零 provider、X server 不可用等证据。不要将 X11 与 RDP/VNC 外部 launcher 混为一谈。

**安全边界：** 一旦用户允许某可信 SSH 主机使用本地 X11 forwarding，该远端可以获知 fake cookie，并经当前转发接近本地 X server，可能看到或影响本地窗口、键盘、剪贴板等（取决于 display/server 的实际隔离能力）。cookie rewriting 不会让已授权恶意远端变得安全，不可承诺沙箱。默认关闭、显式审阅本地 display/远端 host fingerprint、一 session 一 owner、可立即撤销；建议用户使用隔离的本地 X server 实例。不能通过关闭认证扩大兼容性。

## 验证边界

自动测试仅合成：严格 display parser、正反字节序 11.0 setup、wrong/cross cookie、坏长度/版本/协议/截断、未激活/拒绝/未知/已撤销/owner drop、四 lease 上限、parked lease 撤销、setup timeout 零 provider、local acquire timeout 和 revoke 释放 provider、本地 setup 写入超时后不自动重试/释放 exact lease、错误 display/zero/与 fake 相同 real cookie 零本地写、fragmented setup 后的 tail 双向不丢、两个 owner 同 display 独立取消。真实 UnixListener 私有临时 fixture 在当前 sandbox bind 返回 EPERM（该结果不能算通过），改用不 bind/listen 的 UnixStream socketpair 合成验证（通过），真实文件路径 bind/connector 仍由 host CI 单独验收。没有访问真实 X server、真实 Xauthority、真实 SSH 或网络服务。当前结果是协议/生命周期核心，不是跨平台/真实 GUI/完整 SSH forwarding 通过。
