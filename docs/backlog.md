# 任务台账（backlog）

## 0. 这份文件是什么

计划与状态分离：**计划**在 `docs/Train0-Plan-6x1.md` 与 `control-center/docs/plan-control-plane-impl.md`，
**状态**在 `docs/STATUS.md`，本文件是二者之间的台账——只记录“某个计划项今天走到哪了、证据在哪”。

- 任务 ID 沿用计划编号（`T0.1–T4.2`、`E1–E10`、`S1-x`、`S2-x`），不另造一套。
- 状态只允许五种：`已完成`（必须带证据）、`进行中`、`未开始`、`阻塞`、`待核实`。
- 本台账**不代替 Issue**；GitHub Issues 启用后按 `.github/ISSUE_TEMPLATE/` 建条目，并在此回链 issue 号。
- 已完成任务统一归档在 `docs/backlog-archive.md`（2026-12-01 起）；本文件只保留未完成候选。
- 事实核对时间：2026-11-18 文档基线；2026-12-01 补“批量发包 → 数据库查包记录”链路核对（证据行内标注）。

## 1. 已完成（已归档）

已完成任务连同证据列归档在 `docs/backlog-archive.md`，本表不再保留已完成行。
新完成任务先补“证据”列，再移入归档文件（见 §4）。

## 2. W3 候选（8–12 条，未经 Planning 不承诺）

| ID | 来源文件:行 | 一句话内容 | 状态 | 证据 | 备注 |
|---|---|---|---|---|---|
| E6 | `docs/Train0-Plan-6x1.md:57`；`probe/README.md:541` | eBPF 规则数组匹配、优先级、默认策略 | 未开始 | `action` 恒 `pass`、`rule_id=0` | 规则形状已冻结，只差执行 |
| S1-3 | `docs/Train0-Plan-6x1.md:429` | 登录/会话/JWT、RBAC3、SoD | 未开始 | `control-center/README.md:120` | W2 计划项，已滑到 W3；report 查询出口不在这里，见 S2-6/S2-7 行 |
| E1/E3/E5 | `control-center/README.md:133`；`docs/Train0-Plan-6x1.md:36` | 6 个负向用例自动化 | 未开始 | 仅有 `/api/machines` 一条形状断言 | 依赖 S1-3 |
| T4.2 复跑 | `control-center/docs/plan-control-plane-impl.md:340` | 对已归档的 T4.1–T4.2 做实机复跑并记录 P95 | 待核实 | `control-center/scripts/smoke.sh:96-106`；`control-center/app/src/test/java/dev/train0/cc/control/PollingLatencyTest.java:96-99` | 原 T4.1–T4.2 行已归档；需要 compose 环境，数值回填 `docs/STATUS.md` §3/§6 |
| E8（样本上报缺口） | `docs/Control-Agent-API-v1.md:932`；`agent/proto/control.proto:254,272-279`；`docs/Train0-Plan-6x1.md:241-249` | `ReportSink` 填 `WindowReport.samples`，把逐包样本经 `ReportWindows` 上报，使 `control.report_sample` 有真实数据 | 进行中（E8-1 已完成，E8-2…E8-6 未开始） | E8-1（分支 `feat/e8-1-sample-reporting`，提交 `e92c4c1`，未合并）：`probe/src/sink.rs:160-232` 新增 `ReportSample`/`SampleSink`（另 `format_five_tuple`、`NullSampleSink`、`TeeAggSink`）；`probe/src/pipeline.rs:479` 窗口关闭点先写样本再写聚合，`key_hash` 与控制面同源（`probe/src/keyhash.rs`）；`agent/src/report.rs:94-220` `ReportSink` 实现 `SampleSink`，`SampleStash` 按窗合入样本、丢弃不在本窗聚合集合的 key；`agent/src/bin/probe-agent.rs:386-407` `--csv-dir` 下 `TeeAggSink` 同时写 CSV 与上报窗；门禁：`cargo xtask test --layer all` 248 passed、fmt（nightly）、`clippy … -D warnings` 全绿；控制面 intake 已就绪：`control-center/app/src/main/java/dev/train0/cc/control/AgentControlService.java:302-306`、`control-center/app/src/main/java/dev/train0/cc/control/repo/ReportRepository.java:102-112`、`control-center/app/src/test/java/dev/train0/cc/control/ReportIdempotencyTest.java:82` 已断言 insert | 剩余 E8-2…E8-6（每窗 1000 样本上限与 block 优先截断、`truncated`/`sample_dropped` 语义、spool/墓碑、错误矩阵、控制面样本测试 + E10 脚本、文档收尾）见 `docs/design/E8-sample-reporting-plan.md`（§8 切片 E8-2…E8-6）；当前 `truncated` 仍恒 `false`（`agent/src/report.rs:176`），`pop_batch` 单窗超 4 MiB 仍整窗丢弃；验收：Rust 单测构造样本 → `WindowReport.samples` 非空（E8-1 已达成）；E10 真机链路后 `select count(*) from control.report_sample` > 0，且 `key_hash/ts_offset_ns` 与 `control.report` 行对上 |
| E10 | `docs/Train0-Plan-6x1.md:61`；`control-center/README.md:172-187` | 环境与设计：特权 agent 容器、veth、造流、四镜像 CI（build + compose up + smoke），达到“一键起环境” | 已完成实现并合并（#14 `158a267`，25 文件；#15 `00a46bf` 修 CI 基础镜像）；CI：L2 已在 main 绿（run 46682229662）、L3 尚未触发（S2 待首次 nightly/dispatch）；证据见 `verification/REPORT-e10.md`、`docs/design/E10-review.md` | `docs/design/E10-implementation-plan.md`（计划书 W0–W7）、`docs/design/E10-review.md`（4 份设计 A–D 结论 + S1–S5 判定表 + 偏差记录）、`docs/adr/0012-environment-orchestration.md`、`docs/adr/0013-privileged-agent-container.md`、`docs/adr/0014-datapath-and-traffic.md`、`docs/adr/0015-ci-tiering.md`、`.github/workflows/e10.yml`（L2 阻断 / L3 非阻断）；验证入口 `control-center/scripts/env-up.sh`、`env-check.sh`、`env-down.sh`、`e10-check.sh`；历史证据 `docs/design/E10-environment-and-harness.md`（v0.2 设计）、`control-center/README.md:172-187`（原“未落地”表述已同步） | E8 样本上报的真机验证依赖本项（E8-1 合并为 W0 前置）；S1 决定 B 可行性、S2 决定 L3 形态（ADR-0015 降级口径）；用例 E10-1…E10-4 见 `verification/TEST-PLAN.md` |
| — | `probe/README.md:518` | fail-open 决策：接受并写明，还是排期改 fail-closed | 阻塞 | 数据面恒 `XDP_PASS` | 需 PO + 安全一起拍 |
| — | 仓库根（0 tag） | 首个 tag（CHANGELOG 已补） | 未开始 | `CHANGELOG.md` 已建；`git tag` 仍为空 | 建议 M4 验收后从 `v0.2-w2` 起，按 `docs/PROCESS.md` §5 |
| — | `.github/`（仅 3 个 workflow） | CODEOWNERS、main 分支保护 | 未开始 | PR/ISSUE 模板已补（本分支）；无 CODEOWNERS、无保护规则 | 按 `docs/runbooks/repo-hardening.md` 执行 |
| S2-6/S2-7 | `docs/Train0-Plan-6x1.md:548-549`；`control-center/README.md:125-146`；`docs/adr/0005-report-tables-and-key-hash.md:41-42` | report 三表查询出口：S2-6 控制面 ingest+查询（机器/组/时间窗/TopN），S2-7 Web 流量页（样本详情）；先只读脚本/视图，再 API/面板 | 未开始 | 现状只有 `/api/health`、`/api/machines`；无 report 查询 API/页面，只能 `control-center/scripts/psql.sh control` 手工查；`control-center/scripts/db-verify.sql` 只断言结构 | 待决：查询用 mgmt 还是 control 角色（两库物理隔离，`control.report` 与 `mgmt.machine` 跨库展示需应用层拼装或视图）、分页/保留策略、Web 只读范围；设计先出文档（字段口径：`packets`、`first/last_seen_offset_ns`、`sample_dropped`、`degraded`），API/Web 契约随 S2-6/S2-7 再落 |

## 3. 待拍板（D2–D10）

来源：`control-center/docs/plan-control-plane-impl.md` §11（`:364-378`）。不拍板即按“当前默认”执行。

| # | 问题 | 当前默认 | 若不定会影响什么 | 建议拍板时间 |
|---|---|---|---|---|
| D2 | `control.agent.group_id` 谁写 | 准入/签发证书时写入，控制面不读 mgmt 库 | Register 无组可回、GetConfig 只能空；越权读 mgmt 破坏两库分离 | W3 Planning 前（11-23） |
| D3 | Train 0 的发布入口 | 只留 `ConfigPublisher` + 测试 fixture，HTTP 发布 API 归 S1-3 | 要么现在开未鉴权发布接口（安全洞），要么 G1 无法按计划口径测 | W3 Planning 前 |
| D4 | report 拆三表、`key_hash` bytea(32) | 已按设计落地（`control-006…010`） | 退回 `payload jsonb` 将无法按 key 去重/游标查询 | W3 回顾确认即可 |
| D5 | `pending` agent 能否拉配置 | 可 Register/Heartbeat/GetCursor/ReportWindows；GetConfig 恒 `up_to_date` | “pending 拿到配置却不许执行”的中间态会让验收剧本对不上 | W3 Planning 前 |
| D6 | `machine_id` 冲突 | 保留 `agent.machine_conflict`，要求显式 `PROBE_AGENT_MACHINE_ID` | 静默覆盖会让 agent 在两台机间跳，游标错乱 | E8 接线前 |
| D7 | CI 是否跑真 PG 集成测试 | Train 0 不跑，用 `CC_IT_PG` 跳过 | DoD “CI 覆盖 integration”留缺口，需追加 0.5 人日 | M4 验收前 |
| D8 | 测试证书从哪来 | `scripts/dev-certs.sh`（容器内 openssl） | 不生成则 `MutualTlsTest` 永远 skip，mTLS 无门 | 已按默认执行，确认即可 |
| D9 | `Watch` 的错误码 | `UNIMPLEMENTED`，不给 `x-retry-after-ms` | 返回 `UNAVAILABLE` 会让 agent 重试风暴 | 已按默认执行，确认即可 |
| D10 | `proto-check.sh` 在宿主怎么跑 | 统一在容器/Git Bash 里跑 | 只写 `bash` 会在无 Git Bash 的机器上直接失败 | 已按默认执行，确认即可 |

契约 `docs/Control-Agent-API-v1.md` §15 的 Q1–Q7 已定案（`:919-929`），其中 Q1 写“本 md 留外层 `docs/`”已随迁移过时，按 `docs/STATUS.md` §1 的裁决处理。

## 4. 维护规则

- 任务完成时：先在“证据”列补提交/PR/文件行，再移入 `docs/backlog-archive.md`；本文件 §1 只留归档指针。
- 合并重复任务时保留计划 ID（如 `E8`、`S2-6/S2-7`），删掉重复行，并在“备注”回链被并入的来源；不新造 ID。
- 每周 Planning 后把第 2 节重排；未进入 Sprint 的候选不得写成承诺。
- 发现计划本身写错，改计划文档并在“来源文件:行”回链，不改本表结论。
