# NexaTerm Native · P0 离线回放

Windows x64 测试包：解压到单独目录，直接运行 `nexaterm-native.exe`。这是未签名的只读验证程序，不安装、不接入自动更新，不访问 NexaTerm 的会话、凭据或配置。

## 实机验收

1. 窗口标题为「NexaTerm Native · P0 只读回放」。确认中文无方框，第四行显示绿色 `OK`，后面的 `ANSI  UTF-8  中文  é` 恢复浅色。被擦除的 `pending` 不应残留。
2. 第五行的 `$ ` 后显示块光标。样例固定为 48 列 × 6 行，分别在 100% 和 150% 缩放下核对，无重叠、漏行或截断。
3. 关闭窗口，确认任务管理器中进程退出。若失败，请记录系统版本、缩放比例和截图。

## 从源码构建

在仓库的 `native` 目录下执行。使用 Rust 1.100.1、Visual Studio 2022 C++ 桌面工具和附带 `fxc.exe` 的 Windows SDK，目标为 `x86_64-pc-windows-msvc`。无需 Node、WebView2 或 Zig。

```powershell
cargo fmt --all -- --check
cargo clippy --locked -p terminal-runtime --all-targets -- -D warnings
cargo test --locked -p terminal-runtime
cargo build --locked --release --target x86_64-pc-windows-msvc -p nexaterm-native
.\target\x86_64-pc-windows-msvc\release\nexaterm-native.exe
```

`terminal-runtime` 可单独在 Linux 运行测试。Windows PR 工作流另以 `--self-test` 启动成品，检查加载、颜色和光标后退出，不创建窗口；图形渲染、中文字体与退出行为仍需实机验证。

## 本阶段边界

- `terminal-runtime` 使用上游 `alacritty_terminal 0.26.0` 逐块解析内置字节流，把网格转换为独立的行快照，保留宽字符列数、组合字符、真彩色前景及光标位置。
- `desktop` 使用 `gpui-kit 0.13.0`（`gpui-pre 0.3.16`、组件与资源）渲染相邻同样式的文本段。固定列宽仅用于此样例，尚未实现通用字形布局、交互输入、IME、滚动、PTY、SSH 或分屏。
- 依赖锁定在本目录的 `Cargo.lock`，现有 Tauri 工程和发布流程保持独立。本阶段只提供 PR 验证包，不发布 Release。

## 许可范围

项目许可见仓库根目录或测试包内的 `LICENSE`。GPUI Kit、GPUI 和 Alacritty 使用 Apache-2.0，`licenses/` 收录上游发行包的 Apache 许可与版权声明，以及内嵌 Lucide 资源的许可。此包仅供开发验证；对外分发前仍需按锁文件核对完整传递依赖许可与通知。
