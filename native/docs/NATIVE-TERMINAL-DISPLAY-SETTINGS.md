# 原生终端显示设置 · 保存后下次启动生效
## 源对齐与明确范围
固定 Tauri 98fb921538c98163c545f67cdf0bb770ae5327be：settingsTypes.ts AppearanceSettings/默认值定义 terminalFontSize 12–16、terminalFontPreset/custom、cursorStyle block/bar/underline、cursorBlink；SettingsView.tsx:3226–3253 终端字体及字号，3579–3594 光标/闪烁，TerminalDisplayDialog.tsx 每 pane 覆盖；TerminalPanel.tsx:394–401、859–860 实际 xterm 映射。Tauri SSH scrollback=8000 硬编码并非设置；原生 Alacritty Config::default().scrolling_history=10000，此切片不改变或暴露历史容量。NexaTerm Default 精确前景/背景/16 ANSI/光标/选区色来自 src/features/settings/terminalColorSchemes.ts。原生原默认 Consolas/16px/9×24px、固定 ANSI 默认色和静态块光标，既有值保持不变。
本阶段支持：
- 全局字号 12/13/14/15/16px。固定 grid 按原生9×24px/16字号比例整数四舍五入，实际分别 7×18、7×20、8×21、8×23、9×24。不是自定义字体度量/连字方案；字体仍原有 Consolas + 系统 fallback。终端正文渲染、每 pane 网格 resize/恢复、selection/pointer/wheel、Win IME caret/preedit 使用同一进程不可变 geometry；session-core 现有 SSH/local/WSL/serial 全部 Terminal::new 同一 display config。PTY 请求原已使用行列、pixel字段0，不另宣称新增的远端 pixel尺寸协商；Alacritty CSI 14t area 回复使用同一配置 cell metrics，与实际行列一致。
- 默认光标 Block/Bar/Underline 设置进入 locked Alacritty Config.default_cursor_style，Frame 导出实际 RenderableCursor shape，renderer 真正绘制方块/竖线/下划线/空心框；远端 DECSCUSR 形状覆盖、reset、隐藏尊重，不强行覆盖应用语义，回看时无光标仍保留。闪烁仍静态，不提供无效 cursorBlink 菜单。
- 原生预览默认 + Tauri NexaTerm Default 两套内置配色。同一 runtime DisplayConfig palette 供 ANSI 16及256色、默认前景/背景、OSC查询/动态颜色覆写和 Frame renderer。原生 cursor fallback 为当前 cell foreground 保持原表现，明确 OSC12 remote override；Tauri Default cursor 使用精确 #F9FAFB。GPUI 选区 overlay 保持透明度0x55以不遮挡字形，切换到 Tauri selectionBackground 的 #374151 色相（不声称与 xterm 透明算法等效）。应用 chrome/themeMode、custom font families、光标闪烁、回滚容量、其余531色主题、逐 pane override、立即生效皆未实现。
## 持久化与 UI
独立本地 NexaTermNativePreview/terminal-display.json，明确 schema/version/random revision/严格字段，大小≤4096B，既有普通路径/无跟随bounded opener/协作 writer lock、完整文档 CAS、同目录同步临时文件原子发布，首次 persist_noclobber，Unix目录同步。损坏/未知/超限/符号链接/陈旧 CAS 不覆盖，外部不遵守协作锁写者的窄竞态同现有 storage。启动缺文件/无法读取使用本次进程原生默认，不写配置；设置面板显示读取失败，修复后明确重读才可保存。不会改 profile/vault/history/cron 数据。
工具栏「终端显示」面板显示当前运行、已保存磁盘设置、待保存草稿；字号/默认光标/两种配色实际选择。恢复默认只修改草稿，取消丢未保存修改，Save 明确“下次启动生效”，不强制重启或断开连接，既有 pane grid/IME/selection 不被改变；窗口关闭若有未保存草稿要求先保存或取消。外部 CAS变化失败保留草稿，明确重新读取后再次审核。主程序在任何 GUI session/terminal 创建前加载并冻结唯一 process_display；--self-test 保持无用户配置读取和默认行为。
## 验证边界
核心测试：配置保存/重开/默认/旧 CAS/坏数据保留/first noclobber/非普通路径；默认9×24及原16色不变；新字体 metrics、实际 ANSI/OSC颜色查询及远端 override、CSI 14t、真实远端 cursor style/hidden/reset；桌面 grid/pointer 数学测试使用同一 geometry。
这些是本地合成输入和临时配置；没有真实用户配置、真实远端、真实 Win/macOS/CJK 字体/IME/视觉验证。需同一实际应用在不同字号/分屏的真实 Win/macOS/Linux 验收，核对字形 fallback、宽字、滚动、指针选区、IME候选位置、进程重启后重新读值。当前固定 grid 尚未做字体实际字宽测量，不能宣称 custom font 或复杂 shaping 功能对齐。
