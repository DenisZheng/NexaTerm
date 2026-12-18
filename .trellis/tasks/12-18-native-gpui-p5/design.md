# P5-A 设计

独立 workflow 不改旧 Windows gate，两个 matrix 成员按各自宿主验证架构。只上传文本证据，避免将可运行二进制当成分发包；Release 产物确认后在 runner 删除或随工作目录销毁。Windows 验收文档锁定已交付 P4 commit/artifact，不误把旧 Tauri 合法的重启动写入计为新应用改写。
