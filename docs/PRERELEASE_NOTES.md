# NexaTerm v0.1.17-rc.3 预发布试用说明

此版本供早期试用，不代表 A15 三平台正式发布验收完成。

## RC3 更新内容

- Files 侧栏只显示远程文件，保留从 Windows 资源管理器拖入上传。
- 文件上传提示改用浮层，避免拖入时挤动目录行、改变当前上传目标。
- 新建会话、终端等菜单按窗口实际可用高度显示；修正长会话名称导致的横向溢出。

## 继承 RC2 的便携包改进

- 修正 Windows 便携 ZIP 的文件白名单，只包含运行所需文件、Tauri 运行资源和许可证文件；排除 `.fingerprint`、`nsis`、Cargo 锁文件、PDB、依赖缓存及其他编译中间产物。
- 便携模式检测到程序同目录的 `portable.marker` 后，将应用数据统一存放在程序目录下的 `data/`，包括数据库、凭据保险库、MCP 数据和 RDP 窗口状态。
- Windows 便携包只保留规范的 `nexaterm-mcp.exe`，移除重复的旧版 `mxterm-mcp.exe`。

## 试用须知

- Windows 预发布程序和安装包没有 Authenticode 签名，可能出现未知发布者或 SmartScreen 提示。
- macOS 预发布安装包没有 Apple Developer ID 签名和公证，Gatekeeper 可能阻止首次打开。
- updater 产物保留独立签名，可使用 `SHA256SUMS.txt` 校验下载文件；updater 签名不等于 Windows/macOS 平台代码签名。
- 预发布不进入稳定版 latest 更新渠道。请从本 Release 页面手动下载。
- RC1 在 Windows 11 上遇到的启动问题尚未完成根因确认；RC2 起已清理便携包并修正数据目录；RC3 的安装及菜单、拖拽交互仍请在真实 Windows 设备上复测。
- RC1 便携版虽然带有 `portable.marker`，实际用户数据仍写入 `%APPDATA%\\com.nexaterm.app`；RC2 改为使用程序目录下的 `data/`，不会自动搬迁 RC1 的数据。若 RC1 已保存连接或凭据，请先完全退出程序并备份旧目录，再在首次启动新版前将旧目录内容复制到便携包的 `data/` 目录。
- 尚未完成旧版 mXterm 的真实升级、数据迁移、回滚和完整性能验收；请先使用测试配置，不要直接使用唯一的生产数据目录。

