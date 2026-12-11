# Files 权限编辑：安全接线与验收

## 本次结论

已核对 #59 基线。先保留现有「属性」中的权限只读显示，未新增权限写入。不能把 SSH exec 看到的同名字符串交给 SFTP 去改：远端 exec 与 SFTP 的路径根或身份可能不同。

- 锁定的 russh-sftp 2.4.0 提供 LSTAT / SETSTAT 和 FSTAT / FSETSTAT。它的 v3 OPEN 不能请求 O_NOFOLLOW。先 LSTAT 再 SETSTAT 有两次按名解析；以 OPEN 得到句柄再 FSETSTAT 也不能排除 OPEN 已跟随链接。
- [OpenSSH lsetstat 扩展](https://github.com/openssh/openssh-portable/blob/master/PROTOCOL) 是可选能力，只解决链接本身与目标的区别，不能约束父目录的路径解析或证明 SSH/SFTP 命名空间一致。
- 不能以普通 chmod、sudo、递归命令或客户端权限位推断作为兼容回退。

## 后续建议

提供显式支持的服务器端能力，由「属性读取」和「权限更新」共用同一身份与文件命名空间。更新只接收枚举化常规权限位和已读对象身份标记，不接受命令文本。原会话不可用即停，不另开到兄弟会话或其他 transport。

在 Linux 能力实现中，逐组件拒绝符号链接并持有目标描述符；从该描述符读取并核对类型、路径上下文、对象身份及权限位。可选基于 [openat2 无链接解析](https://man7.org/linux/man-pages/man2/openat2.2.html) 和 [fchmodat 的 AT_EMPTY_PATH](https://man7.org/linux/man-pages/man2/chmod.2.html)；具体支持由服务器能力协商，不用版本字符串猜测。普通文件、目录以外拒绝；首版遇到 setuid/setgid/sticky 直接保留、拒改，避免内核清除原有位。仅更新描述符所指对象，立即从同一描述符读回实际权限；名称关系失效时明确提示，不重试或报告针对新对象成功。没有能力或文件身份不明时保留只读。

## 真机/fixture 证据

1. 普通可写文件 0644→0600、普通目录 0755→0750，读回一致；目录不是递归更新。
2. 无权限、断线、重连、只读端、SFTP-only、无法确认 chroot 对齐均无写入；出错不显示保存成功。
3. 最后分量或任一父分量是符号链接、替换对象、陈旧身份、特殊位、FIFO 或设备节点均不会改到目标或兄弟对象。
4. 注入 fixture 分别在读取与写入之间切换同一 profile 的 A/B，以及在描述符获取前后替换路径；旧操作不落到新的会话或新的路径目标。明确在 descriptor 已拿到后名称映射可能变化；不得宣传为系统提供按路径条件原子修改。
5. 验证读回、权限不足文案和 Windows 客户端体验；至少测新版普通 Linux、老旧 OpenSSH/CentOS 和 chroot 三类。仅用可丢弃测试目录，不连接用户生产环境。
