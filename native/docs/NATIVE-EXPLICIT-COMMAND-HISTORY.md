# 原生显式命令发送历史（独立本地核心）

固定 Tauri 98fb921 command_library.rs / storage_repository.rs 实际有 command_sender 和 terminal_input 两类、command/target_count/append_enter/source/范围与使用计数；WorkspaceShell.tsx:6220–6258 在单次发送的实际成功回执后记录，:5780–5808 普通输入则受 settings.command.recordTerminalInputHistory 和宏抑制控制。此切片只支持用户明确选择「记录本次」的单次命令 sender 或命令库 sender，不捕获普通终端输入、shell prompt、密码、IME文本、剪贴板、远端输出或 AI/MCP。逐次 opt-in 默认关且提醒本地明文，不从用户历史自动迁移/同步。核心拒绝不含明确选项或没有 actual QueueReceipt::Queued 的记录（不写、不创建文件），只存此次真实入队的目标实例：应用/窗口随机session、tab、pane、generation、可选 stable saved ProfileId 与实际源/原文本/append-CR；不保存用户或主机凭据，不把 ID 用作未来连接权限。入队仅证明本地队列 admission，不等于远端写入/执行成功。历史条目不作为命令自动执行，复用须重新选择 live recipient 和明确审核。

独立文件 NexaTermNativePreview/explicit-command-history.json、独立严格 schema、稳定目录+单调序号+随机ID、原子 CAS/最早 noclobber/普通文件安全读，已有 native writer lock 与发布函数复用。512条/4MiB有界，最近列表最多200条；满时明确拒绝，不自动删除旧历史。每次 opt-in 实际尝试独立记录（不把同一 command 在不同目标/source/append方式合并丢失 provenance），保留首尾原始字节，复用 MultiExec 单行<=4096字节的校验。删除单条比对完整记录；清空需精确全库revision计划及 fresh disk CAS（甚至旧空计划也不能假称新库已空）。损坏/未知版本/竞争写者不覆盖旧文件。目录同步失败可能已发布，要求重新读取，不能导致原命令再发送。未接入普通输入、宏，尚无平台真实 GUI 验证，也没有读取用户历史或真实远端。

## GPUI explicit sender and management
- MultiExec and command-library one-shot review both have a distinct **confirm admission and save local plaintext history** button. The ordinary confirmation never opens the history store. The opt-in route writes only after actual queue receipts and filters all non-queued targets; a history write failure never changes the queue receipt or retries the command.
- The command-library history pane lists at most 200 recent attempts without showing command text until an explicit click. It can delete an exact reviewed row or clear the exact reviewed catalog; a fresh panel/review token and the disk CAS reject stale callbacks, including reopen and external changes. The full history remains local plaintext; users must never record passwords or tokens. No automatic PTY capture, clipboard export, replay, or execution from history.

## History to new snippet draft

Tauri baseline 98fb921 WorkspaceShell.tsx:5737–5770 implements history
insert/run and save as snippet. This slice adds the last action through a
revealed exact local history row only: the current presentation token and
full row are checked again against a fresh disk read, consumed once, and
only original command text is transferred to a new unsaved snippet editor.
Title and other metadata remain empty, no history destination or append-CR
is carried to the editor, and no transport, clipboard, or save operation
occurs. The user must name the new plaintext snippet and explicitly Save.
Overlong commands are refused, not truncated. Ordinary PTY input capture and
direct history replay remain unsupported; no source text or operating
history files are read without the explicit history panel.
