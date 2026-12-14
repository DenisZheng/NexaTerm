# 原生 P0：Windows GPUI 窗口与终端回放

流程：在 Windows x64 上解压测试包，启动 NexaTerm 原生程序，核对固定字节流生成的只读终端画面，关闭窗口退出。

- P0-01：独立工作区使用 GPUI Kit 的 gpui-pre 后端及上游 alacritty_terminal，现有 Tauri 入口、签名和发布链不变。
- P0-02：字节分片、ANSI 颜色、覆盖、光标、中文宽度与组合字符有自动测试，窗口读取实际屏幕快照。
- P0-03：PR 在 Windows MSVC 上编译并生成测试 ZIP；人工验证窗口、中文字体与退出，分开记录编译和实机结果。

按 docs/WORKFLOW_SPEC.md 的 WS-M02、WS-F01、WS-X03 预留实例边界。本次不创建会话、不读旧配置、不连接服务器，不作为 A01–A15 的新增验收。
