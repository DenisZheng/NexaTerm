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

## Local formatter worker candidate

- Independently pinned direct dependencies: dprint-plugin-json 0.21.1 (JSONC only; strict JSON retains the existing session-core formatter), jsonc-parser 0.28.0, dprint-plugin-typescript 0.100.0, markup_fmt 0.28.0, quick-xml 0.41.0, html5ever 0.27.0, markup5ever_rcdom 0.3.0, malva 0.16.1, raffia 0.13.0 (span_ignored_eq). Offline Cargo resolution adds 44 package identities without removing or replacing an existing version. The additional direct HTML validation dependencies were already locked.
- All newly added package identities were checked against their pinned local registry Cargo manifests and available license files. Bundled license files match the exact cached crate contents, apart from CRLF-to-LF normalization in text_lines 0.6.0/0.7.1 and quick-xml 0.41.0 and removal of extra terminal blank lines in ar_archive_writer 0.5.5; the LLVM exception and all substantive license and copyright text remain intact.
- The following crates omit standalone license files from their published archives. This candidate preserves the existing prototype's copies of the corresponding upstream release-commit license texts, and rechecked each crate's local .cargo_vcs_info.json against those recorded release commit IDs (not a fresh external-source retrieval): bytes-str 0.2.9 (19f6487518dbebbc198346bfb979313ef457199e), capacity_builder_macros 0.3.0 (61370ade72f9ed5e3f40fb261f92057c3486ed83), dprint-swc-ext 0.28.1 (9f8e869ac1d6f313f24a1217b7c958fdb38922a1), css_dataset 0.4.1 (0fda0754f7f42d8d90ecde895d8c6f8655c0e3d9), malva 0.16.1 (ce7f5f864c8d6fad7766344f56131b9492e29776), markup_fmt 0.28.0 (17c54e4fe0804f4b9ac5af8ada85a6695f0dcd68), raffia 0.13.0 (f5cfbbdff33e4c1370940a48a76d26e5202b151d), raffia_macro 0.2.1 (102dbcb4c45c55f0bfe5e0bef664da6cf79f7f86).
- These 12 SWC-related crate manifests declare Apache-2.0 but contain no standalone license file in the cached archive: ast_node 7.0.0, better_scoped_tls 1.0.1, from_variant 3.0.0, string_enum 1.0.2, swc_atoms 10.0.1, swc_common 27.0.0, swc_ecma_ast 30.0.2, swc_ecma_lexer 46.0.0, swc_ecma_parser 47.1.0, swc_eq_ignore_macros 1.0.1, swc_macros_common 1.0.2, swc_visit 2.0.2. The retained swc-upstream-current-APACHE-reference.txt remains a reference only; review the exact release sources and any required notices before formal distribution. This is not a complete release-wide license audit.

- Experimental native MCP pure request-head parser: adds a direct edge to already locked `httparse 1.10.1` (MIT OR Apache-2.0), preserving cached crate license texts (the extra terminal blank line of LICENSE-MIT is normalized). No new package identity, server feature or live listener.

- Explicit MCP bound library: direct reuse of already locked socket2 0.6.7 (MIT OR Apache-2.0), `all` feature for Windows exclusive-address bind before listener creation. Actual cached license texts preserved; no new package identity or version.

- Remote editor syntax highlighting: enables only gpui-kit 0.13.0's existing `syntect` feature with default features disabled. The component pins syntect 5.3.0's parsing/default-syntaxes/regex-fancy and two-face 0.4.5's syntect-fancy, without native Oniguruma. Cargo.lock adds six identities: syntect 5.3.0, two-face 0.4.5, bincode 1.3.3, fancy-regex 0.16.2, bit-set 0.8.0 and bit-vec 0.8.0. Existing identities remain. All six cached registry archives match their locked SHA-256 checksums. The corresponding crate license texts and two-face's bat notice are retained here; two-face embedded notices are decoded from the exact archive's acknowledgements_full.bin with its documented bincode schema, retaining all syntax and theme records. Text files have trailing whitespace and line endings normalized only. Syntect's own bundled default syntax asset provenance and the full transitive release license inventory remain subject to review before distribution.

- dprint-plugin-typescript 0.100.0 also bundles MIT notices for Tailwind CSS and prettier-plugin-tailwindcss at `src/tailwind/LICENSE.tailwindcss` and `src/tailwind/LICENSE.prettier-plugin-tailwindcss`. Both exact archive texts are preserved separately here; the archived dprint crate was verified against Cargo.lock. This does not establish complete transitive or embedded-asset license coverage.

## SSH transport security upgrade candidate

- Exact russh 0.67.1 (non-yanked), ssh-key 0.7.1, unchanged russh-sftp 2.4.0. Resolver adds/replaces 25 package identities; all pinned registry archive SHA-256 checksums verified against Cargo.lock and available license notices copied. Preserve both alternatives where provided, plus BSD/Apache notices. No AWS-LC, GSSAPI or ML-DSA feature activated by the native russh dependency. `ml-dsa` is an optional resolved identity, not in the Linux active dependency tree.
- The russh 0.67.1, russh-cryptovec 0.66.2 and russh-util 0.66.0 published archives omit the standalone license. Exact upstream root `LICENSE.txt` at the archived release commits `44cdd087752f990b02e32ed6558c39050d3bc715`, `783e717f416b0d57b4d85ffb64de6853fb519634` and `407355ec6e961934e35c0da37ba3a14cf3a40068` is identical Git blob `d645695673349e3947e8e5ae42332d0ac3164cd7`; source SHA-256 `cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30`. Copied into the component-specific Apache license files. Other licenses originate from checksum-verified archives. Line endings and trailing whitespace/final blank lines normalized only; substantive copyright and licensing text retained. This remains a candidate attribution supplement, not a complete formal release license audit.

- TLS regression fixture identities are generated in test memory using pinned dev-only rcgen 0.13.2 (MIT OR Apache-2.0) and yasna 0.5.2 (MIT OR Apache-2.0). Registry archive checksums matched Cargo.lock. rcgen LICENSE copied from the checked archive; yasna archive lacks standalone notices, copied exact published commit `b7e65f9a4c317494cce2d18ea02b3d6eaaea7985` LICENSE-APACHE blob `16fe87b06e802f094b3fbb0894b137bca2b16ef1` and LICENSE-MIT blob `eaa67b3cb827ab4ece77b37e2de875657fc3cdee`. Notices normalized only for trailing whitespace and line endings. No production trust override or stored key.
