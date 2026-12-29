# Traffic Console 设计与原型

Traffic Console 是本地流量实验的操作台。画面覆盖实验配置、运行控制、包数进度、吞吐和运行历史。现有实现的契约和验收入口见 [E11 实验控制台设计](../E11-experiment-console.md)。

设计源为团队项目 `Team folder` 中的 [Traffic Console Figma 文件](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console)。在 Figma 的版本历史中打开 `Traffic Console · Engineering baseline · 2026-12-29`，可查看组件、变量和审查截图对应的基线。

| Figma 页面 | 区域 | 内容 |
| --- | --- | --- |
| `Traffic Console` | `01 · Screens · Run lifecycle prototype` | `Screen / Live`、`Screen / Paused`、`Screen / Stopped` 和 `Live run controls` 原型流 |
| `Traffic Console` | `02 · Screens · Experiment configuration and preview` | 配置表单、协议与模板切换、多协议预览、离线样本校验 |
| `Traffic Console` | `03 · Components` | 本地组件和可编辑文本属性 |
| `Traffic Console` | `04 · Screens · Runs and evidence` | `Recent runs` 与按协议和 Profile 展示的 `Run detail` |
| `Traffic Console` | `99 · Archive · Original controls` | 按状态保留的组件化前控件 |
| `Page 1` | `99 · Archive` | 原默认矩形，位于 `Original / Canvas placeholder` |

## 原型验收

画板采用 1440 × 1080，界面文案为英文。以下路径已通过 Figma MCP 校验原型连线及目标画板。

| 入口与路径 | 可检查的结果 |
| --- | --- |
| [Overview](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=5-3) → `Edit configuration` → `Add profile` → `Preview` | DNS 和 UDP 各自显示模板、流量占比和预计报文数。默认示例按 60% / 40% 分配 144,000 个报文。 |
| [New experiment](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=29-188) → `Message template` → `Offline invalid sample` → `Validate offline` → `Back to configuration` | 截断 DNS 头的预期和实际结果均为 `Rejected`，`Expectation met` 显示为 `Yes`。 |
| [Runs & evidence](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console?node-id=29-1609) → `Recent runs` → `run-2026-12-28-07` | `Run detail` 按协议和 Profile 展示 `Received`、`Validation result` 和 `Expectation met`。 |

`Protocol error response` 用 DNS NXDOMAIN 演示协议定义的错误响应，保留查询名、记录类型与目的端口。目的端口越界时显示 `1 field error` 与字段提示。运行预览成功时显示 `Preview passed`。原有运行控件的 Live、Paused、Stopped 跳转也已复核。

## 检查与导出

1. 在 Figma 打开 `Traffic Console` 页面。从 `Screen / Live` 启动 `Live run controls`，按[状态路径](docs/design-decisions.md#状态路径)检查五条跳转。
2. 选中单个画框，在 Design 面板的 Export 中选择 PNG、1×，按状态写入截图目录。三个状态的审查基准均为 1440 × 1080。组件区也可通过相同步骤导出。
3. 对照 [变量导出](design-tokens/tokens.json) 检查 Figma 本地变量集合 `Traffic Console` 的 `Dark` 模式。变量颜色保留 Figma 返回的 RGBA 通道值，FLOAT 值按作用域用于字号、间距或圆角。

Git 保存[变更记录](docs/change-log.md)、基线变量与基线审查截图。当前可点击原型在 Figma 文件中。[Live](exports/screenshots/live.png) · [Paused](exports/screenshots/paused.png) · [Stopped](exports/screenshots/stopped.png) · [组件](exports/screenshots/components.png)
