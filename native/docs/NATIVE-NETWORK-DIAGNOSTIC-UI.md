# 原生网络诊断：工作区界面
Tauri 固定主线 98fb921 的 DockerToolPanel.tsx 实际 NetworkDiagnostic 表单选择连接、类型、目标/端口、展示真实回执。原生接入 Ping、TCP 单端口、DNS（单域名）、Trace（最多5跳），及明确审核的受限 HTTP HEAD（远端视角）；不提供范围/多端口扫描、自动执行、连续采样、宏、任意 shell 文本。使用当前实际已连接 SSH 窗格，不按保存连接 ID/名称重开会话。

- 工具栏「网络诊断」打开侧边只读工具面板。目标/端口经核心严格 grammar 验证；先审核显示规范目标、类型、端口、真实端点及 Tab/窗格/连接代次和实际固定 command_preview；用户单独确认，才走 SshView 最小委托 Request.start，使用原会话独立 exec channel。已连接 SSH、窗口激活、实际 pane EntityId、TabId、view EntityId、成员/slot、generation、files_context、close_epoch、完整保存记录（如有）、raw 输入及审核 Rc nonce 均匹配。审核视图不挂载可编辑字段；确认前重新校验保存记录，审核展示时定期核对外部规则变化。保存记录修改要求重新审核/连接；任何 target/端口/kind、布局/窗格/代次变化、IME 合成、离焦/失活或面板关闭都会撤销旧审核。无代次回落、跨 pane、重新连接、重试或自动执行。
- 每窗口最多一个明确提交的诊断任务；保留独立 Task 与 original owner、请求、ID、起始面板 nonce。取消 exact任务，关闭/切换窗格/连接失效/窗口失活取消所属旧任务并继续轮询回执，不向新连接转移；旧任务由工作区保存至原回执，后续新草稿不受其覆盖。即使已无可审核 SSH 窗格，若有旧任务/回执，也可打开仅查看历史模式。最近6条本窗口回执（只在内存中），完整窗口关闭时不持久化。旧回执明确原任务/连接代次，未到达回执不宣称完成。
- 以真实 Exit/Rejected/Incomplete(reason, MayHaveRun) 展示，不将 exit zero 当作目标可达、DNS 查询成功或路由抵达。observed_elapsed 是本机观察时间（非实际 RTT），stdout/stderr 只渲染转义普通文本，不解释 ANSI、OSC、HTML、链接或作为终端输入。每流仅展示前16 KiB原始字节、明确标注截断及原总长度；核心仍有独立256 KiB总上限。无凭据、日志/网络输出持久化或外部调用。
- 既有核心的受控 SSH exec fixture，以及 GUI 层纯状态测试覆盖审核 nonce、raw 等价改写、其他 pane、代次/布局/close epoch、IME、回执冲突、Incomplete 及安全显示；实际 Windows/macOS 界面、中文 IME/焦点、滚动/可访问性、真实远端 GNU/Linux工具版本兼容仍须人工验收。没有执行真实网络诊断。

- HTTP HEAD 复用完全相同的审核、当前 owner、原始输入、连接代次及回执绑定。UI 显示规范 URL、请求方法、连接和固定命令。只展示严格验证的 HTTP status，不显示原始 header、body、stderr 或 Location；3xx 不跟随。无凭据、代理或再次尝试，禁止 query/fragment/percent escapes。真实服务未访问；loopback synthetic fixture 待单独运行。其余诊断和已有回执格式不变。
