# 设计与边界

默认 GPUI + Alacritty，数据库和凭据与 Tauri 隔离。连接配置储存于原生预览目录，端侧使用已校验主机指纹。每个窗格的文件状态按实体与连接代次维护。另开 SFTP RPC 通道，终端不等待文件传输。工作区左侧显示紧凑的 Sessions/Files；继续使用 native 既有 Button、Input、上下文菜单和终端配色。
