# NexaTerm Native · P1 双窗格与重连

未签名 Windows x64 开发包。解压到单独目录即可运行，不安装、不更新、不读取现有 NexaTerm 的连接、凭据或配置。

## 实机验收：单窗格 SSH

准备测试账号和专用无口令 Ed25519 私钥（验收后撤销测试公钥）。通过服务器控制台或管理员已核验的渠道取得**主机**公钥指纹，例如服务器控制台执行 `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`；本程序只接受已核对的 `SHA256:…`，不自动接受陌生主机。不要以本次未验证握手或同一网络上的 `ssh-keyscan` 作为唯一信任来源。若目标会协商其他主机密钥类型，须独立核对该算法对应的公钥指纹。

在解压目录中的 PowerShell 启动（一行；替换四个参数，IPv6 用 `[::1]:22`）：

```powershell
.\nexaterm-native.exe --ssh "test.example.com:22" "testuser" "C:\Keys\nexa-p0-test" "SHA256:替换成主机指纹"
```

1. 用错误指纹启动一次，应显示“主机指纹不匹配”，无 shell；用正确指纹启动，看到「SSH：已连接」和服务器提示符。
2. 在英文键盘模式输入 `printf 'NEXA-P0-OK\n'` 并回车，确认结果。用方向键与退格编辑，Ctrl+C 能结束测试命令。专用临时私钥仅由客户端本地使用，不记录输入或输出。
3. 分别在放大窗口前后运行 `stty size`，远端输出的行、列应变化；可各测 Windows 100% / 150% 缩放。关窗应退出进程；另一次输入 `printf 'NEXA-P0-FINAL\n'; exit 0`，应保留最后一行 `NEXA-P0-FINAL`，并显示退出码 0。
4. 双击不带参数时仍进入离线回放：第四行绿色 `OK` 和中文正确，第五行块光标在 `$ ` 后，窗口可关闭。

中文输出可验证；中文输入法、AltGr、剪贴板、SGR 鼠标及连接中的滚动回看按下文分别实测。固定单元尺寸与简化字形布局暂不承诺所有全屏 TUI 正常。

## 实机验收：双窗格 SSH

使用两个测试目标，也可以明确指定同一测试目标两次；两格分别建立 SSH 连接。每组参数都要填各自的可信主机指纹。PowerShell 单行示例：

```powershell
.\nexaterm-native.exe --ssh-split "left.example.invalid:22" "testuser" "C:\Keys\nexa-left" "SHA256:替换成左侧主机指纹" "right.example.invalid:22" "testuser" "C:\Keys\nexa-right" "SHA256:替换成右侧主机指纹"
```

1. 第一格默认接收按键。左侧运行 `printf 'NEXA-LEFT\n'`，点击右侧后运行 `printf 'NEXA-RIGHT\n'`，分别确认输出只出现在对应窗格。
2. 分别运行 `stty size`。只拖分隔条、保持整窗尺寸不变，再各测一次：一格列数增加，另一格减少，行数不变。再分别在 Windows 100% 和 150% 缩放验证。
3. 右格输入时左格保持输出；让左格退出，右格继续输入，左格不自动重连。把一侧换成错误指纹重复一次，该侧必须拒绝，而另一侧仍可登录。

4. 在左格点「断开」，等按钮变为「重连」。期间右格保持可用，左格保留已显示内容且不再接收按键。拖动分隔条再点左格「重连」：左格清屏，重新校验原主机指纹，登录后 `stty size` 应对应当前布局；右格不重连。没有自动重连或输入重放。
5. 另测握手过程中点击「断开」、断开后快速重复点击「重连」、重连时服务器更换主机密钥。每次只影响所点窗格，主机指纹变化必须拒绝。把窗格压到最窄，在 100% / 150% 缩放确认按钮仍可点击。

## 实机验收：窗格选区、复制与粘贴

- 左键拖选，右键「复制」或 Ctrl+Shift+C。拖选时该窗格显示选区快照，SSH 后台仍顺序处理输出；复制、Esc、点击网格、输入或重连后恢复实时画面。验证跨行、CJK、组合字符与遮掩字段。
- 在目标格右键「粘贴」或 Ctrl+Shift+V，确认只有该格收到文本且不会附加 Enter；Ctrl+C 不变。分别在两格开启/关闭括号式粘贴，确认多行与制表符在未开启时被拒绝；其他控制字符和超过 64 KiB 的内容拒绝。远端 OSC52 不读取或改写本地剪贴板。
- 右键菜单用 Shift+F10 也可打开；切换窗格、断线或重连后，旧菜单不能写入新的连接。

## 实机验收：Windows 中文输入

- 用 Microsoft 拼音在左格输入「你好」。组合态在本地显示，按空格、方向键或 Enter 选词；确认后真终端只应收到一次「你好」，随后主动按一次 Enter 才发送回车。普通英文、Ctrl+C、粘贴与单窗格一并回归。
- 拖动分隔条或调整窗口后，分别在 Windows 100% / 150% 缩放、普通屏与 vim/tmux 备用屏观察候选窗是否跟随该格的光标。光标为逻辑窗口坐标，由 Windows 平台负责 DPI 换算。
- 左格仍有组合时点击右格，或断开并重连左格，确认迟到的旧组合不能发往任何新目标。放弃的组合终止前不接收跨窗格的提交；若应用未收到系统结束事件，可能需要重新输入被保守丢弃的第一次提交。物理 Windows 键序仍需验收。

## 实机验收：vim/tmux 鼠标与回看

- 左格启动 vim（`set mouse=a`）或启用鼠标的 tmux；确认左键、拖动和滚轮按 SGR 送给当前程序。右键始终打开本地窗口菜单；按住 Shift 走本地选区或回看，旧式非 SGR 鼠标不转发。
- 右格产生多屏输出，滚轮回看并复制历史；左侧鼠标和右侧历史互不影响。回看期间不将历史坐标发送给远端，输入时回到底部。打开和关闭备用屏后核对原缓冲内容仍在。
- P1 验收包只作为独立未签名 Windows x64 开发包。上下分屏切换、旧式鼠标协议与其它终端高级窗口能力不在本包范围。

## 构建与测试

在 `native/` 目录执行。使用 Rust 1.100.1、Visual Studio 2022 C++ 桌面工具及 Windows SDK（需要 `fxc.exe`），目标 `x86_64-pc-windows-msvc`。无需 Node、WebView2 或 Zig。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --release --target x86_64-pc-windows-msvc -p nexaterm-native
```

`cargo test --locked -p terminal-runtime -p session-core` 可在 Linux 运行。SSH 测试只监听回环地址，生成一次性密钥并用协议夹具核对认证、PTY、尺寸、方向键模式、VT 自动回复、输出与断开，不执行系统命令。Windows 工作流另运行成品 `--self-test`，该检查不创建窗口、不连接服务器；真实 shell 和原生 GUI 另验。

- `terminal-runtime` 使用上游 `alacritty_terminal 0.26.0`，顺序解析原始字节，导出完整且独立的屏幕快照。远端 OSC52 不接入系统剪贴板。
- `session-core` 沿用现有 NexaTerm 的 `russh 0.61.1` 协议依赖；只接受显式主机指纹和临时密钥，当前不迁移 Tauri 的凭据服务。为保持椭圆曲线依赖兼容，锁文件中的 `primefield 0.14.0-rc.9` 与 Tauri 当前锁定版本一致。
- `desktop` 使用 GPUI Kit 0.13.0 的默认 GPUI 后端。不修改现有 Tauri 项目、数据或发布流程。

## 许可范围

项目许可见 `LICENSE`。`licenses/` 收录原生开发包相关许可。对外分发前仍需按锁文件核对完整传递依赖许可及通知。
