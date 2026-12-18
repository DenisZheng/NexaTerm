# 实施

1. 固定旧版 schema/字段，使用合成 SQLite 验证只读导出。
2. 实现原生候选筛选与原子合并；复用 ProfileStore 锁和版本。
3. 在原生 Sessions 重用控件实现选择、预览、确认；设置独立应用身份与 ZIP。
4. 执行脚本、Rust workspace、Clippy、fmt、自检与 Windows 目标检查。暂存等待批准。
