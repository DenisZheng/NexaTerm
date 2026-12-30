# AI 提供商和对话本地目录（独立核心）

参照 Tauri 98fb921 src-tauri/src/ai_assistant.rs 的 provider config/chat history；原生实现明确将历史包含行为和接收方授权分开。此目录不发网络请求、无密码/API key/secret slot 或真实终端自动采集。

- Provider 仅保存用户明确录入的名称、实际 canonical URL、API format/model、Anonymous 或 PromptEachRequest；不保存 API key、hash 或账号凭据。稳定随机ID+单调revision，origin/API/model/认证条件改变（含A→B→A）产生不同 recipient。PromptEachRequest无法证明同一个凭据账号，每次仍需明确审核。
- 聊天明文保存在独立 native-ai-catalog.json，仅用户明确 opt-in 且实际已完成的请求/回复；取消、未知、超限或用户未选保存不写，不把输入/输出自动变成历史。用户可删除准确会话或独立删除provider；provider删除不自动删除历史也不按名称重连。每会话32对、128KiB、实际 Message 单条32KiB/全库4MiB等有界，超限拒绝而非自动截断。
- 每个会话记录原 provider ID+revision+canonical endpoint/model/API/认证条件；**每次包含历史都需明确选择**。不同接收方（即使同一profile ID改API origin，或切换/删除重建）默认拒绝；单独明确转移审核才允许构造旧内容+新目的端的完整请求。请求构造前重新核对全库revision、当前provider和原conversation，旧票据/外部修改/删除不再使用。不能自动将Retry重路由到新provider。未来UI必须展示完整精确canonical URL、实际JSON及一次性认证，明确选择原历史/转移，按fresh owner/nonce点击发送；不要只看本轮attachment tray。没有真实网络/GUI/已经保存的用户聊天访问。
- 使用独立原生文件、严格schema/普通文件有界读取、cooperative lock+atomic CAS/noclobber；不读Tauri旧库或原生凭据库。坏文件/未知字段（包括 api_key 注入）不自动修复覆盖。明文聊天可能包含敏感业务信息，后续UI需提醒并默认不持久化；本模块不宣称已加密或安全清零所有历史内存。
- 当前核心有针对性合成 marker A/B、同ID API origin改变、明确转移、stale/crosswriter、未opt-in/未完成不写、损坏未知字段保护测试。尚未接实际provider配置/聊天管理界面、真实用户历史、自动重试、命令建议/执行或MCP；后续两本地mock接收方实际网络负测。
