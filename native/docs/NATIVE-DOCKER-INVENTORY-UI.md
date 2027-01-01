# Docker 只读库存 GPUI（第一阶段）
固定 Tauri 主线 98fb921538c98163c545f67cdf0bb770ae5327be 的 src/features/tools/DockerToolPanel.tsx 实际调用 dockerListContainers（644–655）、dockerListImages（687）、dockerListNetworks（1012、1258）；原版另有自动刷新、容器控制、详情、日志、镜像运行/拉取等。这次仅接入已通过独立测试的 docker_inventory::Kind::{Containers,Images,Networks} 三个固定只读清单。复用 MultiExec 的当前实际 live SSH pane 标签和既有网络诊断的审核/取消/回执模式、GPUI Button/Focus，无通用命令输入或复制执行入口。

- 工具栏「Docker」打开当前实际已连接 SSH 窗格。选择三种清单之一，审核展示确切连接、代次、固定 command_preview，必须再次明确确认。SshView 受限 wrapper 调用 Kind.start，复用已认证连接的独立 exec lane；不读 SSH 凭据、不建立新连接、不跨 pane、不隐式重连/排队/重复/自动刷新。精确 TabId、pane EntityId、连接 generation、layout view+成员/slot、files_context、close_epoch、原保存记录（如有）、review Rc nonce、Kind、固定预览逐一匹配。确认前再次验证磁盘保存记录，审核时周期复核。切换标签/窗格/布局、代次/配置变化、关闭、失焦/失活、IME busy 均撤销旧审核。保存记录变化后需要重新核对连接。
- 固定远端 Linux rootful Unix socket unix:///var/run/docker.sock；无权限、未安装、版本不兼容、rootless 情形显式失败，不提权、不切换上下文或回退。配置了跳板的窗格拒绝新库存审核；历史回执仍可见。当前 base 未接入 actual jump pane；整合其 is_saved_jump() 后应同时拒绝实际跳板 mode，待当次已认证父链路冻结身份 accessor 再扩展。不能由当前保存记录重新推断实际父链路。只读取已审核三种字段，不读取容器执行命令、labels、日志或 daemon 配置，不提供启动/停止/删除/拉取/容器终端等入口。核心保留 6s 命令级 timeout + 10s exec 总期限和256KiB总输出上限。
- 每窗口一个单次任务；独立 Run ID+owner+generation+原 panel ticket。关闭/owner变化/失活取消原任务，继续等待真实回执，不将任务移交新连接；最近6条内存历史，保留原标签/窗格/端点/代次/类型。即使当前没有可审核 SSH 窗格也可查看历史。迟到旧回执不替换有效历史选择或新草稿，整个窗口关闭不持久化。
- 真实 Exit 0 + 已验证类型的 Rows::is_empty 才显示完整空清单（零条）。非零状态、拒绝、无完整回执 OutputLimit/Cancelled/TimedOut 等 Incomplete MayHaveRun、InvalidOutput/TooManyRows/Malformed、回执来源不符都不显示成功空清单；保留真实失败信息。非零 stdout 不做库存显示；stderr 已由核心安全转义，再做有界纯文本预览。成功列表按每页12条，字段逐一转义且最多512原始UTF-8字节（截断明确标注），完整库存数/页数保留；ID、镜像、端口、网络字段仅普通文本，不执行、不自动跳转、更不直接作为 shell 参数。历史不写文件。
- 自动化纯状态测试覆盖 nonce/错pane/gen/layout/close epoch/固定预览及 configured jump 拒绝、真实空清单与出错/截断/错来源的区别、旧历史不覆盖以及分页、控制/Bidi字段转义；既有 SSH exec/库存合成测试不实际执行 Docker 或连接真实主机。真实 Windows/macOS GUI、焦点/IME 以及远端 Docker CLI 版本/UNIX socket权限兼容仍待真机验收。

## 单容器操作安全门（旧写入路线已撤回）
容器的固定操作 UI 与 core review/dispatch 已限制为只读详情摘要；不允许 start/stop/restart/remove 或无法绑定返回身份的 raw logs。Moby daemon/container.go GetContainer 首先尝试完整 ID，随后名称和 ID 前缀；daemon/delete.go 的删除使用该解析器。即使当前库存行 ID 完整唯一，后续解析仍可能发生名称回退，原先状态预检查也无法与命令原子绑定。不同远端版本/后端的精确语义未验证，因此旧写入和日志路径 fail closed。来源：https://github.com/moby/moby/blob/master/daemon/container.go 、https://github.com/moby/moby/blob/master/daemon/delete.go 。不宣称 Docker 功能完全对齐；未来须证明后端 ID-only 操作和日志身份绑定。
- 每次详情按钮仅创建冻结完整行审核，二次确认仍验证当前窗格、代次、panel ticket、焦点、保存记录、selected receipt/page/index、完整 row、独立审核 Rc 和 selection epoch。运维任务每窗口一次，尝试后退休旧库存，保留原身份及不完整回执。不重试、不隐式刷新。

## 容器详情摘要（只读增量）
复用同一个完整新鲜库存行、精确窗格/代次/回执/页/行/审核与独立操作回执。详情只请求固定 JSON 投影（完整 ID、名称、镜像 ID、状态、运行标志、重启策略/次数、创建/启动/结束时间），不获取原始 inspect JSON、环境变量、命令、标签、挂载路径或网络信息。严格类型、字段、ID、长度和 UTF-8 核对；未知/重复字段、截断、非零退出或不完整回执不展示原始输出（含 stderr）。无自动刷新、重试或修改，仅当前窗口保留独立摘要回执。新增源码合成解析回归，不代表已执行实际 Docker/SSH 或真机 GUI。

## 镜像和网络详情（只读增量）
镜像和网络均限定只读固定摘要：复用完整 ID 库存、独立二次审核和精确回执。镜像 ID 必须为 sha256: 全小写 64 位内容摘要，网络 ID 必须为全小写 64 位十六进制且完整库存无重复。固定字段投影拒绝未知字段、无效身份、非零退出或不完整回执，不输出原始正文或错误内容。不自动刷新、重试或执行删除。Classic Moby 的完整摘要解析走精确 digest，不回退标签；但 containerd 后端删除过程可按已解析的镜像名称执行删除（daemon/containerd/image_delete.go 的 Add with target TODO），无法排除引用并发变更，远端 daemon 版本及后端未知，因此撤回镜像删除。网络 ID 缺失会触发名称解析回退，网络删除亦未启用。来源：https://github.com/moby/moby/blob/master/daemon/images/image.go 、https://github.com/moby/moby/blob/master/daemon/containerd/image_delete.go 、https://github.com/moby/moby/blob/master/daemon/network.go 。真实 daemon 和 GUI 验收待补。
