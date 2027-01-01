# 原生工作区快照与手动恢复

当前 UI：工具栏「工作区快照」，明确保存当前完整已存 SSH 标签，审核最近或上一份快照，勾选完整标签后（现有标签须为空）恢复独立的单/双/三/四格布局，保留顺序、活动格、比例、原活动标签与 Files 面板显示标志。无保存连接 ID 的本地 Shell、WSL、串口、未转存临时 SSH 等整个标签省略并计数。目录默认不保存、不恢复旧路径；后续连接沿用当前已审核配置的初始目录。没有保存运行时会话、凭据、私钥内容、终端输出、编辑草稿、传输或广播目标。

「保存并自动记录本次」为本窗口显式选项：先确认当前快照，再按实际布局变化 500ms 防抖自动记录；一次仅一个后台 CAS 写入，后续修改合并为最新布局。停止时不再生成新写入，已接受写入等待结果；失败或跨窗口版本冲突停止自动记录并提示重新读取。无自动覆盖旧快照，初始空白窗口不会写快照。默认 Workspace 启动发现已有快照只给出审核入口，不自动写入或连接。明确启用「偏好设置 → 工作区启动」后，下次普通启动可在用户开始操作前恢复完整且已核验的断开窗格；无法核验、超限或省略标签都须手动审核，不自动回退上一份。

严格版本/字段和大小上限（512 KiB、100 标签/窗格，单次审核最多 20 窗格）；当前与上一份快照同一文件原子保存，独立写锁和精确版本/内容 CAS；清除核心利用 tombstone，避免协作实例将旧版本重新写回。损坏文件、未知字段、链接或超限拒绝覆写。恢复审核按 stable ID 及绑定摘要，重命名可重新审核；目标、指纹、认证、路径变更或删除重建同名不能静默改投。任何 split 成员不符则整个标签等待处理。恢复前重新核对快照和整个已选配置，旧窗口/标签回调无法替换当前布局。

恢复窗格初始断开，无 SSH worker、无自动输入。选中窗格点击「连接恢复窗格」才开始：精确当前窗口、标签、活动窗格、布局上下文、实际 canvas 测得的 viewport 与连接代次，重新核对当前连接库，单个恢复连接尝试同时在途。尚未 ACK 的尝试/认证不会自动启动其它恢复窗格或分组中的下一个连接。密码/加密私钥口令每次手动输入，重新核对当前目标及可见布局，不复用旧凭据；配置变化后拒绝提交、允许取消。成功 ACK 不自动开启 MultiExec 或其它任务。

Tauri 主线默认恢复工作区结构，自动重新打开终端默认关闭。当前原生提供手动保存/恢复、明确持久开启的下次启动断开布局恢复和本次显式开启的防抖自动快照；持久自动记录激活、退出时精确完成最终快照、非 SSH 标签恢复、恢复旧远端目录、自动重连偏好尚待后续对齐。突然退出、关闭窗口或崩溃时最后尚未完成的防抖快照可能未记录；只恢复最近已完成的快照。未来版本仍不能在未经授权的状态下恢复网络/命令或秘密。

测试：持久化核心回读、备份、CAS、clear、目标变更和缺失、同一连接占多个槽位、比例与不完整 quad、恶意字段/版本/上限及符号链接；实际 TCP fixture 验证 parked 构造的 inert poll、拒绝早于有效布局/失效代次/重复入队、单次密码、主机指纹旋转在读取私钥之前拒绝。UI 层的纯状态测试验证 canvas 代次、单在途 ledger、防抖和停止时的单版本写入。Windows/macOS 原生窗口、实际焦点/鼠标、GPUI 布局与中文 IME 仍需实机验证；headless 测试不代替这些验收。

### Isolated cross-process/actor persistence fixture

The synthetic desktop test
`snapshot_crash_before_submit_preserves_a_then_normal_close_drains_b_and_verifies_disk`
uses only a unique temporary catalog and two numeric loopback listeners.
A child test process prepares B against confirmed A without dispatching the
write; the parent waits for a readiness marker then forcibly terminates the
child. A freshly reopened workspace must retain A byte-for-byte. Startup
verification plus the actual parked PaneSession remains generation zero,
closed without any accepted loopback socket. Blank capture admission is
rejected. A separate normal-close actor uses the real recording job and
receipt mapper, holding the accepted checkpoint before CAS and after
publication until its exact receipt is released. Close must wait both times,
submit exactly one final write based on actual B, preserve previous A,
verify fresh B clean-exit readback, and create only an inert parked B on
startup. The production lock-admission boundary has independent core tests;
this fixture does not claim a native GPUI window-close, focus/dirty-dialog or
OS crash-during-publication test.
