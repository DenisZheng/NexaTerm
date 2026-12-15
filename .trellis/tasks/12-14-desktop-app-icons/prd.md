# NexaTerm 三平台 App 图标与 Mac 验证

流程：用户从 Windows 开始菜单、macOS Finder/Dock 或 Linux 启动器打开 NexaTerm，三端认出同一个蓝色 N 图标。
仅刷新应用身份相关资源，保留验收过的 Windows ICO（包括小尺寸）；菜单/文件类型/会话等功能图标不变。

- ICON-01：使用已确认图稿，从同一母版生成 Mac ICNS 与 Linux/通用 PNG，覆盖所有现有桌面图标资源。
- ICON-02：回归检查 Tauri 包图标输入，避免把旧 PNG/ICNS 再打进包；Windows ICO 字节保持不变。
- ICON-03：Mac 非正式构建为整个 App 临时签名，成品 DMG 内校验签名封条与图标资源；稳定签名/公证门禁保留。
- ICON-04：PR 验证产物只上传 Actions，不打标签、不发布、不改更新策略或业务代码。
