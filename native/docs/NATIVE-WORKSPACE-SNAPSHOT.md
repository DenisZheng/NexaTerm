# 原生工作区恢复基础（仅持久化核心，暂未接入 GUI）

Tauri 主线默认恢复工作区结构，但自动重新打开终端默认关闭。原生先建立独立的安全快照及审核模型，随后接入不自动连接的布局恢复。当前切片没有启动时恢复、自动连接、窗格布局重建或用户界面。

快照只记录已保存的 SSH 连接持久 ID、除名称外配置的绑定摘要、经明确选择的目录元数据、固定单/双/三/四格占位/比例及活动槽位、顺序。严格版本/字段和大小上限（512 KiB、100 标签/窗格，单次审核最多 20 窗格）；不持久运行时会话/凭据/私钥内容/输入历史/编辑草稿/传输回执/广播目标或秘密。当前与上一份快照同一文件原子保存，独立写锁和精确版本/内容 CAS；清除使用 tombstone，避免协作实例将旧版本重新写回。损坏文件、未知字段、链接或超限拒绝覆写。恢复审核按 stable ID 及绑定摘要，重命名可重新审核；目标、指纹、认证、路径变更或删除重建同名不能静默改投。任何 split 成员不符则整个标签等待处理。

自动测试验证保存/备份/CAS/clear/回读、目标变更和缺失、同一连接占多个槽位、比例与不完整 quad、恶意字段/版本/上限、符号链接。GUI 需另外证明 parked pane 无 SSH worker、真实布局和显式当前连接审核、原始快照保留及口令边界；在通过之前不启用自动恢复。

Core parked session admission: restored SSH panes begin closed and ordinary
render/poll, generic reconnect and generic secret retry cannot start them.
Explicit admission requires expected generation, fresh pending ledger and a
caller-supplied measured viewport; credential retry requires the same ledger,
generation, and viewport. The caller must still prove active owner, fresh
profile catalog binding and current layout; no workspace restore UI or startup
auto-reconnection is enabled by this core API. Loopback fixtures cover inert
paint, stale/missing-layout/duplicate admission, actual password retry and
rotated host pin before encrypted-key read.
