# 原生 WebDAV 单次传输核心（不含数据同步）

基线：Tauri `98fb921538c98163c545f67cdf0bb770ae5327be` 的 `src-tauri/src/webdav.rs`、`src-tauri/src/webdav_sync.rs`；原生增量 tree `9bd10bcae1336fa82b57fad06d912396d7c8a8dd`。旧版按目录逐段 MKCOL/PROPFIND depth0，上传 data/secrets 后发布 manifest，GET 限流 512 KiB/64 MiB/16 MiB；旧 PUT 没有条件写入。本核心仅完成独立、受约束的传输原语，不接入旧格式，不复制旧无条件覆盖流程。

## 安全与作用域

- `WebDavEndpoint::new` 校验原始 authority 和路径片段后规范化 URL。远端仅 HTTPS；明文 HTTP 仅允许明确的数字 IPv4/IPv6 回环地址（不接受 localhost、非标准缩写/十六进制 host、域名解析来绕过限制）。禁止 URL 中的用户信息（包括空 userinfo）、query、fragment、反斜杠和控制字符。HTTPS 标准系统 CA 验证及主机名校验，禁止危险自签证书例外、代理和降级。
- Base 路径逐段严格解码一次后重建；拒绝原始/编码 `.` / `..`、编码分隔符或控制字符、无效编码、二次编码歧义、空或仅空白/空白包裹点号的路径段。调用者必须提供未编码的离散路径片段；不归一化或静默 trim、拆分、展开。Unicode、空格、普通 `%` 字面符和其他非 unreserved 字符（含 `; : @ + =`）按 URL 逐段编码；像 `%2F` 的预编码形态拒绝。单段 255 UTF8 bytes、最多 64 段、原始/规范化根 URI 4096 bytes、最终 URI 8192 bytes。基础路径的已明确尾斜杠可保留；PUT/MKCOL 必须有明确附加路径段，避免修改根 URL 本身。对不遵循 HTTP/WebDAV URI 语义的服务端不保证远端文件系统路径隔离。
- 每次由调用者独立审阅目标及操作后形成 move-only `PreparedRequest`，可显示 `target` / `method`。Basic 独立用户名和密码 `Zeroizing<String>`，保留原始 UTF-8 字节，不 trim、不缓存、不自动回退/重试；空密码允许明确提供，用户名不能为空或含冒号，控制字符拒绝，各自 4096 bytes 上限。生成认证的临时明文/Base64/Header 字符串都清零、Authorization `HeaderValue` 标为 sensitive；HTTP 库内部缓冲无法保证完整擦除。无凭据/正文日志、无错误 body 内容、无自动跳转（不返回 Location）。
- 与 `ai_http` 共享内部 `one_shot_http`：已锁定 Hyper 1.13.1、hyper-util 0.1.22、hyper-rustls 0.27.10、Rustls 0.23.49，ring 标准 TLS1.2/1.3；HTTP/1 单次连接，32 KiB/64 headers 限制，禁止连接池复用、取消后的重试及系统/环境代理。只补显式引用已锁定 `percent-encoding 2.3.2`；不引入新版本或 HTTP 客户端。AI 公共接口、头、取消/状态语义维持。
- 请求在执行前已取消返回 `CancelledBeforeDispatch`，不发出网络连接；接受单次请求后发生取消/超时/传输异常只能报告 `PotentiallySent`，不能保证远端未处理。总超时 120s，读体空闲 30s；任何失败不重送、不自动下一步。MKCOL/PUT 不读取响应 body，收到 HTTP 状态只代表服务器报告的结果，不能证明坏服务端遵守条件或事务语义。

## 方法与版本条件

- PROPFIND 固定 `Depth: 0`，仅请求 resourcetype/getetag；200/207 正文按 512 KiB 限制返回原始字节，未解析 XML、未解释 multi-status 内部项。207 本身不代表目标集合存在或内部资源全部成功，未来层必须安全解析并核对目标资源与每项状态。
- GET 只在完整 200 时返回正文；206/404/401/3xx 等仅状态与版本信息，不返回局部或错误 body。拒绝 Content-Range、非 identity 编码、歧义或不明确的 HTTP 消息长度；明确 Content-Length 或单个 chunked framing、严格累计预算与完成校验。调用者指定 0 至 64 MiB 上限（manifest 应选 512 KiB，secrets 16 MiB，数据不超过64 MiB），超限停止且不返回半截；缓冲增长受此上限约束并在释放时清零自身分配。
- PUT 最大64 MiB、只支持 octet-stream/JSON，要求类型级别 `PutCondition::CreateOnly`（`If-None-Match: *`）或 `Match(StrongEtag)`（`If-Match` 单个精确 ASCII 强标签）。不提供无条件 PUT 或 DELETE。响应强 ETag 原样保留、不打印 opaque 值；弱、缺失和歧义/非法标签明确区分，不可直接用于条件写。未来业务必须把已观察的强 ETag 与同一 URL/资源和待写内容的审阅记录绑定，不得自动用新 tag 重试冲突。服务端必须正确实现 RFC 条件语义；412 保留为明确条件失败，不能标记成功。

## 阶段验收范围

合成 local TCP fixtures：安全根 URL/片段编码和负例、真实 PROPFIND depth0、GET/MKCOL、PUT create-only 和精确 If-Match/412/成功版本、不泄漏 redirect 认证、不自动重试、错误 body 不读、内容 cap/截断/压缩/partial 206、取消前零连接、发送后不确定、丢回应/超时不重放、运行时生成的自签证书负例（无私钥文件）；同时 rerun AI transport 既有测试。无真实 WebDAV 服务、真实用户文件、真实密码或系统信任修改。

仍待实现：真实目录存在/属性解释、版本审阅与共享快照存储加密、manifest 提交/并发冲突处理/回滚、跨设备恢复、凭据存储策略、设置 UI、手工触发及跨平台真实服务验收。没有自动同步或后台外联。
