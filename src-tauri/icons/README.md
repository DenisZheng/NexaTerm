# 桌面 App 图标

统一母版：`src-tauri/app-icon.svg`。这是与已验收 Windows 任务栏相同的蓝色 N 图稿。
`icon.ico` 保留手工检查过的 Windows 小尺寸帧；不要用默认生成的 ICO 覆盖它。
App 内功能图标不属于此目录。

从仓库根目录运行（使用仓库锁定的 Tauri CLI）：

```bash
output="$(mktemp -d)"
pnpm exec tauri icon src-tauri/app-icon.svg --output "$output"
for icon in src-tauri/icons/*.png src-tauri/icons/icon.icns; do
  cp "$output/${icon##*/}" "$icon"
done
bash scripts/check-desktop-icon-assets.sh
```

PR 工作流核验 Mac 成品 DMG 中的签名封条及 ICNS，以及 Linux 三种成品的桌面入口和 PNG。
PR 和非正式 macOS 构建的临时签名只用于校验 App 完整性，不提供 Developer ID 身份或公证。
