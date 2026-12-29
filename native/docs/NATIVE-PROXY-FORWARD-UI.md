# 独立 SSH 隧道的单次代理认证输入（A2）
基于原生 A1 AttemptInputs 及三种独立转发 start*_with_inputs，固定、本机动态 SOCKS5、远端反向共享既有安全连接核。首次确认审核规则仍以空输入进入核心；认证代理缺输入时返回 typed ProxyCredentialRequired，不会打开代理 socket、监听或注册转发。拒绝时不回退直连。

- 只在来源任务真实返回 ProxyCredentialRequired/Rejected 时提供两项代理字段（均遮掩、禁用上下文菜单）；不显示、不读取 SSH 密码/私钥口令。只有来源任务已核对 SSH 指纹并返回 PasswordRequired/Rejected 或 PassphraseRequired/Rejected，才显示对应 SSH 输入；认证代理情况下本次必须重新提交完整的代理用户名及密码，旧输入决不复用。新尝试由核心再次核对 SSH 指纹后使用 SSH 凭据。
- 复核来源是精确任务 ID、完整已保存 Profile、ForwardRuleSpec、保存规则的 ID + 完整已读取 revision 文档（如来自保存规则）、独立 nonce、窗口草稿/标签/窗格 generation/close epoch。确认前重新读取精确 Profile 和规则；规则变化时安全拒绝，不重定向。每次提交后清理输入/撤销历史、退休来源 ID，启动失败不自动重试。
- 失活、离焦、选项或规则编辑、切换任务、面板关闭、窗口关闭和来源运行代次变化清理字段；IME 合成中拒绝确认。本机 UI 不缓存、持久化、日志记录或自动填充任何凭据；不能声称 GPUI 或协议栈的所有内部内存均已零化。
- HTTP Basic（Base64）和 SOCKS5 用户名/密码协议在代理链路上使用明文等价凭据；仅使用可信代理和可信网络，不把代理字段写入保存规则。用户须显式确认每次。
- 反向转发 RemoteCancelUnconfirmed 和 exact window acknowledgement 语义保留，异常不作为可重试认证状态。
- 实际 Windows/macOS GUI、多个输入之间焦点交接/IME、隐藏输入和用户审核体验仍需真机验收。自动测试为本地状态机及既有 loopback 合成 fixture，未连接实际代理或 SSH 主机。
