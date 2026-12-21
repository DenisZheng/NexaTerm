# NexaTerm 原生功能对齐

对照基线：[Tauri main 98fb921](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/README.zh-CN.md)；
原生从 P6 c767bda 开始。Tauri main、RC2、原生数据隔离和旧更新通道保持不变。
以 [NyaTerm 6475556](https://github.com/nyakang/nyaterm/tree/6475556b04626acc5d33ef460af134be4e57b7ac) 为原生设计参考；不引入其定制依赖或直接复制代码。

| 阶段 | 对齐范围 | 过关条件 |
| --- | --- | --- |
| P7 Files | 单文件下载 → 常用远端操作 → 递归/批量传输与目录跟随 | 无静默覆盖、进度/取消、窗格与连接代次隔离；检查上传下载哈希、路径跟随及断线 |
| 连接 | 直连单次密码 → 交互认证、代理／跳板、分组收藏、最近连接与导入；SSH Agent 单独评估 | 认证前核验对应主机身份；错误、取消、不同会话与跳板隔离；同步/凭据须显式授权 |
| 本地终端与工作区 | Shell、WSL、串口、四分屏、MultiExec、布局与会话恢复 | Windows 真机对照；MultiExec 明确选择目标、重连后不默认恢复广播 |
| 运维 | 转发／隧道、命令库、监控、Docker、网络与远端定时任务 | 对照 Tauri 用例和平台范围；使用获授权测试环境 |
| 扩展与分发 | 实验性 Telnet/RDP/VNC/X11，AI/MCP，导入导出、WebDAV、签名安装与更新 | 分别验证协议/本地运行环境、授权范围、数据兼容和升级回滚；不自动切换更新渠道 |

一项实现、一项自动测试，再记真机证据。编译或无窗口自检不计为图形验收，功能对齐也不自动触发替换 Tauri。

## P7-A：单文件下载

参考 NyaTerm 的 [显式单文件 SFTP](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-files/src/sftp/mod.rs#L2059-L2090) 和 [本地暂存与无覆盖发布](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-files/src/download_path/transfer.rs#L96-L141)；原生使用现有 russh-sftp、文件选择器和按连接代次隔离的队列。

- 右键普通远端文件 →「下载到本地…」→ 选择新文件名。已存在文件即使获得系统对话框确认仍不覆盖。只走 SFTP，无 shell 回退；不支持目录、链接、恢复续传或自动打开。
- 下载以块写入同目录临时文件，校验长度、服务器可见的属性以及关闭结果，再发布。SFTP v3 不提供读取快照，不能识别未改变可见属性的并发改写。请选择自己控制的目标目录；不保证防止另一个本地程序恶意替换目录。
- Windows：测试二进制大于 64 KiB（SHA-256）、空文件、同名拒绝、传输中创建同名文件、取消和重新下载、切窗格或重连时旧对话框不得入队。检查两个会话同时操作不串台；已进入发布阶段不承诺取消。已发出的 SSH 子通道开通请求先收应答或限时结束；进入 SFTP 后取消不等待对端文件 OPEN/CLOSE。

## P7-B1：在当前目录新建文件夹及重命名

参考 NyaTerm [远端文件操作入口](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-files/src/sftp/mod.rs#L1029-L1118)，独立使用 NexaTerm 已有 SFTP 子通道、目录票据、连接代次和写队列。仅发送标准 SFTP v3 MKDIR/RENAME，不发送 POSIX 覆盖扩展或 shell。服务端遵守 SFTP v3 时，即使同名目标在检查后出现，也不得覆盖；SFTP v3 无法将路径检查与修改原子绑定，远端其他进程可并发移动目录或源路径。

- 测试普通文件、空目录、带空格 Unicode 名、新建同名、目标为悬空链接、在检查后抢先创建目标、旧窗格表单、请求已提交但无应答。验证原数据未被覆盖，确认无应答时提示核对且不会重放。排队或发布过程中尝试关闭对应标签、窗口及单独关闭编辑器；确认标签／窗口等待，结果未知时停止自动关闭，编辑器单独关闭按编辑器自己的保存状态判断。
- 本切片不含删除、递归、跨目录移动和目录跟随。

## 连接-A：显式直连单次密码

以 [Tauri 的认证实现](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/src-tauri/src/terminal/session.rs#L1988-L2032) 对照密码与私钥两种方式。参考 [NyaTerm 的认证分层](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-transport/src/ssh_auth.rs#L77-L94)，不照搬其自动选法、交互认证或 Agent。

- 连接配置显式选择「单次密码」；未标记的历史配置仍按私钥处理。输入绑定当前窗格和连接代次。每次握手先核验主机指纹，密码不会在连接前作为探测发送，也不进入配置、旧库、命令行或诊断。
- 只支持 `password`，不回退到其他 SSH 认证。继续验证或附加认证均不打开 PTY 或 SFTP。Windows 真机按 [原生预览验收](../README.md) 执行。旧迁移只接收私钥路径。
