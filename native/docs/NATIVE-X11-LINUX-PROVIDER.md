# 原生 X11：Linux 本地 authority / Unix socket provider 核心

状态：独立 Linux session-core 实现；没有 GPUI 确认入口，不代表真实 X server 连接或跨平台验收。普通 SSH、Tauri 导入、vault、jump/proxy、reconnect 都不会继承 X11 选项。Linux 内核必须支持 openat2；不支持时返回 KernelUnsupported，绝不降级到宽松 open、TCP、抽象 socket、环境变量、xauth subprocess、无 cookie 或 xhost。

## 来源、实际范围

复用已锁定 rustix 与既有 russh + ChannelLease X11 route，不新增协议客户端。Authority 文件格式按 X.Org libXau [AuRead.c](https://sources.debian.org/src/libxau/1:1.0.3-3/AuRead.c)（big-endian u16 family、四个长度前缀字段），FamilyLocal=256 来自 X11 [Xauth.h](https://eic-code-browser.sdcc.bnl.gov/lxr/source/include/X11/Xauth.h)，本机 Unix hostname 语义参照 [Xtransutil.c](https://eic-code-browser.sdcc.bnl.gov/lxr/source/include/X11/Xtrans/Xtransutil.c)。当前仅支持本机 uname hostname、选定规范 display number、MIT-MAGIC-COOKIE-1、恰好 16 字节的唯一 FamilyLocal 记录。这比一般 libXau 客户端策略严格：不支持 FamilyWild、XAUTHLOCALHOSTNAME 特例、XDM/其他协议、TCP/远端 X display 或只监听 abstract socket 的 server。实际 Xwayland/Xorg 环境如果符合才可能使用，尚未实测。macOS/Windows factory 不编译。

## 两步显式授权 API（仍无 GUI）

- `x11::LinuxReview::inspect(target, display, authority_path)`：由未来 UI 背景任务读取仅 metadata；不读取 authority 内容，不连接本地 X server/远端主机。Target 包含明确 host pin/用户/认证方式；不支持 proxy。调用方必须显示且绑定 target、fingerprint、display、authority、hostname、socket path/UID，明确 X11 forwarding 允许远端 X 客户端访问本机桌面，不能当作隔离沙箱。
- `review.confirm(one_time_attempt_inputs)`：消费 exact review，重新核对 local metadata；只有用户再次确认后调用，产生 opaque `ReviewedX11Attempt`。既有 `Connection::start_reviewed_x11`（详见 transport 文档）进行固定 fingerprint 验证、SSH 身份认证、PTY ACK、X11 request ACK，再激活 owner。远端地址/密钥 pin 不可在 confirm 时替换。GUI 必须丢弃陈旧/已撤销/owner 切换 review，不能把任何自动路径转为这个 API。
- ChannelLease 解析有界 X11 setup、恒时验证每个 owner 的 fake cookie 后，才能调用 private Linux provider。Cookie/MIT bytes 只经 zeroizing 容器传入已批准本地 socket；不会发送真实 cookie 给 SSH peer、写磁盘、记录日志或存配置。
- Authority 须为选定的绝对 UTF-8 普通文件、不含控制字符/空组件/dot path、euid owner、group/other 无权限、单链接、>0 且 ≤64KiB。所有 path components 由 openat2 NO_SYMLINKS/NO_MAGICLINKS 核对；O_PATH 原始 descriptor pin dev/inode，读取前后比对完整 stat identity（含 size/mtime/ctime）。O_NONBLOCK + fstat 在任何 data read 前拒绝不符/非普通文件。扫描 BE metadata 字段时仅读取候选匹配元数据，不读取其他记录的 auth data；唯一性和整份记录边界通过后才 pread 16-byte 匹配 data。损坏、重复、空/全零、变更一律拒绝。
- 仅 `/tmp/.X11-unix/X<display>`，两级目录 root-owned，group/other writable 必须 sticky；原始目录/socket identity pin，socket uid=root 或 euid，socket 必须是单链接 Unix socket。连接后 Linux SO_PEERCRED uid 必须等于批准 socket uid，目录+socket+authority metadata 再核对，才返回 LocalPeer 执行真实 cookie rewrite。不会自动连接其他 endpoint，不接受用户任意 provider。
- 同 UID 或 root 控制的恶意 X server/同 UID 攻击程序、挂载命名空间或受控内核不在信任边界内；文件元数据和 peer uid 无法证明 app/server 程序身份或消除同 UID 替换竞态。用户必须仅选自己信任的本地 X server。X11 协议授权通常允许广泛客户端访问，不能声称限制截图/输入/其他窗口/clipboard，后续 UI 必须明确风险。
- owner revoke/channel timeout 使 attempt cancellation token 生效；local provider 的实际 spawn_blocking 文件读取每 owner 1、全局 2。已经进入内核阻塞 syscall 无法强制取消，permit 移入 closure 持有至实际退出，超时/drop 不会发布 late cookie、不会再启动 connector。连接 future 可取消，连接前后及返回前检查 gate；已接入但未发布的 socket drop，不发送任何 cookie。元数据检查本身也可能阻塞：未来 GUI 必须后台执行，不开无限探测 worker。不会启动任何 xauth/Xserver/其他程序。

## 验收

仅合成 binary marker fixtures、权限/路径替换和 Unix socketpair；不读取真实用户 Xauthority/DISPLAY，不访问真实 X server、SSH 主机、凭据或用户配置。现有 russh synthetic duplex 测试仍进行真正 SSH channel 状态测试而无网络。独立测试需证明拒绝 wildcard/错误 host/display/协议、歧义/截断、权限/链接/替换异常、无关 credential bytes 未读取、revoked/cancelled late completion 不连接且 actual permits 保留、postconnect verification failure 不发布 cookie。真实 Linux X server trust/host/peer/path + GUI review/current-owner + remote X app 手动验收另行；macOS/Windows 不适用此 Linux provider。
