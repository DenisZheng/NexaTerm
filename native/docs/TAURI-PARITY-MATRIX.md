# Tauri 主线功能对齐台账

基线：Tauri [98fb921](https://github.com/DenisZheng/NexaTerm/tree/98fb921538c98163c545f67cdf0bb770ae5327be)。起始原生证据：[`94f0782`](https://github.com/DenisZheng/NexaTerm/tree/94f0782ab657f9094c35a7a6d8f96500026c2907/native) 的 Windows x64、Linux x64 Wayland、macOS arm64 CI。只统计 `native/` 实现，同分支保留的 Tauri 源码不计入。使用 [Tauri 功能表](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/README.zh-CN.md)、[菜单动作](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/src/features/shortcuts/actionPresentation.ts)、[后端命令](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/src-tauri/src/lib.rs) 和 [构建/分发工作流](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/.github/workflows/release.yml) 核对。

状态按「源码 / 自动测试 / 目标平台 CI / 真机」分别记录。下表是初始台账，**没有任何原生 GUI 项因为 CI 全绿就算完成真机验收**。稳定功能、环境相关功能及实验功能都在范围内；实验协议保留原版平台与 runner 条件，不提升其发布层级。

| 功能组 | 已有原生能力 | 尚需补齐或核实 | 验收要点 |
| --- | --- | --- | --- |
| 连接与组织 | SSH 直连、显式主机指纹、普通/加密私钥和单次密码；配置搜索/增删改 | 临时连接转存、收藏、最近连接、多级分组、批量打开；连接测试、已知主机、凭据库、主密码、代理和多跳；键盘交互/Agent 先核实 Tauri 支持范围 | 每跳可信指纹与凭据隔离；失败不发送凭据；取消和连接代次不串台 |
| 终端与工作区 | SSH PTY 与独立双窗格，尺寸、重连、剪贴板、搜索/导出历史、IME/鼠标已有代码与测试；[默认本地 Shell](LOCAL-SHELL.md) 已接入 | Shell 配置入口、Windows WSL、串口；上下与四格布局、固定目标 MultiExec、工作区恢复；显示/关键字/日志/特殊键/终端搜索交互、宏、命令发送、快捷键 | 窗格分开验收；工作区只存可恢复配置；广播恢复关闭、重连不自动加入 |
| Files 与传输 | 普通文件上传拖入；普通/单目录递归/当前页多选下载；创建目录、排他新建空文件、同目录改名、单项删除；OSC7 登录一次/手动/可选跟随 | 本地文件浏览、上传选择器/文件夹/冲突策略、混合选择及当前目录操作、队列暂停/恢复/重试、文件属性、批量/递归删除、无 OSC7 时定位/跟随持久化 | 结果逐项可核对；不声称 SFTP v3 远端目录改名有原子不覆盖保证；链接和异常路径守卫；真机测试选择器、断连、相同路径 |
| 编辑与工具入口 | UTF-8 编辑、查找替换、比较、另存为和受条件保护的保存 | 文件属性与菜单动作、临时文本副本在外部打开、双文件比较、定位/重载/丢弃/格式化、多稿件与所有支持的打开路径 | 版本冲突保留草稿；字节编码、换行、保存结果未知与回滚 |
| 运维 | 未形成对应原生工作流 | 本地/远端/动态转发、命令库和历史、主机监控/进程、Docker 容器/镜像/网络/日志、网络诊断、远端定时任务 | 清楚区分只读和写入；授权测试环境；目标绑定和停止/回滚行为 |
| AI / MCP | 未形成对应原生工作流 | 提供商与模型、会话上下文、聊天流和历史、命令建议与评估；MCP 本地进程、远端生命周期、认证隧道、令牌轮换、日志及更新保护 | 默认不外发会话内容；需要授权的命令独立确认；可撤销令牌与可终止进程 |
| 设置与迁移 | 独立预览数据、主题、受限 SQLite 迁移 | English/zh-CN 和设置项、旧 mXterm 迁移预览/应用/回滚、MobaXterm 会话导入、加密导入导出、WebDAV | 不自动读写旧数据；用户显式迁移，密钥/凭据不随不受支持的数据移动；回滚互操作 |
| 实验协议 | 未形成对应原生工作流 | Telnet、RDP、VNC、X11；按 Tauri 的平台与本地 runner 条件 | 保持实验标记；逐 OS、协议、runner 验收；X11 不把 Windows 出图当跨平台结论 |
| 分发与升级 | 未签名 Windows 预览、macOS arm64 和 Linux x64 Wayland CI 构建证据 | 签名和安装、预览与稳定渠道隔离、更新/回滚、目标平台包与真机验收；Linux 呈现模式以实际支持范围为准 | Windows 信任、macOS Gatekeeper、Linux 分发格式与依赖；全部对齐也不自动替换 Tauri |

每个切片回填原生提交、针对性测试、目标平台 CI 和真机结果/未测项。先交付可复用终端与连接层、补齐 Files；随后覆盖工作区、运维、扩展和分发。任何需要真实凭据、主机或设备的测试单独授权，通用回归使用可丢弃夹具。没有完成的条目要保留，不能以占位菜单或无窗口运行代替对齐。
