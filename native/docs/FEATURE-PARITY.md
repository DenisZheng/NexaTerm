# NexaTerm 原生功能对齐

对照基线：[Tauri main 98fb921](https://github.com/DenisZheng/NexaTerm/blob/98fb921538c98163c545f67cdf0bb770ae5327be/README.zh-CN.md)；
原生从 P6 c767bda 开始。Tauri main、RC2、原生数据隔离和旧更新通道保持不变。
以 [NyaTerm 6475556](https://github.com/nyakang/nyaterm/tree/6475556b04626acc5d33ef460af134be4e57b7ac) 为原生设计参考；不引入其定制依赖或直接复制代码。

| 阶段 | 对齐范围 | 过关条件 |
| --- | --- | --- |
| P7 Files | 单文件下载 → 常用远端操作 → 递归/批量传输与目录跟随 | 无静默覆盖、进度/取消、窗格与连接代次隔离；检查上传下载哈希、路径跟随及断线 |
| 连接 | 密码、SSH Agent、交互认证、代理／跳板、分组收藏、最近连接与导入 | 认证前核验对应主机身份；错误、取消、不同会话与跳板隔离；同步/凭据须显式授权 |
| 本地终端与工作区 | Shell、WSL、串口、四分屏、MultiExec、布局与会话恢复 | Windows 真机对照；MultiExec 明确选择目标、重连后不默认恢复广播 |
| 运维 | 转发／隧道、命令库、监控、Docker、网络与远端定时任务 | 对照 Tauri 用例和平台范围；使用获授权测试环境 |
| 扩展与分发 | 实验性 Telnet/RDP/VNC/X11，AI/MCP，导入导出、WebDAV、签名安装与更新 | 分别验证协议/本地运行环境、授权范围、数据兼容和升级回滚；不自动切换更新渠道 |

一项实现、一项自动测试，再记真机证据。编译或无窗口自检不计为图形验收，功能对齐也不自动触发替换 Tauri。

## P7-A：单文件下载

参考 NyaTerm 的 [显式单文件 SFTP](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-files/src/sftp/mod.rs#L2059-L2090) 和 [本地暂存与无覆盖发布](https://github.com/nyakang/nyaterm/blob/6475556b04626acc5d33ef460af134be4e57b7ac/crates/nyaterm-files/src/download_path/transfer.rs#L96-L141)；原生使用现有 russh-sftp、文件选择器和按连接代次隔离的队列。

- 右键普通远端文件 →「下载到本地…」→ 选择新文件名。已存在文件即使获得系统对话框确认仍不覆盖。只走 SFTP，无 shell 回退；不支持目录、链接、恢复续传或自动打开。
- 下载以块写入同目录临时文件，校验长度、服务器可见的属性以及关闭结果，再发布。SFTP v3 不提供读取快照，不能识别未改变可见属性的并发改写。请选择自己控制的目标目录；不保证防止另一个本地程序恶意替换目录。
- Windows：测试二进制大于 64 KiB（SHA-256）、空文件、同名拒绝、传输中创建同名文件、取消和重新下载、切窗格或重连时旧对话框不得入队。检查两个会话同时操作不串台；已进入发布阶段不承诺取消。已发出的 SSH 子通道开通请求先收应答或限时结束；进入 SFTP 后取消不等待对端文件 OPEN/CLOSE。
