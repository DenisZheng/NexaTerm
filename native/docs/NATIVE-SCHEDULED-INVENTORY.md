# 原生远端定时任务只读清单核心（第一阶段）

固定 Tauri 主线 98fb921 `scheduled_tasks.rs` 实际管理用户 crontab 的 `# MXTERM-SCHEDULE-BEGIN/END` 元数据块（稳定 ID、URL-safe无padding base64 的名称/cron/command、enabled、updated_at、真实 cron line；还有保存、启停、删除、运行、日志）。本切片只通过已审核确切 SSH pane 和现有 bounded reviewed exec 读取 `LC_ALL=C timeout --kill-after=1s 6s crontab -l`，不复制 Tauri 在远端预测式 /tmp 文件名的脚本，不创建远端临时文件/日志、不写 crontab，不运行读出的命令、不处理他人 crontab、不自动重连/重试。非零退出（包括无 crontab、工具不可用、权限失败）按实际错误显示，不能因任意 stderr 字符串而标空清单。

严格有界读取 UTF-8、256KiB cap / 4096行 / 128 managed；识别现有固定生成顺序的元数据与原实际 cron 行，拒绝嵌套/孤立/不闭合 marker、字段/编码错误/重复 ID/过长/坏版本，不丢弃坏记录后假装空表。仅统计未管理行数、不暴露其命令。managed 的 enabled/name/cron/command 是声明数据，actual_line 是真实文本，prefix_consistent 仅指启用/禁用前缀相符，不代表已验证实际 shell wrapper 或调度生效。命令绝不执行、持久或写日志。用户明确查看和 origin/generation/nonce 绑定由未来 UI 接入；内容可能包含敏感命令，仅普通转义显示，不进入 terminal 输入。写入、非管理行精确保留、revision/CAS/回滚、禁止修改未知程序、实际运行回执与日志需独立安全设计。当前为核心代码及合成回归，不是真实 crontab 或 Windows/macOS GUI 验收。
