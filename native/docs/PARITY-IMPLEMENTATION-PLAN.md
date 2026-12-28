# 原生功能对齐推进计划

目标：以 Tauri main 固定参考 [98fb921](https://github.com/DenisZheng/NexaTerm/tree/98fb921538c98163c545f67cdf0bb770ae5327be) 为功能契约，原生独立分支继续使用 Rust / GPUI / Alacritty，最终完整对齐核心能力，并保留实验协议的原平台限制。保留现有 Tauri、原生数据和发布身份；正式合并、替代或数据迁移需要各自验收。只计 native/ 下实际运行的实现。

## 复用原则

- 先寻找当前 Tauri 的行为、状态机、纯 Rust 后端与测试；适配到 native/session-core 或独立纯模型。避免把 Tauri UI、命令宏、旧数据库与凭据直接依赖到原生。
- 同类架构参考 [NyaTerm 6475556b](https://github.com/nyakang/nyaterm/tree/6475556b04626acc5d33ef460af134be4e57b7ac)（Apache-2.0）。参考接口、测试和设计；若确实移植代码，保留版权及许可证声明。不要整体引入另一应用。
- 按模块切片，保持 owner/connection generation、异步请求身份与明确写入边界；已有 SSH 连接、终端渲染、SFTP 读写、配置保存、安全输入路径均复用。

## 依赖顺序

| 阶段 | 功能范围 | 已有实现及参考 |
|---|---|---|
| 1 Files/编辑器 | 上传选择器、目录上传（含空目录）、属性、批量与冲突处理、传输管理、本地浏览、编辑器功能与所有打开路径 | native SFTP 队列、远端编辑器；Tauri `src/features/files/RemoteFilePanel.tsx`；NyaTerm `features/file_manager/properties.rs`、`pages/transfers/overlays_upload.rs` |
| 2 会话组织 | 快速连接、临时转存、收藏、最近、多级分组、批开、连接测试、已知主机 | native `session-core/src/profiles.rs`；Tauri `connection_groups.rs` 树验证；NyaTerm `nyaterm-core/src/connection_tree.rs` |
| 3 工作区/输入 | 任意方向拆分与移动、布局恢复、固定目标 MultiExec、显示、搜索、特殊键、快捷键、宏 | native TabId / PaneSession / SplitView；Tauri `src/features/workspace/{restore,multiExec}`；NyaTerm workspace layout tree |
| 4 SSH 路由和运维 | 凭据库/主密码、代理、多跳、隧道（local/remote/dynamic）、共用远端 exec、命令库与历史、监控、Docker、网络诊断、远端定时任务 | Tauri `terminal/session/jump_chain.rs`、`terminal/forwarding.rs`、`tunnels.rs`、`remote_exec_pool.rs`；NyaTerm transport 的 SSH/tunnel/exec 接口 |
| 5 扩展、设置和发行 | AI/MCP、WebDAV、数据导入导出、设置与本地化、Telnet/RDP/VNC/X11 实验协议、更新器/包与签名 | 首先复核现有 Tauri 实现与平台边界；避免重复引入运行时 |

各阶段拆成能独立验证和撤回的提交，不以菜单占位代替功能；原生配置变更版本化，稳定 ID 保证重命名不改归属。工作区只保存配置和布局，不保存运行时句柄、秘密或开启广播。远端写入未知结果不盲重试；不要将交互 PTY 当作运维 exec 通道。

## 验收

每个切片：针对性测试、`cargo fmt`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、`cargo test --locked --workspace`，实际三平台 CI 与寄存自检。真实 GUI、IME、设备、服务器、签名、更新与兼容性须单独记录；缺失环境填写未测，不能以无窗口测试代替。正式对齐结论以 [功能台账](TAURI-PARITY-MATRIX.md) 各项实现和证据为准。

历史 Tauri PR 已被主线包含的，不重复合并；测试 legacy SQLite 迁移用真正的 Tauri main 参考，而非原生分支中保留的较早 Tauri 源码。
