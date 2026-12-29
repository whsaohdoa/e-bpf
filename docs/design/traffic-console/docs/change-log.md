# 变更记录

## 多协议配置与结果查看原型

- 为 Overview 的草稿摘要加上 `Edit configuration`，并串联配置、添加 Profile 和预览。
- 新增 DNS 与 UDP 配置示例、字段错误、协议错误响应及离线异常样本校验。用独立提示展示预期拒绝和预览成功。
- 连通 `Recent runs` 与 `Run detail`。把是否收到、校验结果及是否符合预期分列展示。
- 通过 Figma MCP 核对三条新路径及既有运行控制连线。入口和预期结果见[原型验收](../README.md#原型验收)。

## 2026-12-29 · Figma 工程基线

文件从 `Untitled` 更名为 `Traffic Console`，保留在团队项目 `Team folder`。版本可在正式文件的版本历史中定位。[Traffic Console Figma 文件](https://www.figma.com/design/5Bv9P6vn0N3KGbAoCPhk1w/Traffic-Console)

| Figma 命名版本 | 记录范围 |
| --- | --- |
| `Traffic Console · Before engineering cleanup · 2026-12-29` | 整理前恢复点 |
| `Traffic Console · Engineering baseline · 2026-12-29` | 整理后工程基线 |

- 将三个状态保留在同一页面，按 Live、Paused、Stopped 横向排列，相邻画框间距 104 px。保留原型入口，统一运行控制图层名称。
- 建立 `Button / Stop`、`Status / Connection`、`Metric card / Target rate`、`Form input / Text`、`Throughput / Legend` 五个本地组件，共 29 个画面实例。按来源状态归档原控件，并在 `Page 1` 保留原矩形。
- 绑定 14 个本地变量，覆盖颜色、字号、间距和圆角。导出包含本次读取到的完整本地集合和唯一模式 `Dark`。字体家族和字重仍使用 Figma 图层属性。
- 复核原型起点、五条点击反应和全部目标解析。验证方式为读取 Figma 原型连线。逐条演示点击待验。
- 对照整理前后各三张 1× PNG。三对状态截图尺寸均为 1440 × 1080，文件逐字节一致。另导出组件区用于审查。
