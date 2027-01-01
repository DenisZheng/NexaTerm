# 原生 WebDAV 快照事务协议 V1（无秘密 opaque 命名空间）

> **原生 V1 产品远端写入已停用，本文发布流程仅用于保留的核心及合成测试。**
> 实际自有回环 Apache 2.4.72（mod_dav/mod_dav_fs）测试：两个使用同一旧强
> If-Match ETag 的重叠 PUT 均返回 204，后提交覆盖先提交；两个重叠的
> create-only PUT 均返回 201。另一真实测试中，旧 LOCK 租约下已接纳的 PUT
> 在租约过期后仍返回 204，并覆盖持有新租约的作者已提交内容。因此条件头、
> 成功状态及锁 token 均不能证明通用原子 CAS；不得据此启用产品写入。
> 只读远端恢复及本地加密文件导出仍可使用，Tauri 与通用传输原语不变。

共享事务现另有[原生加密便携连接元数据命名空间](NATIVE-WEBDAV-ENCRYPTED-PROFILE-BACKUP.md)，其公开类型与 opaque API 完全隔离；本文所述 opaque wire 不变。

基线：Tauri `98fb921538c98163c545f67cdf0bb770ae5327be` 的 `src-tauri/src/webdav_sync.rs`、`sync_snapshot.rs`、`sync_import_transaction.rs`；原生增量 base tree `1874e3f1b2ce549dfbff1e6c88e471bf6b063ae4`。Tauri 的 `mxterm-sync` protocol 2/3 manifest 使用固定 `data.enc`/`secrets.enc`、SQLite schema 和独立加密信息，旧上传先覆盖 data/secrets 再上传 `manifest.json`；导入另用数据库事务和 Vault 恢复日志。原生独立数据与此 wire 协议 **不直接兼容**。不修改、读取或迁移 Tauri/原生 ProfileStore、Vault、真实用户数据文件，也不提供本地应用/数据库写入接口。

## 路径、结构和信任边界

在明确审阅的 WebDAV endpoint 根路径下，使用原生独立命名空间（collection 是明确用户指定的 ASCII 小写字母、数字、`-`、`_` 1–64 B 标识，不是传入的路径）：

- `nexaterm-native-sync/v1/<collection>/manifest.json` — 唯一可变发布指针。
- `nexaterm-native-sync/v1/<collection>/objects/<snapshot_id>.blob` — 随机 128-bit 小写 hex ID、先创建后永不由本协议修改或删除的对象。

目录须由调用者通过另一个明确审阅的 WebDAV 操作预先建立并验证（本切片不自动 MKCOL、发现目录、同步、重试或 DELETE）。所有 URL/片段限制、HTTPS、条件头、GET 上限和取消语义复用既有 `webdav` 传输，不建立第二客户端。初始化即校验 manifest/object 路径预算；wire 不含可操控 URL/路径，不允许远端指定其他文件名或跳转。不同 collection 或不同 `SyncScope` 绝不复用观察或认证。

Manifest JSON（严格 struct，未知/重复字段、缺失字段、无效 JSON 拒绝；总长 ≤16 KiB）：

```json
{
  "format": "nexaterm-native-sync",
  "protocol_version": 1,
  "snapshot_id": "0123456789abcdef0123456789abcdef",
  "payload": {
    "kind": "opaque-nonsecret",
    "version": 1,
    "bytes": 3,
    "sha256": "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
  }
}
```

`bytes` 为 1–4 MiB，sha256 为精确小写 64 hex，ID 为精确小写 32 hex。示例对象内容为非秘密 `abc`。未知 format/version/payload kind/version、路径穿越形态、长度及摘要异常均失败。此版仅接受调用者明确确认的无秘密 opaque 字节(`NonSecretPayload::reviewed`)，没有导出真实连接配置、密钥/口令、Vault、文件及加密能力；代码不能自动判断任意字节是否藏有秘密，真实敏感数据不可传入。SHA256 只验证已观察 manifest 与对象的数据一致性，不证明恶意服务端/攻击者未同时替换 manifest 和对象，亦非加密/身份签名。加密便携元数据采用独立 namespace/type；真实凭据同步和完整本地事务仍需独立安全验收，绝不复用 `opaque-nonsecret` 标签冒充已支持秘密同步。

## 显式 scope、认证和观察

`SyncScope::anonymous/basic` 固定 canonical endpoint、collection、明确匿名或经校验的账号名（进程内 Zeroizing，密码不保留）；独立构造的 scope 即使文本相同也不共享身份。`authorize` 消费单次 `BasicCredential`（username 必须与 scope 一致）或明确匿名 `None`，生成绑定准确 scope 的 move-only `ScopedCredential`。发布的三个独立请求都必须提供正确 scope 的认证，任何缺失/错误账号或 scope 不匹配均在首网络请求之前拒绝。密码不克隆、不缓存、不从上一请求隐式获取，调用者必须在同一明确审阅事务下自行提供每一步输入。账号相同不等于服务端授权或密码一定相同；每次仍由服务器单独认证，无失败回退。

`observe(scope, scopedCredential, cancel)` 仅对准确 manifest URL GET，404 得到 Missing；200 必须完整 body、有效 schema、强 ETag。弱/无/歧义 ETag 或未知格式拒绝生成可发布 Observation。404 可能是集合未建立或服务端隐藏权限；之后的条件创建和明确状态处理仍然必须经过，不能视为授权。

Observation 是独立 move-only 审阅记录，精确绑定 scope 和本次强 ETag（不是自己生成的版本标签）。`PublishPlan::prepare` 消费 Observation 与已审阅非秘密 payload，生成随机 ID 和 size/hash，提前构造三个固定请求并检查路径/预算，提供对象/manifest 目标及 prior tag/hash/size 元数据供调用者明确审阅。不能通过公开接口手工捏造旧 ETag 后覆盖指针。

## 保留核心的发布和失败语义（非产品入口）

1. 对新对象 URL 发送 `PUT` `If-None-Match: *`，必须获 201 Created（非合规 2xx 不继续）。已有对象返回 412 停止，不复用该对象、不重试或覆盖。
2. 实际 GET 读回同一对象，按准确 declared snapshot size 作为上限；必须完整 200，字节数、SHA256 与新 manifest 精确一致。错误/超限/partial/缺失或不一致停止。成功建立的对象可能残留，不能自动删除。
3. 仅在前两步成功后 PUT 新 manifest：初次 Missing 用 `If-None-Match: *` 并要求 201；存在用观察所得精确强 **If-Match**，要求 200/204。412 表示条件拒绝，停止，不能偷偷再次观察后重试。成功收据只表示服务器报告已经接受该版本，不承诺它后续未被另一作者推进，也不把收据中的 ETag 直接变成下次发布权限。

对象状态明确区分 `NotAttempted` / `ConditionRejected` / `MayHaveChanged` / `CreatedReported` / `Verified`，指针状态明确区分 `NotAttempted` / `ConditionRejected` / `MayHaveChanged`；正常提交结果为 `ServerAccepted` 收据。取消前不发送，发送后丢回复/超时/取消不能宣称远端未改变；在最终 PUT 丢回复的情况下，manifest 可能已经发布新快照，用户须另行明确 `observe` 查询，不能无条件重送，也不能自动清理对象。状态描述本次历史事实，不代表其他作者之后没动作。HTTP 服务器必须遵守原子资源替换、强 ETag 和条件更新；不能保证不合规服务器正确实施 CAS 或任意外部客户端不改写不可变对象。

旧有效 manifest 引用的对象始终不由本事务修改；上传新对象、验证失败或 412 冲突均不污染旧版本，两作者基于同一旧强 ETag 只有一方提交成功是原子 CAS 服务端的必要前提，
并非当前 V1 能保证的性质（上述 Apache 真实反例违反该前提）。对象残留和历史对象不自动删除。`download` 只从有效 Observation 对其 immutable ID 的对象做完整 GET，精确长度/hash 匹配才交付 `VerifiedSnapshot`（字节与对应已验证 manifest 绑定）；不会读取其它对象或自动应用。若另一个作者并发发布，已审阅的旧快照仍可下载，不能称为下载了最新版本。

## 验收及剩余工作

实际本地 TCP fixtures：首次创建和提交、对象 PUT/GET 在 manifest PUT 之前、两作者同旧 ETag 并发唯一成功及 412、旧对象可读且不覆盖、对象冲突/错误读回/丢回应/意外状态、指针冲突/最终丢回应后显式观察发现实际结果、跨 scope/账号/缺认证首 socket 前拒绝、取消前零请求及对象发送后取消保持 manifest 未提交/对象未知、弱 ETag/非法 manifest/下载 hash/长度/上限失败。只使用合成字节和合成认证，不触碰真实外网、配置、Vault 或凭据。

后续仍需真实服务/平台验收（WebDAV 实际 CAS 语义、并发外部客户端、各服务 ETag/HTTP framing 支持）、目录属性与安全 XML 解释、真实 native 版本化格式、安全加密和秘密保护、账号设置及显式审核 UI、完整事务化本地恢复/回滚、冲突策略和历史对象管理。本切片无自动同步、外联、导出/导入真实数据或凭据、DELETE、垃圾收集。
