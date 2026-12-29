# 原生 Docker 只读清单核心（GNU/Linux SSH）

固定 Tauri 主线 98fb921 的 docker_tools.rs 实际实现 containers/images/networks JSON lines，以及 daemon info、日志、容器/镜像/网络操作。第一切片仅三个只读清单，复用已认证的 exact-generation PaneSession::exec_reviewed bounded lane，不新建 SSH，不重连、不触发命令重放。命令用 Docker CLI 显式 rootful Unix socket `unix:///var/run/docker.sock`，去除 DOCKER_HOST/DOCKER_CONTEXT，不接受外部 socket/上下文/参数，不使用 sudo、daemon 配置、更改容器状态或其他 fallback。远端 rootless、Docker CLI 或 GNU timeout 不可用时显示实际失败；当前须有适当权限且显式审核当前 SSH 主机。固定 template 只返回必要的清单字段，省略容器命令/环境/labels、无秘密持久化，并显示实际超时（6秒+1秒kill / exec 10秒）与 256 KiB 共享输出上限。

只有完整 exit_status=0 且整个 JSONL 清单严格成功解析才标 Listed；真实空输出可为零条，恶意控制符/乱码/未知字段/截断/超限或非零退出均不能伪装成空列表。保留真实拒绝/Incomplete(may_have_run)；错误 stdout/stderr 仅普通转义显示，写入/重试/执行和 stdout 作为命令皆禁止。最多 512 条、4096 字节每字段，ID是显示数据，不能拿它直接做后续修改。镜像可有同一个 ID 多个合法 tag，不自动合并。UI 必须绑定确切 pane EntityId/代次/nonce/显示 command_preview 才允许一次 admission，旧回执不能覆盖新目标；此切片未接入 UI，也未实现真实 logs/daemon 状态/容器写操作。测试仅合成 JSON、已有回环 exec 模型，不连接真实 Docker daemon 或外部网络。
