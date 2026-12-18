# P5-A：真机验收与跨平台构建门禁

## 用户流程与原则

沿用 P4 Windows x64 预览跑一轮真机验收；独立 CI 收集 Linux x64 / Wayland 和 Apple Silicon 的原生构建证据，给下一步 GUI 验收提供基线。WS-E04/WS-F01 会话及文件归属不变。本片段仅构建、自检、记录；不修改产品交互、凭据、打包签名、稳定更新或主线。

## 验收

- P5-A1：Windows 用精确 P4 ZIP 与测试账户执行五组验收；没有真机证据记录为「待验」，不替代为 Windows CI。
- P5-A2：Linux x64 和 macOS arm64 分别在原生匹配 runner 锁定工具链编译 Release，先跑 Rust workspace、导出和跨语言迁移回归；记录实际硬件架构、工具链、产物摘要及无窗口自检。
- P5-A3：Linux 断言解析到 Wayland 且未启用 X11，记录 ELF/动态库、glibc 所需符号下限；macOS 验证 arm64 slice、记录 SDK/部署加载命令。图形、签名、分发与最低 OS 兼容性单独验收。
- P5-A4：只有 P5 独立分支触发，只读仓库权限，不使用凭据、不上传可执行文件，不动 P4 Windows artifact、main、RC2。
