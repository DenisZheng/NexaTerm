# 原生 SSH 私钥 PPK

PuTTY PPK v2/v3 支持复用已锁定的 `ssh-key 0.7.0-rc.10` PPK decoder；不增加加密实现或凭据存储。支持 Ed25519、RSA 2048–8192 位、ECDSA nistp256/384/521；拒绝 DSA、未知格式、未支持算法、非标准字段或重复字段。RSA 还限制指数及私钥分量的大小，并在认证之前执行本地签名验证以排除公私钥不一致。PPK v2 的既有 AES-CBC/SHA1 派生为兼容旧格式，不建议生成新 v2 密钥；v3 支持 none/aes256-cbc 和现有 Argon2id/i/d，memory <= 65536 KiB、passes <=64、parallelism <=4、memory×passes <=524288，salt 8–64B；上游每次派生两次，限制总资源。输入常规文件最多 1MiB（原限制），PPK 自身最多64KiB；公/私钥块解码上限1200/4096字节，规范行形、MAC 长度和加密块尺寸预检。支持 CRLF 和文件开头 UTF-8 BOM，无隐式 fallback。

可信主机指纹核验仍在打开本地私钥之前；文件不跟随符号链接/不打开设备或 FIFO。加密 PPK 缺口令仅返回当前连接的单次输入状态，错误 MAC 视为口令错误或损坏，非正常错误不返回底层含内容的 parser error。口令后替换成无加密文件不会静默认证，重连/测试的新握手仍需核对指纹。口令从现有 Zeroizing 所有者直接转移原 String 分配到上游 API，不缓存、不记录、不复制；上游 ssh-key 该 API 的内部 String、解密及 KDF 缓冲区未全部保证零化，因此不能声称端到端全部内存零化，不提供持久凭据库或自动输入。保持现有日志等级约束。

测试只引用 Tauri 主线已追踪的三个公开示例夹具，未新增或复制任何私钥文件。低资源加密回环、ECDSA 三曲线和加密 v2 RSA 改为测试运行时生成新随机密钥，使用现有 ssh-key 与 Argon2/AES-CBC/HMAC/SHA 库生成仅供测试的 PPK envelope。低资源参数并非生产建议；完整既有上游 34-pass 样本仍以显式 ignored 单元测试验证。验证项目保持 v2/v3、加密 v2 RSA、v3 Ed25519、ECDSA P256/384/521 公私一致性和回环 SSH 的口令/指纹/替换/恶意参数拒绝。运行时生成的测试密钥不提交、不分发、不记录；不用于实际主机。此替换候选须重新跑单元、ignored 原样和真实 synthetic loopback 回归；不得把源修改视为已测试。

### Ed25519 fixed-width seed compatibility

PuTTY's actual writer (mirrored source at
https://github.com/larryli/PuTTY/blob/82130c0af86b5021c896353d48be9ae67314f5c4/crypto/ecc-ssh.c)
writes the EdDSA private seed as a length-prefixed fixed-width unsigned
little-endian byte sequence, despite PuTTY Appendix C.3.4 describing an
mpint. The runtime tests use the real writer shape, including fresh
high-bit and nonzero low-bit seeds. The pinned ssh-key 0.7.0-rc.10 parser
treats that sequence as a signed mpint: a 32-byte seed beginning with
zero followed by a byte below 0x80 is rejected as a redundant sign byte,
although the zero is significant in a fixed-width seed. The test records
that known failure for both clear and encrypted inputs. No fallback,
MAC re-computation, byte stripping, or decoder changes are made here.
The upstream fix is RustCrypto SSH commit
https://github.com/RustCrypto/SSH/commit/93bbb2b330f28bc0d993270c8187f506c25b8de7
and is present in ssh-key v0.7.0 and v0.7.1 tags but not the rc.11/rc.12
tags. Use a compatible russh/ssh-key pair in a separately reviewed upgrade
and then invert the leading-zero regression into a positive test.
