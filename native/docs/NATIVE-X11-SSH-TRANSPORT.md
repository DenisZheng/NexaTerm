# X11: 专用 SSH 请求/通道和 owner 生命周期（合成 transport 切片）

基线为 X11 auth/lease core [`NATIVE-X11-AUTH-CORE.md`](NATIVE-X11-AUTH-CORE.md)。**此切片实现真实 russh 请求和 incoming channel 逻辑，但生产 provider / Xauthority 审核尚无，UI 仍禁用。** 仅 Linux 当前本地 Unix display core 可准备 token；Windows/macOS 暂缓。不是完整 X11 功能、没有修改 SSH ProfileStore、PaneSession schema 或 GPUI，也不照搬 Tauri 的自动 fallback/环境读取。

## 专用 per-owner route 和真实 ACK

- `Connection::start_reviewed_x11(ReviewedX11Attempt, viewport)` 仅消耗 opaque move-only `ReviewedX11Attempt`；字段全私有，包括完整已审核 `Target`、本次 `AttemptInputs`、唯一 `PreparedX11` 和私有受信任 provider。**当前没有任何 public/production constructor，只有模块内合成测试可以 mint token。** 后续独立 real-provider/review slice 必须绑定确切可信 SSH endpoint/user/auth/fingerprint、本地 display 与 Xauthority identity，再允许产品入口；不能接受任意网络/路径/closure 配置、profile 自动开启或复用上一条 token。这个入口不等于当前可在产品启动 X11。
- 直接 SSH only，拒绝 proxy/jump/vault/batch 隐式继承；普通 SSH、测试连接、认证代理/反向转发和 jump/vault 路径中 `Pin.x11=None`。`connect_authenticated_with_dispatches` 复用既有新握手 `Pin.check_server_key` 与本次明确认证方式，先核对可信 SHA-256 fingerprint，再进行认证；不因 X11 放宽 host key、尝试其他认证或自动直连 fallback。只注册 weak 未激活 dispatch，认证前/PTY 未确认/X11 ACK 未到时任何 incoming X11 都不能获得 local provider。
- 在准确终端 channel 上依次等待现有 PTY 正回执，再发送 `request_x11(want_reply=true, single_connection=false, MIT-MAGIC-COOKIE-1, fake_cookie, screen)`。`request` future 返回仅表示送入 russh 消息队列，实际 `ChannelMsg::Success` 才允许 `PreparedX11::activate_after_ack(Accepted)`；拒绝/超时/取消/关闭都撤销，明确失败，不启动 shell、不回落无 X11。RFC 4254 channel-specific reply 无 request type ID，因此此实现仅一个在途请求，按准确 channel 的 FIFO 顺序关联 PTY → X11 → shell；恶意已信任服务器仍可能提供不实回执（不得把回执当 server 身份证明或把 X11 开放给不可信远端）。Shell 自己仍要等原有 pump 的正回执才 `Status::Connected`。
- russh 0.61.1 源码 `channels/mod.rs:265–281` 将 fake cookie 转入普通 String（库未承诺该副本零化；核心自己的 RequestCookie 零化，不发送真实本地 cookie）；`client/mod.rs:1428–1443` 和 `client/session.rs:144–166` 序列化 X11 请求，未见 info/error 记录 token，现有 Cargo `log max_level_info/release_max_level_info` 禁用 Debug/Trace。不要扩展日志/把 `ChannelMsg` 作为 Debug 输出。真实 local cookie 只在通过 fake auth 的本地 X11 setup 中使用，不进入 SSH request、终端历史或 profile。

## Incoming channel 与撤销

russh 0.61.1 `client/encrypted.rs:736–754` 在 `server_channel_open_x11` callback 之前已经发送 OPEN_CONFIRMATION，因此本实现对未请求、未激活、已撤销、超额、过期或队列关闭的 incoming 立即调用**确切** `session.close(channel.id())`；不能宣称 wire 上是 OPEN_FAILURE。不使用不可信 originator 地址作为本地连接目的地。不等待、不在 handler 建立 socket/xauth；`Dispatch::try_channel()` 同步拿 move-only lease 后 `try_send` 到容量 4 的队列，driver `JoinSet` 限制 4 active tasks（已经完成 relay 但等待 close 的 task 仍占 slot），避免恶意 channel 大量排队或 spawn。每 owner 的 auth/local relay lease 本身仍最多 4；shutdown 剩余关闭任务也仅有队列上限。正确 fake cookie 才触及未来本地 provider，全部 auth/timeout/zeroization 继续由 `x11::ChannelLease` 保障。

每个 accepted channel 使用 `channel.split`，保留写半 `write`，以 `tokio::io::join(read.make_reader(),write.make_writer())` 完成流转发；正常结束、错误 cookie、provider failure、撤销均在 relay 后 `timeout(CLOSE_LIMIT, write.close())` 显式发 SSH close。`russh::Channel::into_stream` 的 close-on-drop 或 shutdown EOF 不能代替该显式 close。若整个 SSH transport 已断开/任务强制取消，close 为 best effort，不能声称收到远端 ACK。

每个 `Connection` 可选 revoke-only token，`cancel()` / `Drop` 立即取消准备/active owner；不会提供另一个会话 activation 或假 cookie。`PreparedX11` 不允许在已撤销时激活。正常 `transport::run` pump 结束后先 revoke X11，driver 关闭 queue，停止当前 relay，关闭 queued channel 并有界等待（超时 abort 剩余 task），再进行既有 SFTP/exec/SSH disconnect 清理。启动请求未成功即失败或 runtime 提前销毁仍通过 RAII revoke/transport drop（无法承诺断网时每个 channel close 已送达）。RFC 4254 §6.3 的 X11 channel 独立于 session channel；这里产品明确撤销当前 owner 时主动关闭其 X11 channels，不能依赖 session channel 自动关闭。

## 证据与限制

合成 Linux 测试以 `tokio::io::duplex` 承载**真实 russh 客户端/服务端 SSH 握手、加密、固定 host key 核验、synthetic password、PTY/X11/shell requests 和真实 SSH channel**；所有密钥为运行时生成、password 和 real cookie 为无价值 fixture，server 只回 ACK/固定字节，绝不执行远端 shell 或打开真实网络。无需 TCP/Unix bind，无任何真实 SSH host、X server、XAUTHORITY、用户数据或生产凭据路径。覆盖普通 SSH unsolicited channel 显式 `ChannelMsg::Close`；X11 真实 ACK 前 early close（零 local provider）；正确正回执后 wrong/cross-owner cookie 未获本地 provider；有效 fake rewrite real + tail 和反向 bytes；owner revoke 真实 close、同 display sibling 独立、late channel 拒绝；失败/撤销等待 ACK（late success 也未激活、无 shell）；错误 pinned fingerprint 在 auth/PTY/X11 前停止。实际运行日志另存，不能把编译/合成等同真实 X11 GUI 验收。

下一阶段单独实现受约束 Linux local provider：不能生产公开 arbitrary Provider 或仅凭 display number 取 xauth 第一个记录；用户明确选择本机可信 X server、local display 和 authority identity，固定系统 xauth 或成熟 parser，严格唯一 FamilyLocal/host/display/protocol/16-byte cookie、只读有界、可取消不留下子进程；固定本地 Unix socket 及 peer/path/UID 检查，无TCP/env/default/无cookie fallback。真实环境或权限不符合则明确不可用。随后才是 GPUI 显式 opt-in/review tied to exact saved target+generation、可见失败和关闭回执、Linux实际X server及macOS XQuartz/Windows VcXsrv独立验收。当前 API 保持 opaque 仅 synthetic proof，生产入口未开。
