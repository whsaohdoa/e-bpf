# 文档入口（docs/）

`probe/docs/` 是本仓库**唯一**的文档入口。外层工作区 `D:\repos\rust\eBPF\docs\` 已于 2026-11-18 删除，
外层 `verification/` 同批清理，记录见 `docs/runbooks/outer-workspace-cleanup.md` §9。新文档一律写进仓库，不再写到外层工作区。

## 1. 权威矩阵

每份文档只有一个职责；同一事实只允许有一个权威来源，其余位置只能引用或摘要。

| 文档 | 覆盖范围 | 唯一职责 | 更新触发 | 不得做的事 |
|---|---|---|---|---|
| `docs/STATUS.md` | 当前进度、阻塞、最近门禁 | 进度的唯一权威 | 实质状态变化时，按 ADR-0019 | 不写计划、不复制命令、不写设计理由 |
| `docs/backlog.md` | 任务台账、W3 候选、待拍板 | 计划与状态之间的台账 | 每周 Planning；状态变化当天 | 不代替 Issue、不改计划正文 |
| `docs/backlog-archive.md` | 已完成任务及其证据 | 已完成任务的留档快照 | 归档任务时追加 | 不回填状态修正、不代替 `docs/backlog.md` §2 |
| `docs/PROCESS.md` | 分支、评审、合并、发布纪律 | 协作流程的唯一来源 | 流程变更、回顾产出 | 不写状态、不写构建命令 |
| `docs/adr/` | 架构决策记录 | 决策的不可变记录 | 每出现一个新决策 | 不改旧 ADR；只能新增并用 supersede 关联 |
| `docs/design/` | 评审前的设计草案与评审记录（如 E10 环境与真机链路） | 设计评审对象与结论的留档 | 新增设计草案、完成评审 | 不写状态、不写命令细节、不替代 ADR（评审通过后转 ADR 并回链） |
| `docs/Train0-Plan-6x1.md` | 六周计划、G1–G5、验收剧本、DoD | 计划与验收口径 | PO 批准的范围/日期变更 | 不写状态、不回填复选框、不贴提交号 |
| `docs/Control-Agent-API-v2.md` | agent ↔ 控制面线协议、配置文档、错误码 | 契约的唯一来源 | proto 字段/语义变更 | 不与 `agent/proto/control.proto` 双向漂移 |
| `CONTRIBUTING.md` | 构建、容器、测试分层、门禁、e2e | 命令的唯一来源 | 命令、门禁、环境变更 | 不写架构与状态 |
| [AGENTS.md](../AGENTS.md) | 通用约束与文档索引（§1–§7）、Codex 运行时约定（§8） | agent/新人的入口与红线 | 约束变化 | 不复制命令细节、不写 git 事实 |
| [界面风格基准](design/ui-style-guide.md) | 仓库内所有页面 | 共用视觉规范、组件样式与 Figma 参考 | 共用风格变化 | 各页面功能契约留在对应设计文档 |
| `README.md` | 外部用法、架构、ABI/map/CSV、产品级限制 | 产品面的唯一来源 | 行为、ABI、CSV 变更 | 不写内部计划与进度 |
| `control-center/README.md` | 控制面边界、部署、数据库、已有/还没有 | 控制面现状的权威（“不假装完成”） | 控制面行为变化 | 不写 Rust 侧状态、不写计划排期 |
| `control-center/docs/plan-control-plane-impl.md` | M0–M4 切片、T0.1–T4.2、勘误 | 控制面实施计划与验收门 | 任务口径、门禁命令变更 | 不加状态列、不写当前里程碑 |
| `verification/TEST-PLAN.md` | 测试分层、用例编号 U/C/P/E/S、覆盖率门 | 用例编号的唯一来源 | 用例增删、分层调整 | 不再写进度（进度归 STATUS） |
| `verification/REPORT-*.md` | 各切片的验收证据、分层门禁记录、已知限制 | 验收证据的唯一来源 | 某切片验收完成、补跑或证据变化 | 不写状态与计划（状态归 STATUS、计划归 design/Train0） |
| `docs/runbooks/` | 环境清理、迁移、排障的操作手顺 | 可重复执行的操作步骤 | 环境或步骤变化 | 不写设计理由与决策过程 |

### E6-a 数据面规则执行

[设计 v0.4](design/E6-rule-execution-plan.md) · [验收矩阵、性能实测与契约复算](../verification/REPORT-e6.md)

### E11 开发期造流器与只读观测台

- [设计草案](design/traffic-generator-plan.md) 说明使用场景、功能边界和设计取舍。
- [实现计划](design/E11-implementation-plan.md) 列出工作项、依赖顺序和验收条件。
- [验收报告](../verification/REPORT-e11.md) 记录 W1–W8 实现状态、GT-07/08/11/12 结果、veth 实测数据与 W7 真机未验证项。
- [实验控制台设计](design/E11-experiment-console.md) 提议在本机图形界面中编排隔离实验、控制运行并复核证据。

## 2. 我该改哪份文档

| 改什么 | 改哪里 | 必须同时做 |
|---|---|---|
| ABI / map 布局 / `SampleEvent` | `README.md` 的 ABI 表 | 布局单测 + 兼容政策 |
| CSV 列序或列数 | `README.md` + `verification/TEST-PLAN.md` | L1 `tests/csv_schema.rs`、L2 `pipeline.rs` 断言 |
| 里程碑/任务状态 | `docs/STATUS.md` | 同步 `docs/backlog.md` 的状态与证据列 |
| 计划、范围、排期 | `docs/Train0-Plan-6x1.md`、`control-center/docs/plan-control-plane-impl.md` | 在 `docs/backlog.md` 登记来源行 |
| 协作纪律（分支/评审/合并） | `docs/PROCESS.md` | `CONTRIBUTING.md` 如有命令变化一并改 |
| 架构决策 | 新增 `docs/adr/NNNN-*.md` | 在 `docs/STATUS.md` 或 backlog 回链 |
| 控制面契约 | `docs/Control-Agent-API-v2.md` | `agent/proto/control.proto` 同源校验 |

## 3. 近期漂移修正（2026-11-18 文档基线）

以下过时表述已在本分支改正，留档供 review 核对；新增漂移请追加到本表并同步 `docs/STATUS.md` §1。

| 位置 | 原表述 | 现口径 | 状态 |
|---|---|---|---|
| `README.md:8,10` | “业务接口未实现”“还没有 gRPC 服务端” | 六方法已实现、仅 `Watch` 为 `UNIMPLEMENTED`（该行是 2026-11-18 基线，E8 状态见下方 E8-6 行） | 已修 |
| `README.md:8` | “Spring Boot 3.5” | `control-center/app/pom.xml:10`：4.1.2 | 已修 |
| `README.md:509` | “七个方法都没写” | 六个已实现；仅 `Watch` 为 `UNIMPLEMENTED` | 已修 |
| `README.md:543-545` | 写控制面还没有 gRPC 服务端 | 两端各自已实现，缺的是 E8 端到端接线 | 已修 |
| `docs/Control-Agent-API-v1.md:891` | “两个环境今天都没有进程监听 9090” | `control` 角色已在 9090 提供 `AgentControl`（mTLS） | 已修 |
| `README.md:10,418` | “控制面通道未打通”“控制面通信（Train 0，E8 的前半）” | 已端到端打通；E8 已完成，标题改回「控制面通信（Train 0）」 | 已修（E8-6） |
| `README.md:589,604,611-614` | “window_id 来自 CLOCK_MONOTONIC、重启回零”“给了 `--csv-dir` 窗口不再上报”“E10 未落地、真机上报未打通” | 高 24 位 boot epoch（ADR-0016）；CSV 与上报可同时启用；E10 已合并、E8-5 本地 k3d 实跑 `report_sample=33` | 已修（E8-6） |
| `docs/STATUS.md:9,18,29,30` | 引用 `probe/README.md:541-546` 等旧行号与“E8-2…E8-6 未开始” | 改为按「已知限制」章节引用；E8 标已完成（链设计 §9 + `verification/REPORT-e8.md`） | 已修（E8-6） |
| `docs/Train0-Plan-6x1.md` §2.5 | `POST /agent/v1/reports`；“游标只存内存、重启续传不在 Train 0 验收范围” | gRPC `ReportWindows`；spool + `epoch.json` 重启续传已进 E8 并验证 | 已修（E8-6） |
| `docs/design/E8-sample-reporting-plan.md` §9/§10 | “E8-2 提交 `868a3d8`”“E8-4/E8-5/E8-6 未开始” | 按 PR #13/#18/#19/#20 与 main commit 重建；D7 保留策略标“未实现” | 已修（E8-6） |
| `control-center/README.md:179-196` | “L3 尚未运行”“k3d 真机链路报告态、真机上报未打通” | PR #17 dispatch 首次实跑 PASS；E8-5 六步断言与 `truncated=PASS\|SKIP` | 已修（E8-6） |
| `docs/STATUS.md:36-51` §6、`docs/backlog.md:28` | 门禁表停在 2026-12-02；E10 行“L3 尚未触发” | 补 2026-12-09 核对：`e10.yml`（现名 `chain.yml`）main push/dispatch 均 success，L3 PASS 含 `truncated=PASS` | 已修（E8-6） |
| `verification/REPORT-e8.md:112,121`、`control-center/README.md:177-180` | “CI 的 L3 在 E8-5 后尚未再跑”“nightly 档 L3 尚未重跑” | CI L3 run 48106659294 PASS 已覆盖样本上报；剩余缺口改为真机重启 epoch | 已修（E8-6） |
| `docs/design/E8-sample-reporting-plan.md` §11 | “CI nightly 未重跑” | CI L3 已实跑 PASS；缺口改为真机重启 epoch | 已修（E8-6） |
| `docs/STATUS.md:20`、`docs/backlog.md:27` | “E8-6 文档收尾＝本 PR”（PR 未开） | 改“本分支（未合入，PR 待开）” | 已修（E8-6） |

## 4. 口径与所有权

- `docs/PROCESS.md`、`docs/adr/`、`docs/runbooks/` 由并行任务创建，本文件只约定其职责与路径。
- 状态冲突一律按 `docs/STATUS.md` §1 的口径仲裁裁决；本文件不重复裁决内容。
