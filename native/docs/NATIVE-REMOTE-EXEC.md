# 原生 SSH 独立 exec 基础

复用已有已认证 russh Handle 和实际 shell ACK 后的连接代次，独立 session 子通道执行明确审核命令。无 PTY 按键拼接、无第二次认证或凭据保留、无自动重连/重放。非 SSH、断开、过期代次和正在执行/清理的通道拒绝。原生不直接复制 Tauri remote_exec_pool 的独立重连行为。

`ReviewedCommand` 仅为调用方已审核文本的边界（非空、无 NUL、最多 16 KiB），调用方必须另外确认功能及精确目标；不是 shell 参数转义 API。每条连接最多一个在途 exec；独立队列，与 PTY 和 SFTP 并发。不开 PTY/不请求 shell、不发送 stdin 数据。执行绝对预算 10 秒涵盖开通/ACK/读取，合计输出上限 256 KiB，分别保留 stdout/stderr 原始字节。仅实际 Success ACK、明确 exit-status 和 EOF 或 Close 后才返回 Complete（非零退出码亦明确返回；由功能层解释）。拒绝、协议异常、缺状态、信号、超限、取消/超时/断连都有区别；未完成结果不作为完整监控数据。`may_have_run` 是保守的可能已提交标志，取消/关闭通道不保证远端进程终止；不重试。

取消或超时开通时不取消已可能发送的 open Future 后立即开新通道；保留单在途额度直到迟到通道关闭或原连接结束。关闭确认另有短限时；若对端无关闭应答，报告执行结果并保留额度直到迟到关闭/连接结束，避免重复创建无人接收的通道；PTY 与 SFTP 不被 exec 单项失败主动停止。旧连接代次结束后不会把任务带入新连接。

实际 TCP fixture（服务端只识别固定模拟命令，无真实 shell/系统进程）：stdout/stderr 与非零退出、拒绝、缺 exit-status、ACK 前数据、输出超限、Busy、stale/local 拒绝、取消后独立 PTY/SFTP 仍可用、断连后新代次零重放、绝对超时。还有队列/输入上限单测。核心 API 供运维功能共用；首个主机监控 UI 见下，进程、Docker、网络诊断、计划任务尚待接入。后续各功能须绑定独立操作与回执，解析严格、区分只读和写入。真实远程主机、Windows/macOS GUI 未验收。

首个原生只读监控：工具栏「主机监控」绑定当前实际 SSH 标签/窗格/代次，明确点击「刷新只读指标」才执行固定 Linux 脚本；读取 hostname/uptime/uname、os-release、/proc/stat、loadavg、meminfo，显示主机、系统、运行时间、逻辑核、负载、内存/交换和两次同窗格同代次采样的 CPU 使用率。严格完整有序 section、去重、非有限值/溢出拒绝，CPU counter reset 与核集合变化返回未知；缺失数据不伪造成零。未完成/非零退出不作为新样本；取消/切换/断开清理任务与呈现，失败保留明确标注的旧样本。不收集进程参数，不修改主机，不插入用户命令，不自动刷新或重连。后续补全图表、周期刷新、CPU 详细频率、GPU/磁盘/网络/进程、Docker、诊断及计划任务。实际 TCP fixture 识别固定监控脚本，仅返回合成指标，无服务器 shell。

详细监控切片：手动切换基础/详细，再刷新或明确开启 3 秒间隔自动采样（按上一次实际完成后计时、一次仅一条，失败/部分解析异常、目标/窗口/交互变化停止；不自动重连）。详细脚本复用 Tauri 固定 Linux 只读来源：lscpu/cpuinfo/sysfs 频率及系统最高温度传感器、NVIDIA GPU、df/lsblk、/proc/diskstats、ip 默认路由/接口地址、sysfs ifindex/状态/速率、/proc/net/dev，以及 CPU 排序最多 80 个进程（仅 comm，不含 args）。网络/磁盘速率采用同一已复核窗格同代次、实际远端 uptime 差和 checked counter delta；设备识别 major/minor/name，网卡 name+ifindex，重置或未知为未知。可用的基础/详细指标保留，独立详细子段格式失败明确列出而非置零/伪造；严格完整有序 envelope 损坏则整次拒绝。CPU/GPU、磁盘、网络、进程分页 20 项；含可选数据源缺失提示。df/nvidia-smi 等可能等待，已有 exec 绝对预算、取消与未确认关闭额度限制仍适用。只有读取和显示，无信号发送、Docker、远端配置修改。真实 TCP 服务器只回复合成指标，固定脚本通过本地 sh -n 语法检查（未执行真实服务器脚本），精确窗口/焦点/IME 的 GUI 实机验收仍待完成。
