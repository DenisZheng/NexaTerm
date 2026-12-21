# 原生预览包依赖说明

- `russh 0.61.1`：上游清单声明 Apache-2.0；发布 crate 未附独立许可证文件，
  本目录内的 Apache-2.0 正文可供查阅。
- `ring 0.17.14`：随包保留上游 LICENSE、BoringSSL 及其他组件版权和许可证文件。
- `russh-sftp 2.4.0`：附上游 Apache-2.0 许可。
- `tempfile 3.27.0`：本地历史导出使用，随包保留上游 MIT 许可。
- `portable-pty 0.9.0`：本地 PTY/ConPTY 使用，保留上游 MIT 许可。
- 此目录不等于完整传递依赖许可清单；公共发布前须按 Cargo.lock 补齐。
