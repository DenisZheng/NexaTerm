# NexaTerm v1.0.0-rc.2 预览版

这是从已合入的 1.0 主线构建的公开预览版。请从本页手动下载；不进入稳定自动更新通道。

## 相比 v1.0.0-rc.1

- 恢复「会话 → 新建会话 → 字符终端 → SSH…」入口，保留标题栏既有入口。
- Mac 与 Linux 改用新版蓝色 N 图标，Windows 图标不变。
- 重新打包 Apple Silicon DMG。对 App 进行完整的临时签名（ad hoc），并从最终 DMG 校验 App 的资源签名及图标。Linux 三种安装包也从成品解包核对图标。

## 下载与试用

- Windows x64：NSIS 安装包和单独的便携 ZIP；未做 Authenticode 签名。安装包不会更新旧的便携目录。
- macOS arm64：仅适用于 Apple 芯片，未做 Developer ID 签名或公证，系统仍可能阻止打开。隔离验收请使用独立 macOS 用户或虚拟机；改名不能隔离应用数据和钥匙串。
- Linux x64：AppImage、DEB 和 RPM。使用测试环境验收；从预览版升级到正式版时不要假设系统包管理器会自动判定版本顺序。
- 可用 `SHA256SUMS.txt` 核对下载。建议先用测试配置，避免覆盖唯一一份生产配置。
