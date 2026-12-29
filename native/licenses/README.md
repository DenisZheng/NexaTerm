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
