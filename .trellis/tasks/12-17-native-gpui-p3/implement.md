# 实现与验证

1. Trellis 登记、确定历史读取范围并实现独立终端接口。
2. 检查换行、滚动、清理、文字遮盖和 Unicode 回归。
3. 后续接入按窗格取得快照的请求和界面，再验证编辑器与真实 Windows 行为。

P3-A 本地候选：Rust 1.100.1，Linux `cargo test --locked -p terminal-runtime -p session-core` 共 36 项通过；相同两包全目标 Clippy 与工作区格式检查通过。普通文本快照按显示列展开制表符，不保存原始 SSH 字节流。SSH 回环覆盖两连接历史隔离；未构建可使用的 Windows P3 GUI，P2 真机验收状态未变。
