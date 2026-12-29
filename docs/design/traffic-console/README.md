# Traffic Console 设计基线

Traffic Console 是本地流量实验的操作台。画面覆盖实验配置、运行控制、包数进度、吞吐和运行历史。现有实现的契约和验收入口见 [E11 实验控制台设计](../E11-experiment-console.md)。

设计源为团队项目 `Team folder` 中的 [Traffic Console Figma 文件](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console)。在 Figma 的版本历史中打开 `Traffic Console · Engineering baseline · 2026-12-29`，可查看与本目录对应的整理后版本。

| Figma 页面 | 区域 | 内容 |
| --- | --- | --- |
| `Traffic Console` | `01 · Screens · Run lifecycle prototype` | `Screen / Live`、`Screen / Paused`、`Screen / Stopped` 和 `Live run controls` 原型流 |
| `Traffic Console` | `03 · Components` | 本地组件和可编辑文本属性 |
| `Traffic Console` | `99 · Archive · Original controls` | 按状态保留的组件化前控件 |
| `Page 1` | `99 · Archive` | 原默认矩形，位于 `Original / Canvas placeholder` |

## 检查与导出

1. 在 Figma 打开 `Traffic Console` 页面。从 `Screen / Live` 启动 `Live run controls`，按[状态路径](docs/design-decisions.md#状态路径)检查五条跳转。
2. 选中单个画框，在 Design 面板的 Export 中选择 PNG、1×，按状态写入截图目录。三个状态的审查基准均为 1440 × 1080。组件区也可通过相同步骤导出。
3. 对照 [变量导出](design-tokens/tokens.json) 检查 Figma 本地变量集合 `Traffic Console` 的 `Dark` 模式。变量颜色保留 Figma 返回的 RGBA 通道值，FLOAT 值按作用域用于字号、间距或圆角。

Git 基线覆盖本目录内的说明、[变更记录](docs/change-log.md)、本地变量和审查截图。[Live](exports/screenshots/live.png) · [Paused](exports/screenshots/paused.png) · [Stopped](exports/screenshots/stopped.png) · [组件](exports/screenshots/components.png)
