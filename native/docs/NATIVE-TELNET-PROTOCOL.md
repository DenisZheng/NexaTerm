# Telnet 实验协议：原生兼容解析核心

沿用固定 Tauri 98fb921 src-tauri/src/terminal/telnet.rs:182–257, 296–340 的 IAC ECHO/SGA/NAWS 和 CR、LF、CRLF、DEL/Ctrl-H 行为。这是独立的纯协议核心，暂不建立 TCP 连接、打开窗格、读取凭据或配置。

- 分片 IAC、WILL/WONT/DO/DONT、子协商及 IAC 字面 FF；仅 ECHO、SUPPRESS-GO-AHEAD、NAWS，拒绝其他选项。不解析认证、ENVIRON、终端类型或加密降级。重复已启用协商不重复发送；DONT NAWS 后停止尺寸更新。
- NAWS 按真实 Viewport 的列/行大端编码，FF 双写，仅在服务器同意 NAWS 之后发送；resize 与下一步终端实际 viewport 一致。
- 普通用户输入根据明确 CR/LF/CRLF 与 DEL/Ctrl-H 选项转换；同次输入 CRLF 是一次回车。终端自动协议回复只转义 FF，不按用户回车/退格设置篡改。输入/协商分块与持续子协商均有64KiB界限；超限退休，拒绝后续数据。
- Telnet 是明文、无 SSH 相同级别的可信主机认证。后续实际连接必须在用户明确审核主机/端口和明文风险后单次发起，不能回落 SSH/自动选凭据；关闭/失败/取消/重连与普通 SSH 实例、SFTP、广播、exec 隔离。当前没有真实服务器、未接实际 TCP/GUI/真实协议设备。
