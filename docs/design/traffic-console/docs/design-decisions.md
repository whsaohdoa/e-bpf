# 设计决策

## 状态路径

原型入口 `Live run controls` 从 `Screen / Live` 启动。三个状态画框同处一个区，便于并排审查。

| 当前状态 | 操作 | 目标状态 |
| --- | --- | --- |
| Live | Pause | Paused |
| Live | Stop | Stopped |
| Paused | Resume | Live |
| Paused | Stop | Stopped |
| Stopped | Start run | Live |

Live 和 Paused 保留当前运行以及发送进度，表单的 Start run 不可用。Paused 提供 Resume 和 Stop，并以 `PAUSED` 标识采样窗口。Stopped 保留最终读数，并允许启动新运行。原型用相同画框回环演示，运行数据契约见 [E11 实验控制台设计](../../E11-experiment-console.md)。

## 进度和吞吐

- 运行进度使用当前运行的计划包数作为分母。画面示例为已发送 138,612 包，计划 144,000 包，完成 96.3%。本地接收量作为独立指标展示。
- 草稿预估由实验表单中的目标速率与活动时长计算。示例为 4,800 pps × 30 s = 144,000 包。界面单独标为 `DRAFT ESTIMATE`，与当前运行计划分别显示。
- 吞吐以 pps（包/秒）计。目标线为 4,800 pps，测量柱展示最近 30 秒的观测值，图例另列 30 秒均值 4,531 pps。Paused 和 Stopped 分别把同一示例窗口标为 `PAUSED` 和 `FINAL`。
- 控件组件根据重复的视觉职责抽取。Stop 的导航留在各画框的实例上。连接状态、目标速率卡、文本输入和吞吐图例共享本地组件。输入值和指标卡文字可通过组件属性覆盖。
