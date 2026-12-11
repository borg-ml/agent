# 自定义与语言

Borg 的用户配置位于 `~/.config/borg/v2/agent.toml`（工作区的
`.borg/agent.toml` 会覆盖其中的值）：

- `agent.toml` 管理界面语言、终端显示、交互偏好、提供商、能力、MCP 和扩展权限；
- Blu 软件包可以增加技能和基于工作流的工具。

点击启动界面右上角的 **Settings**，或运行 `/settings`，即可打开设置界面。界面语言在
**设置 › 外观** 中设置，支持 `auto`、`en`、`zh-Hans`、`es` 和 `ru`：

```toml
ui_language = "zh-Hans"
refresh_fps = 60
```

`auto` 依次读取 `LC_ALL`、`LC_MESSAGES` 和 `LANG`，无法识别时使用英语。
界面语言是本机偏好，不写入会话事件；模型回复语言由 **设置 › 代理 › 回复语言**
（`response_language`）单独设置。

其他常用设置（工作时的消息、保持唤醒、通知、声音、刷新率、编辑差异、工具详情、
思考过程、图标、颜色和名称）都在设置界面中，图标也可用 `/icons` 选择。
详细字段和扩展权限规则请以
[英文自定义文档](../customization.md)为准。

[返回中文指南](README.md)
