# 原生 Linux X11 单次明确连接（实验）

固定已保存直连 SSH 私钥配置的 Linux 专用入口「X11…」。仅适用于已安装并由用户信任的本机 Xorg/Xwayland Unix pathname socket / FamilyLocal MIT-MAGIC-COOKIE-1 authority 环境；不读取 DISPLAY/XAUTHORITY 默认值、不启动 X server、xauth 或其他程序。其他 OS 不显示入口。当前只支持无需口令的私钥；若实际密钥需口令，明确停止，不弹普通直连认证或重试。禁止 jump、proxy、vault、批量及自动打开。

1. 用户选择保存配置及手工输入 :display.screen；系统文件选择器选择单个 authority。核对 owner/窗口/原始 saved row、实际选择和一次性 nonce 后，后台 LinuxReview.inspect 只读取 metadata，不读 cookie 或连远端。实际阻塞任务全局一个，许可保留直到退出，即使窗口取消；选择器本身不算接受任何路径。
2. 审核准确的远端地址、用户、SHA256 pin、配置 ID、实际本机 hostname/display、authority path、Unix socket path 和 UID。明确告知 X11 授权允许远端客户端访问本机其他窗格、屏幕内容、输入和剪贴板；不是独立安全沙箱。用户知悉风险后后台复核 metadata，生成不可复制的 prepared attempt，仍不连接。
3. 转入惰性单窗格，重新显示确切审核 metadata；最新实际渲染测量 viewport 加明确「确认连接（X11）」消费一次 ticket。整个已保存目录重新在 writer lock 下 CAS，V6 revision 防 ABA，V5 只证明完整当前内容相同；不自动迁移或写配置。真实 SSH 先核验 pin，认证、PTY request ACK、X11 request ACK、shell ACK；标注 SSH 已连接不代表实际 X 窗口已经出图。
4. 关闭、切换、改变范围、过期布局、取消或 metadata/profile 差异均退休未发起的审核；已经连接则普通 PTY 和明确同 owner 的 SFTP 操作继续。没有保存 origin 用于快照、恢复、自动连接、普通重连；不允许 split grow/move、MultiExec、reviewed command/exec 路由。连接关闭撤销 X11 relay。沿用现有日志关闭 barrier。

Linux synthetic tests only (existing actual SSH/Unix fixture transport+local provider; new profile CAS/parked route and UI permit state tests). No real Xauthority, X server, remote SSH, private key or credentials used. Actual Linux GUI/chooser, keyboard/IME, real X server and remote application compatibility require separate authorized hardware verification.
