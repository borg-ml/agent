# 会话生命周期

Borg 将持久会话与显示它的终端分开。本机只有一个守护进程 `borgd`，它拥有所有
会话，负责模型调用、任务执行、工具和子代理；`borg` 终端和已配对的远程客户端
只是查看器和命令客户端。

启动 `borg` 时，程序连接本地 `borgd` 套接字（`$XDG_RUNTIME_DIR/borg/borgd.sock`），
套接字无响应时启动同目录下的 `borgd`，然后建立或找到会话。多个终端可以连接
同一会话（`borg resume`）。关闭一个界面只会断开该界面；正在运行的任务和子代理
会继续。`/quit` 关闭当前界面，如需停止任务请使用明确的中断或停止操作。

`borgd` 一直运行到收到 SIGINT 或 SIGTERM，会话空闲时不会退出。二进制被替换
（例如 `borg update`）后，`borgd` 会在空闲时切换到新版本；`borgd handoff`
（或 `borg update --force`）立即切换，并中断正在运行的任务。

会话事件保存在 `$XDG_DATA_HOME/borg/v2/borgd` 下的 SQLite 中，与
`$XDG_CONFIG_HOME/borg/v2` 中的配置分开。`borgd` 崩溃后，持久会话在它重新启动
后仍然可用。

[返回中文指南](README.md) · [英文规范文档](../session-lifecycle.md)
