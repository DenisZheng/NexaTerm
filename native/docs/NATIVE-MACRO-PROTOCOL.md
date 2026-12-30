# 宏：明确命令发送记录和回放的纯状态核心

固定 Tauri 98fb921 src/features/macros/macroLimits.ts、macroRecorder.ts、macroReplay.ts 及 src/features/commands/commandPrivacy.ts 为行为参考。只记录用户明确选择单个 SSH 实例的显式发送（需追加回车并实际 transport channel write receipt）；不订阅普通键盘/PTY输出/认证提示/剪贴板，也不持久化。保守已知口令/令牌/URL凭据及可能进入认证提示的命令模式过滤，匹配即停止不留原文。过滤不能证明任意命令不含隐私信息，UI 必须提示。

- 20步、总64KiB、每步由原生 CommandText 上限4KiB固定（比 Tauri 单步16KiB更严，防止扩张当前实际队列限制）；每步延时≤60s、总≤300s；使用单调相对时间，不截断/补写。
- recorder只接受同 app/window+tab/pane/generation 及唯一nonce/sequence、实际 channel 写入被确认的单次命令；当地队列入队不能替代写入回执。取消/过期/敏感/部分发送/未知/失败停止，明确保留此前确认的非敏感步骤；旧票据与晚到回执绝不恢复。
- 重新回放必须重新审核完整命令+延时及单一当前SSH实例；fresh owner/nonce，逐步到时仅发一个，等待明确回执后才下一步；取消前无发送，已派发后可能已写（不宣称撤回），不自动重发/路由变化/继续。ChannelAccepted只代表输入通道写入，不代表远端 shell 运行或成功。
- 此切片尚无实际 command-write receipt bridge、GUI/记录入口或真实远端测试；后续将复用 SSH transport 单次输入通道，独立于一般键盘输入和当前 MultiExec 的 QueueReceipt。绝不以目前队列入队冒充Tauri的实际channel写入。
