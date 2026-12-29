# 原生 AI provider 协议边界（首个纯核心切片）

固定 Tauri 98fb921 的 src-tauri/src/ai_assistant.rs:1326–1400 (OpenAI compatible Chat Completions / Anthropic Messages), :1423–1570 (SSE), :1571–1648 (URL normalization), :1662–1717 (system + explicitly reviewed attachments) 为行为参考。在独立原生 session-core 中复用现有 Cargo.lock 的 url 2.5.9 解析，暂不引入新的 HTTP client 或真实网络连接。

- 模型和实际请求 URL 在审核前确定；支持 HTTPS 与明确数值回环 HTTP（不接受外网明文、URL 用户名/密码、query、fragment、编码路径分隔符）。后续传输必须标准校验证书、禁止 redirect/自动 fallback/自动重试，不把 key 进入 URL、日志或持久化。当前没有网络、没有 API key 接入。
- 请求只接收显式 caller 提供的已完成 user/assistant pairs（最多64）以及当前问题；context block 不明确 opt-in 则拒；无自动采集终端/历史/剪贴板。限制单条32KiB，附件最多16、每条32KiB/20k字符，完整 JSON 256KiB；不截断或变造用户审核文本，不支持 tool/system 注入。必须后续由 UI 将该精确 endpoint/model/正文和 context 与新鲜 owner/generation/单次审核绑定。
- SSE 支持 UTF-8 字节碎片、CR/LF/CRLF、多个 data 行、评论；64KiB event/4MiB wire/1MiB output。OpenAI [DONE]、Anthropic message_stop 是明确完成。仅 EOF 或 finish_reason 不算完整；错误、超限、取消、工具调用和未知内容类型均明确失败，不返回错误 body，绝不执行服务端提供的命令。输出仅供显示和用户独立审核。
- 当前为纯核心协议测试，不含实际 HTTP/TLS、test/list models、provider config 存储、聊天会话/UI、命令风险评估/建议 UI 或完整 AI/MCP；这些仍为后续切片。未连接真实提供商、未读取本机/远端秘密，未发送上下文。
