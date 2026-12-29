# 原生 SSH 跳板 B1 独立终端核心（显式单跳、无口令私钥）

对照 Tauri 固定主线的 jump_chain.rs 与 NyaTerm 6475556b 的父连接持有逻辑，复用当前 russh pin/auth/PTY/SFTP/exec transport，不增加代理/跳板库。此切片是公开核心 API `Connection::start_key_jump`，调用方必须提供同一 ProfileStore 中明确审核的两条完整 SavedProfile；在分配 worker 前重新读取整库核验 exact rows，拒绝同 ID、同地址、密码模式、代理路线或不合法目标。本传输 API 不负责保存跳板关系；后续独立 [保存跳板 B1](NATIVE-SAVED-KEY-JUMP.md) 已实现稳定关联和全目录复核核心。仍没有普通窗格的跳板选择/启动、自动解析其他节点、转发跳板或多跳。当前仅支持无口令私钥；遇到加密私钥会在其对应主机可信指纹核验之后明确结束，不提示一个可能误用于另一节点的口令。

先建立独立父 SSH，核验父 pin 后才读父私钥；父节点仅开目标的准确 direct-tcpip 通道，目标字符串交给父节点解析（IPv6去方括号、严格地址/端口），没有本机目标 TCP 或 DNS 回落。通道获服务端确认后用 russh connect_stream 对最终服务器再独立握手核验其 pin；然后才读目标私钥。只有目标节点开 PTY/shell/SFTP/exec；父节点不打开会话服务。每次尝试独立 owner，父 handle 持有至子会话寿命结束；常规/子握手失败时先关闭子后父，超时/取消则 worker runtime 销毁连接任务；已经发出的远端通道请求无法撤回，不重试或自动直连。

回归测试使用运行时合成 SSH keys 与仅回环的 parent/child：目标别名 .invalid 严格转给父节点，实际终端输出/字节及父节点零 session；父、子错误 pin 对应私钥已移除，确认不进入相关 auth，父错 pin 零 direct-tcpip；父拒绝时即使目标本机可达也没有直连，陈旧行、同 ID 或密码模式在 worker 前拒绝。未执行真实外部网络、真实 Windows/macOS GUI；跳板链持久元数据、精确 UI 复核、各跳凭据/代理、profile/恢复批量/隧道路由接线后续分切片。
