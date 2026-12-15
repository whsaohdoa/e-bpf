# 任务台账（backlog）

## 0. 这份文件是什么

计划与状态分离：**计划**在 `docs/Train0-Plan-6x1.md` 与 `control-center/docs/plan-control-plane-impl.md`，
**状态**在 `docs/STATUS.md`，本文件是二者之间的台账——只记录“某个计划项今天走到哪了、证据在哪”。

- 任务 ID 沿用计划编号（`T0.1–T4.2`、`E1–E11`、`S1-x`、`S2-x`），不另造一套。
- 状态只允许五种：`已完成`（必须带证据）、`进行中`、`未开始`、`阻塞`、`待核实`。
- 本台账**不代替 Issue**；GitHub Issues 启用后按 `.github/ISSUE_TEMPLATE/` 建条目，并在此回链 issue 号。
- 已完成任务统一归档在 `docs/backlog-archive.md`（2026-12-01 起）；本文件只保留未完成候选。
- 事实核对时间：2026-11-18 文档基线；2026-12-01 补“批量发包 → 数据库查包记录”链路核对（证据行内标注）；2026-12-09 补 E8 样本上报闭环核对（E8 行，并新增 E8-D7 保留策略行）；2026-12-11 补 #26/#27/#29/#30 合并、main 分支保护与 CODEOWNERS 缺口核对，并建 P0-B（#31）/ P0-C（#32）issue。

## 1. 已完成（已归档）

已完成任务连同证据列归档在 `docs/backlog-archive.md`，本表不再保留已完成行。
新完成任务先补“证据”列，再移入归档文件（见 §4）。

## 2. W3 候选（8–12 条，未经 Planning 不承诺）

| ID | 来源文件:行 | 一句话内容 | 状态 | 证据 | 备注 |
|---|---|---|---|---|---|
| E11 | [设计草案](design/traffic-generator-plan.md) §10、[实现计划](design/E11-implementation-plan.md) §2 | 开发期造流器与 CSV 对账 | 进行中（W1–W6 已实现；W7 真机性能未验证） | [ADR-0018](adr/0018-dev-traffic-tool.md)、[GT-01…12](../verification/TEST-PLAN.md)、[REPORT-e11](../verification/REPORT-e11.md)：W1–W3 已合并（#54–#64），W4 #66，W5 #67，W6 #68，W7/W8 #W8PR；veth 实测 200k pps×60 s 与三方对账见报告；物理 NIC 200k pps×60 s 未验证 | 不改变链路门禁包源；W7 真机验收待 PO 决定（Q11）并预约真机窗口；四线程线性度 ≥3× 因 veth 单队列 + probe 饱和未证明 |
| E6 | `docs/Train0-Plan-6x1.md:57`；`probe/README.md` 已知限制 E6 行 | eBPF 规则数组匹配、优先级、默认策略 | 进行中（E6-a 已完成，PR2） | E6-a PR2：内核按 `config_generation` 选 `RULES[2]` 双缓冲表执行规则，命中 `BLOCK` 即 `XDP_DROP` 但仍聚合/采样（聚合 CSV 落 `action=block, rule_id=1-based`），`generation=0` 与旧行为逐字节一致；agent 真实下发并 ack `rules_execution=true`；证据 L1 `agent/tests/rules.rs`（C-RULE-01..04）、L2 规则行、L3 `E-08`（`probe/tests/e2e.rs` `case_e08_rule_block`）、`verification/TEST-PLAN.md` §5.2–5.4 | P0-B，issue #31，拆 3 个 PR：PR1 ABI 冻结 #38 已合并、PR2 执行（本 PR，E6-a）、余 E6-b（`default_action`）/E6-c（端口规则对非首分片/ICMP）/E-09（热更新） |
| S1-3 | `docs/Train0-Plan-6x1.md:429` | 登录/会话/JWT、RBAC3、SoD | 未开始 | `control-center/README.md:120` | W2 计划项，已滑到 W3；report 查询出口不在这里，见 S2-6/S2-7 行 |
| E1/E3/E5 | `control-center/README.md:133`；`docs/Train0-Plan-6x1.md:36` | 6 个负向用例自动化 | 未开始 | 仅有 `/api/machines` 一条形状断言 | 依赖 S1-3 |
| T4.2 复跑 | `control-center/docs/plan-control-plane-impl.md:340` | 对已归档的 T4.1–T4.2 做实机复跑并记录 P95 | 待核实 | `control-center/scripts/smoke.sh:96-106`；`control-center/app/src/test/java/dev/train0/cc/control/PollingLatencyTest.java:96-99` | 原 T4.1–T4.2 行已归档；需要 compose 环境，数值回填 `docs/STATUS.md` §3/§6 |
| E8（样本上报） | `docs/Control-Agent-API-v1.md:932`；`agent/proto/control.proto:254,272-279`；`docs/Train0-Plan-6x1.md` §2.5 | `ReportSink` 填 `WindowReport.samples`，把逐包样本经 `ReportWindows` 上报，使 `control.report_sample` 有真实数据 | 已完成 | 切片：#13 `f7d151c`（窗口组装/ReportWindows）、#18 `dd746f9`（样本/上限/排序 + 磁盘 spool）、#19 `19fc198`（boot epoch、`classify` 错误矩阵、对账、关闭顺序）、#20 `74394a4`（控制面溢出安全保留 + `ReportSamplesTest` + chain-check truncated）、E8-6 文档收尾 #21（2026-12-08 已合并）；真机：本地 k3d `PASS report_window=8 report=433 report_sample=33 truncated=PASS`、CI L3（main 48106659294）`PASS report_window=5 report=423 report_sample=23 truncated=PASS`，`report_sample` 与 `report` 字段级对账均 0 不一致；真 PG 集成 13 run / 0 fail（无库 `mvn test` 59 run / 0 fail / 36 skipped 均为 PG IT）；证据 `verification/REPORT-e8.md`、设计 `docs/design/E8-sample-reporting-plan.md` §9 | 实现位于 `agent/src/report.rs`、`agent/src/spool.rs`、`agent/src/epoch.rs`；样本默认开（`--report-samples on`）；D7 样本保留/清理策略未实现（设计 §10），独立排期 |
| E8-D7 | `docs/design/E8-sample-reporting-plan.md:298`（§10 D7，口径见 §10.1） | `report_sample` 保留/清理：按天 TTL 或分区 drop partition + 容量监控 + D8 放行 checklist | 未开始 | 无 TTL/清理/分区；估算 8.64M 样本/天/agent ≈1.3 GB/天（设计 §4.1/§10.1） | 独立任务，不属 E8 已交付范围；D8（生产默认开样本）的前置；待 PO 拍板后建 issue |
| E10 | `docs/Train0-Plan-6x1.md:61`；`control-center/README.md:172-187` | 环境与设计：特权 agent 容器、veth、造流、四镜像 CI（build + compose up + smoke），达到“一键起环境” | 已完成实现并合并（#14 `158a267`，25 文件；#15 `00a46bf` 修 CI 基础镜像）；CI（2026-12-09 核对）：L2 已在 main 绿（push 48100785371、dispatch 48106659294）；L3 已在 main 实跑 PASS（48106659294，`report_window=5 report=423 report_sample=23 truncated=PASS`；PR #20 档 48099643522 亦 success）；证据见 `verification/REPORT-e10.md`、`docs/design/E10-review.md` | `docs/design/E10-implementation-plan.md`（计划书 W0–W7）、`docs/design/E10-review.md`（4 份设计 A–D 结论 + S1–S5 判定表 + 偏差记录）、`docs/adr/0012-environment-orchestration.md`、`docs/adr/0013-privileged-agent-container.md`、`docs/adr/0014-datapath-and-traffic.md`、`docs/adr/0015-ci-tiering.md`、`.github/workflows/chain.yml`（L2 阻断 / L3 非阻断）；验证入口 `control-center/scripts/env-up.sh`、`env-check.sh`、`env-down.sh`、`chain-check.sh`；历史证据 `docs/design/E10-environment-and-harness.md`（v0.2 设计）、`control-center/README.md:172-187`（原“未落地”表述已同步） | E8 样本上报的真机验证依赖本项（E8-1 合并为 W0 前置）；S1 决定 B 可行性、S2 决定 L3 形态（ADR-0015 降级口径）；用例 E10-1…E10-4 见 `verification/TEST-PLAN.md`；收尾两项见 issue #32（P0-C） |
| E10-收尾 | `docs/STATUS.md:24` | E10 余项：`env-up --profile dev` 实跑 + 真机重启 boot epoch 验收 | 未开始 | 无实跑记录（`verification/REPORT-e10.md`:16,45,253）；`docs/STATUS.md` §3 已列 | P0-C，issue #32；不属管理面 |
| — | `probe/README.md:518` | fail-open 决策：接受并写明，还是排期改 fail-closed | 阻塞 | 默认 `XDP_PASS`，仅命中 BLOCK 时 `XDP_DROP` | 需 PO + 安全一起拍 |
| — | 仓库根（0 tag） | 首个 tag（CHANGELOG 已补） | 未开始 | `CHANGELOG.md` 已建；`git tag` 仍为空（2026-12-11 核对） | 按 `docs/PROCESS.md` §5，等下一次 demo 把 `Unreleased` 落成 `v0.2-w2` 并打同名 tag；当前不切 tag |
| — | `.github/`（5 个 workflow） | CODEOWNERS、main 分支保护 | 分支保护已完成（2026-12-11）；CODEOWNERS 未开始 | main：required `gate`、`enforce_admins=true`、0 approve、禁强推/删除（`docs/runbooks/repo-hardening.md` §9 执行记录）；CODEOWNERS 仍无（单人维护，见同文 §6） | `repo-hardening.md` §6 给出启用方式；模板已补 |
| S2-6/S2-7 | `docs/Train0-Plan-6x1.md:548-549`；`control-center/README.md:125-146`；`docs/adr/0005-report-tables-and-key-hash.md:41-42` | report 三表查询出口：S2-6 控制面 ingest+查询（机器/组/时间窗/TopN），S2-7 Web 流量页（样本详情）；先只读脚本/视图，再 API/面板 | S2-6 部分完成（查询 API 已落地）；S2-7 未开始 | 控制面只读查询 API 已落地（#24 `c1fb2c5`，2026-12-09）：`/internal/v1/traffic/{summary,timeseries,topn,windows,samples}`，契约 `control-center/docs/query-api.md`，`TrafficQueryIT` 真 PG 覆盖；仍无 Web 流量页（S2-7 未开始）、无页面/视图，`control-center/scripts/db-verify.sql` 仍只断言结构 | 待决：查询角色已由 O2 事实回答——查询端点只在 `cc.role=control` 注册，mgmt 侧没有这些端点；Web 侧跨库拼装（`control.report` 与 `mgmt.machine`）仍需应用层拼装或视图，分页/保留策略与 Web 只读范围也仍待决；设计先出文档（字段口径：`packets`、`first/last_seen_offset_ns`、`sample_dropped`、`degraded`），API/Web 契约随 S2-6/S2-7 再落 |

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
