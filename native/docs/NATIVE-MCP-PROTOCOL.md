# 原生 MCP 第一个切片：有界、只读合成 stdio 协议（尚非生产功能）

对标固定 Tauri 98fb921：`src-tauri/src/bin/mxterm_mcp.rs:303–413,1036–1191` 是本应用 **MCP 服务端**（不是外部 MCP 客户端），2024-11-05 NDJSON stdio，另有受管回环 HTTP/SSE。现有 2 个 status 名称（含旧 alias）、3 个选定 SSH 元数据工具、8 个 SSH 操作。Tauri 的 read_line 无帧上限，旧 SSE 无界队列，部分 session id 未绑定状态；不复制这些边界差异。当前原生 Cargo.lock/offline cache 未有 MCP SDK；此切片复用已有 serde_json，不添加依赖，明确只支持上述旧版协议安全子集。

- `session_core::mcp_protocol` 不打开 ProfileStore/任何真实文件，不连接网络/SSH，不运行命令、进程或脚本。由可信、独立的本地调用者先创建仅含 id/name/ssh/host/port/username/redacted 的有界不可变投影，展示预览，明确批准后获得 move-only grant 以及必须保持的 owner。RPC 无生成/修改 grant 的方法，也不能传 hostname/用户名/密码/命令来连接。不会序列化 Profile/SavedProfile、私钥路径、指纹、代理/跳板、vault refs、备注或历史。
- 默认 status-only。明确批准的 grant 只允许冻结的选定子集，最多 64 行、每字段上限、id 唯一；不自动读取新配置。owner 撤销/Drop 或 10 分钟截止后不再披露行或计数，已写出的字节无法撤回。未知和未允许 id 同样错误，不能按同名连接重定向。只暴露 get_nexaterm_mcp_status、旧 get_mxterm_mcp_status alias 和（grant 有效时）list_connections/search_connections/get_connection。调用方不能自称批准。
- 帧最大 64KiB（LF 分隔，可 CRLF；LF 不计入，未结束行拒绝），`fill_buf/consume` 只扫描剩余上限+1，超限终止，不无界丢弃/重同步。128KiB 响应上限（包含嵌套 JSON 转义）、1024 帧总量（包括空行）。严格 JSON-RPC 2.0 envelope、递归重复 key 拒绝、序列/浮点/null/超长 id 等不支持、unknown/extra/非法参数泛化错误、不回显原始命令/秘密/输入；有效字符串或整数 id 原样返回。每次有效请求 envelope 消耗 typed id（字符串和整数独立），至多 1024 个，重复 id 拒绝且不改变握手状态。一次 initialize 返回所支持协议版本，必须无 id notifications/initialized 后才有工具调用，ping 支持握手之后，未知 notification 无回应。单次串行，无命令/文件/资源/提示/采样/批处理/分页/自动重试。EOF、读写失败、帧/请求上限不可恢复本 session。同步 stdio 不宣称有 idle/read/write deadline，实际生产 owner 下一阶段必须控制可取消管道和超时/进程退出。
- `native_mcp_stdio_fixture` **仅 Cargo example，不是安装包 sidecar，无生产设置入口**。仅明确 `--approved-synthetic` 才提供硬编码 fixture A，默认 status-only；不能传路径、导入任何用户数据、不访问网络。真实子进程验证（从 native 目录，显式执行，非启动服务）：
  ```sh
  cargo build --offline --locked -p session-core --example native_mcp_stdio_fixture
  python3 tools/test_mcp_stdio_fixture.py target/debug/examples/native_mcp_stdio_fixture
  ```
  Windows 使用该示例的 .exe 文件名。普通 unittest discovery 默认跳过此真实进程测试；开发者也可明确设置 NEXATERM_MCP_FIXTURE_BINARY 为已构建的合成示例绝对路径，再运行 unittest discovery。脚本各进程设临时 cwd/home、最小环境、8s 上限，证明确认前无元数据、确认后仅测试 A、unknown/hidden 等同、无命令工具、超限 EOF/重复字段拒绝及 stdout 无日志、临时目录不创建文件。

## 剩余工作（尚未实现，不标记对齐）

1. 实际 UI 从已打开的原生配置库中取得用户明确选定的投影；确认时 fresh exact row CAS，不打开 sidecar 默认数据目录（旧 ProfileStore 可能会写迁移）。实际连接元数据为个人隐私；授权明确外部接收方、作用域、到期与撤销换代、不能自动扩大。安全地把真实批准快照授予实际进程/连接及 owner，独立 IPC/可取消管道、确切进程退出、stdout/stderr/资源上限；不能按镜像名杀其他进程，不自动重启。
2. 回环 HTTP 服务固定 127.0.0.1，拒非回环 peer、严格 Host（拒 DNS rebinding）/Origin（默认无浏览器 Origin）、所有请求需每次启动代次独立随机 bearer，常数时比较、无 argv/env/日志/query/持久明文 token；轮换/关闭撤销所有旧会话、任务与许可。复用已锁定 Hyper HTTP server 等成熟实现（新增 feature/dependency 另行审查），bounded headers/body/slots/time/read/write，session ID 真正绑定 owner/token generation。内部健康证据或带认证精确 nonce 探测，不能照搬 Tauri 未带 bearer 的健康检查。之后再考虑 bounded SSE、显式安全隧道与更新保护。无 LAN/public bind，也不自称最新完整 MCP。
3. test_connection/server_monitor/execute_command/file+directory upload/download/execute_script 共 8 项，逐项接入已有 native pin-first SSH/SFTP/remote_exec 真实回执；每次请求都需要本地用户审核 exact profile/pane/generation/task+arguments+结果披露，不能把 MCP 调用者 confirm_dangerous 当用户批准；不读取未审阅本机/远端文件、不自动使用 vault/口令，不因失败换主机、重认证、重试或宣称已执行。确认期间变更/撤销要 fail-closed，已发送可能未知，绝不声称可撤回。先真实合成 fixtures 后实际 GUI/跨平台/打包验收，不以菜单代替功能。
