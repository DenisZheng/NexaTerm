# 原生凭据库独立 bounded worker（C2 管理接线基础）

复用 C1 的独立 native master-only AES-GCM/Argon2id vault；不接 SSH/代理、Profile、Tauri/OS 凭据，未实现主密码 UI/保存连接引用/自动解锁。所有未公开 secret 值仅 move-only 交给专用线程管理，API 返回操作回执、类型化引用、元数据，不返回 raw secret 或 master。无凭据日志，没有 Debug/Clone 的操作类型。

单 owner 一次只允许一个待执行/在途 job，bounded channel，不阻塞渲染线程。所有 submit 必须使用当前授权 epoch，携带 id 与 epoch，元数据查看/修改/改密只在解锁态明确提交，锁定态仅 create/unlock。request_lock 立即逻辑撤销旧 epoch 并退役活动 token，新请求在 worker 实际锁定前拒绝；锁确认后旧 epoch 不能读或改。KDF/IO 始终后台，已经准入的 KDF 不保证可中断；实际写入已经完成时取消/锁定回执 Retired{committed:true}，绝不假称回滚/重试。取消前未准入则不执行；取消在途中后 worker 清空租约并锁定，不回送过期元数据。改密成功自动锁定、推进 epoch；C1 发现 stale/revoked/invalid 文件即锁定。worker异常中止时 WorkerStopped 不证明未写入。worker drop逻辑退役，后台最终锁/清 key/lease，不阻塞 GUI。

未来界面须以键入/IME、窗口/owner/review nonce 与 worker epoch/id 一起确认，验对回执并显式展示 lock acknowledgement 或不确定 commit，窗口关闭前等待/明确处理旧在途写入。不能仅由旧回执推导已解锁，不能自动重上密码或缓存。当前只允许元数据管理 API；未来 SSH pin-first、代理 reviewed endpoint scope、单节点 credential reference / reveal 及 OS 密钥策略在独立切片实现。合成临时真实加密测试覆盖一次 create/list/insert/错误 master、epoch撤销、正在完成已提交创建时锁定（确定性barrier）与 committed retirement，不访问真实凭据或网络。
