# 原生代理握手核心（尚未接线到配置及 SSH 界面）

`session_core::proxy` 提供单次 HTTP CONNECT 和 SOCKS5 CONNECT，可将握手完成的原始 TCP 流传给 russh `connect_stream`。代理端点和目的端点单独验证，支持 ASCII DNS/IPv4/IPv6，IPv6 HTTP authority 带方括号；本地仅解析代理 DNS，取一个地址，不直接连接目标、不回退/重试。SOCKS5 域名由代理解析，HTTP CONNECT authority 交由代理。一个 10 秒绝对期限涵盖代理解析/TCP/完整协商，取消优先，丢弃连接；DNS 库底层已发查询可能仍结束，不能保证撤销代理流量。

HTTP 必须完整 CRLF 分隔响应且 8KiB 内、实际 200–299、规范 status/headers，拒绝中间响应/重定向/挑战/恶意字段，不吞掉粘合 SSH greeting。SOCKS5 只提供明确选中的一个方式（无认证或单次用户名口令 RFC1929），核验版本、method、认证回复、REP、RSV、ATYP 和准确长度，再保留后续 SSH 字节。HTTP Basic 亦需显式提供本次用户名/口令，不自动回应407。用户名密码受 1–255 UTF-8字节及控制字符限制，Basic 用户名拒绝冒号。凭据所有权单次、无 Clone/Debug/序列化/日志；应用层请求/编码缓冲预分配且 Zeroizing，不宣称操作系统或网络全程零化。**HTTP CONNECT 和 SOCKS5 用户口令在代理链路上明文发送（Basic Base64不是加密），仅使用明确授权且可信的代理；无 TLS 代理传输。** SSH 本身仍须调用现有目标指纹和认证路径；代理认证不是 SSH 目标认证。

使用真实回环 TCP 模拟代理，不连接任何实际代理或目标。测试覆盖半包、粘包、拒绝和缺失响应、8KiB、错误方法/凭据/参数、IPv4/IPv6/域名、双向字节、绝对deadline/cancel、不重试；目前追加单次 SSH 登录测试路径及实际回环 SSH；没有已保存代理配置、终端/隧道代理路由、GUI 或 Windows/macOS 结论。


单次 test_login_through_proxy 复用现有独立连接测试 worker、同一可信主机指纹及认证守卫，不启动 SSH 会话通道。明确代理失败分型（不包含原始响应/凭据），拒绝后不直连。实际 HTTP 代理到运行时 SSH fixture 验证正确指纹/私钥真实认证、错误指纹（同时移除本地测试私钥）零认证/零 session、403 后真实目标监听器零连接；都为回环合成夹具。普通直连测试路径保留。后续接入保存连接配置、交互终端和转发/跳板前须保持逐目标主机指纹优先与一次性凭据绑定。
