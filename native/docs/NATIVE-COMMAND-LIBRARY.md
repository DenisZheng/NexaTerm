# 原生命令片段核心（GUI 与命令历史尚未接入）

`session_core::command_library::CommandLibrary` 是原生独立的本机命令库，默认 `NexaTermNativePreview/command-snippets.json`。只接收用户在「保存命令片段」中明确提供的文本（将来 UI 须显式提示不得保存密码、令牌或私钥；不声称用户自填文本不会含秘密），并不采集 PTY、SSH 历史、认证输入框、AI/MCP、日志、剪贴板或远端文件。库只做本地读写，不含发送、脚本解释或自动执行入口。用户保存内容为本机明文 JSON，不属于凭据库；不做同步、导出或从旧版历史自动迁移。

对照 Tauri 主线 `98fb921` 的 `src-tauri/src/command_library.rs`、`storage_repository.rs`、`CommandLibraryPanel.tsx`，支持标题、原始命令、描述、扁平组、tags、favorite、stable ID、明确增删改，搜索所有这些字段。保留命令首尾空白、CRLF、多行与 Tab（不自动改写），拒绝 NUL/ESC/裸 CR等控制字符。标签去空、去重且保序；空组/旧“未分组”归根组。空组不持久（原 Tauri empty group 本地 UI 临时态）。有内容的组可用 exact `SnippetGroupPlan` 原子改名/删除（根组不可整体删除，删除必须先由 UI 明确显示并确认整组实际成员）。排序用本地单调序号而非时钟；favorite 优先、近期使用/修改。可显式 `mark_used` 更新某个确切已保存片段的计数和顺序（将来仅在用户确认、实际入队成功后调用；并不代表远端已执行或记录 SSH 历史）。

总文件4MiB，最多512条，命令4000 Unicode字符并限制 UTF-8 字节，标题/组128字符、描述512字符、最多16标签每64字符。独立严格 schema/version/字段、稳定随机目录ID/创建序号/随机nonce；整文件 CAS + 既有 native profile writer lock + bounded ordinary-file read + 同目录私有临时文件同步写入后原子发布，已有文件原子替换，首次使用排他不覆盖发布（晚到的外部文件也不覆盖），Unix 目录 fsync。文件损坏、未知版本、非法字段、链接/特殊文件、陈旧编辑/空库写者和已移除文件拒绝覆盖。末条删除仍保存空目录和新revision，不重建ID；不在打开时写文件。协作锁不能代替 OS 本地信任边界，外部不遵守锁的竞态无法承诺跨最后一次校验/原子替换的完整防护；目录 fsync 失败须重新读取实际结果。Windows/macOS 实际平台验证待后续。

同源 NyaTerm `6475556b` 的 QuickCommand/Category 与 per-session history 独立数据模型作为参考，未复制其变量脚本、分段发送、cloud/import 或自动 shell report reconciliation。Tauri 剩余：GUI 管理、组空态/排序 locale、准确使用回执、命令发送目标选择/宏、已发送命令与真实终端历史（scope/source及隐私限制）、AI/MCP/同步/导入等；不宣称实现。未来历史必须有明确隐私设置及真实来源与实例/代次边界，不能把输入字节/猜出的 shell prompt 当命令，也不能从本片段表推断真实历史。
