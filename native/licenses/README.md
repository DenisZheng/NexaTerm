# 原生预览包依赖说明

- `russh 0.61.1`：上游清单声明 Apache-2.0；发布 crate 未附独立许可证文件，
  本目录内的 Apache-2.0 正文可供查阅。
- `ring 0.17.14`：随包保留上游 LICENSE、BoringSSL 及其他组件版权和许可证文件。
- `russh-sftp 2.4.0`：附上游 Apache-2.0 许可。
- `tempfile 3.27.0`：本地历史导出使用，随包保留上游 MIT 许可。
- `portable-pty 0.9.0`：本地 PTY/ConPTY 使用，保留上游 MIT 许可。
- `serialport 4.10.1`：附 MPL-2.0 正文及上游声明；对应版本源代码见 [crates.io 归档](https://crates.io/api/v1/crates/serialport/4.10.1/download)。本项目未修改该库。
- 此目录不等于完整传递依赖许可清单；公共发布前须按 Cargo.lock 补齐。

- 工作区快照：直接复用现有 Cargo.lock 已包含的 sha2 0.10.9，保存非秘密连接字段绑定摘要，不新增版本。附该 crate 实际随包许可证原文。

- PPK 支持：直接复用 russh 已锁定的 ssh-key 0.7.0-rc.10，启用 `ppk` feature；附上游 Apache-2.0/MIT 许可。测试专用公开示例密钥来源同版本 crate 的 tests/examples，与 Tauri 已收录夹具一致，禁止生产使用。

- 代理 HTTP Basic 单次认证：直接复用 Cargo.lock 已有的 base64 0.22.1，使用预分配零化缓冲区，附该版本许可证原文。

- Native master-password vault core (standalone, not wired to UI or SSH): direct reuse of the already locked RustCrypto aes-gcm 0.11.1 and argon2 0.6.0; explicit zeroize features, no new crate versions. Both are MIT OR Apache-2.0; actual crate license texts included.

- Native AI endpoint normalization: directly reuses URL 2.5.9 already in Cargo.lock through GPUI; no new version. The actual MIT and Apache-2.0 license texts are included.

- MobaXterm preview: reuse existing Cargo.lock encoding_rs 0.8.44; the upstream copyright and Apache/MIT/WHATWG license texts are included. No new crate version.

- Native AI transport: directly reuses the locked hyper 1.13.1, hyper-util 0.1.22, http-body-util 0.1.5, hyper-rustls 0.27.10 and rustls 0.23.49, with ring, native root trust and HTTP/1. The actual crate licenses, including existing tokio-rustls 0.26.6 and rustls-native-certs 0.8.5 (the latter is Apache-2.0 OR MIT OR ISC at your option), are preserved; no new versions or system proxy dependency.
- TLS regression fixture identities are generated in test memory using pinned dev-only rcgen 0.13.2 (MIT OR Apache-2.0) and yasna 0.5.2 (MIT OR Apache-2.0). Registry archive checksums matched Cargo.lock. rcgen LICENSE copied from the checked archive; yasna archive lacks standalone notices, copied exact published commit `b7e65f9a4c317494cce2d18ea02b3d6eaaea7985` LICENSE-APACHE blob `16fe87b06e802f094b3fbb0894b137bca2b16ef1` and LICENSE-MIT blob `eaa67b3cb827ab4ece77b37e2de875657fc3cdee`. Notices normalized only for trailing whitespace and line endings. No production trust override or stored key.

- Macro privacy patterns: directly reuse already locked regex 1.13.2; actual Apache/MIT license texts included.

- Native X11 authentication core: directly reuses already locked `subtle 2.6.1` for constant-time cookie comparison; actual upstream license retained. No new crate version.

- `subtle` license text is unchanged apart from trailing-space normalization in the upstream last line.
