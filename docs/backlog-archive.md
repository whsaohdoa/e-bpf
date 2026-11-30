# 已完成任务归档（backlog archive）

`docs/backlog.md` 的已完成任务按维护规则移入本文件；本文件只读留档，不再更新状态。
需要更正历史结论时，在 `docs/backlog.md` 开新行并回链本表对应行，不改本表。

- 归档日期：2026-12-01。
- 来源：`docs/backlog.md` 原 §1（10 行）与 §2 已完成项（3 行：DoD-12.5、README 5 处修订、外层 `docs/` 清理）。
- 未完成的在办候选仍在 `docs/backlog.md` §2；证据列完整保留在本表。

| ID | 来源文件:行 | 一句话内容 | 状态 | 证据 | 备注 |
|---|---|---|---|---|---|
| T0.1–T0.3 | `control-center/docs/plan-control-plane-impl.md:59` | gRPC/protobuf 依赖、proto 副本、proto 同源门 | 已完成 | `control-center/scripts/proto-check.sh` 存在；`control-center/README.md:115-116` 9090 有 gRPC 服务端 | 门禁通过性待核实 |
| T1.1–T1.2 | 同上 :60 | 字节向量测试与 `ConfigDocument` validator | 已完成 | `control-center/app/src/test/java/dev/train0/cc/control/` 下 `ProtoVectorTest.java`、`ConfigDocumentValidatorTest.java` | 用例数与计划期望值是否一致待核实 |
| T2.1–T2.3 | 同上 :61 | control-006…010、结构校验、`ConfigPublisher` | 已完成 | `control-center/README.md:129-131`；`control-center/scripts/db-verify.sql`；`control-center/app/src/test/java/dev/train0/cc/control/ConfigPublisherTest.java` | 迁移在空库/既有库的差异见计划 §7 |
| T3.1–T3.5 | 同上 :62 | 装配与 TLS、两个拦截器、六 RPC、TLS 负向、上报 RPC | 已完成 | `control-center/README.md:126-129`；`control-center/app/src/test/java/dev/train0/cc/control/` 下 `AgentIdentityTest.java`、`MutualTlsTest.java`、`AgentControlHappyPathTest.java` | `Watch` 仍 `UNIMPLEMENTED`，是有意范围（`Control-Agent-API-v1.md:929`） |
| T4.1–T4.2 | 同上 :63 | compose/k8s 清单、smoke 9090 角色门、G1 P95 测试 | 已完成 | `control-center/scripts/smoke.sh:96-106`；`control-center/app/src/test/java/dev/train0/cc/control/PollingLatencyTest.java:96-99`（打印 `g1_p95_ms`） | 实测 P95 数值与 CI 去 skip 待核实；复跑单列为 `docs/backlog.md` §2「T4.2 复跑」 |
| E8（Rust 半） | `docs/Control-Agent-API-v1.md:860-870` | agent 客户端、配置校验、状态机、演示脚本 | 已完成 | `verification/REPORT-control-plane.md`、`verification/run_control_demo.sh` | 控制面半（k3d 接线）见下一行；样本字段缺口见 `docs/backlog.md` §2「E8（样本上报缺口）」 |
| E8（k3d 半） | `docs/Train0-Plan-6x1.md:59`；`control-center/README.md` §8 | k3d agent 命名空间、`control-plane-tls`/`agent-tls` secret、netpol 单向接线 | 已完成 | `control-center/deploy/k3d/k8s/05-agents-namespace.yaml`、`75-agent-netpol.yaml`、`70-netpol.yaml`（`allow-control-grpc-from-agents`）；`control-center/scripts/k3d-certs.sh`、`k3d-agent-check.sh` | 在 k3d 实集群跑 `k3d-agent-check.sh` 六条门禁全绿：mTLS 握手校验通过，8080 与 9090 跨命名空间被拒；特权 agent 容器与真机上报属 E10 |
| S1–S4（测试迁移） | `verification/TEST-PLAN.md:382-388` | L0–L3 分层、`cargo xtask`、Rust e2e | 已完成 | `verification/REPORT-layered-tests.md`、`REPORT-parser.md`、`REPORT-e2e.md` | S5 未开工（同一段原文） |
| E5（审计底座） | `control-center/README.md:103-107` | 审计只追加、双库物理隔离 | 已完成 | `control-center/scripts/audit-check.sh` 断言 UPDATE/DELETE/TRUNCATE 三条 | E6 拒绝审计的底座 |
| 文档基线 P0/P1 | 本分支 `docs/process-baseline`（基于 `97ea0d8`） | STATUS、PROCESS、backlog、ADR 0001–0011、runbooks、PR/ISSUE 模板、CHANGELOG、文档单入口 | 已完成（待合并） | `docs/STATUS.md`、`docs/PROCESS.md`、`docs/backlog.md`、`docs/adr/`、`docs/runbooks/`、`.github/PULL_REQUEST_TEMPLATE.md`、`.github/ISSUE_TEMPLATE/`、`CHANGELOG.md` | 合并进 main 后才算生效 |
| DoD-12.5 | `docs/Train0-Plan-6x1.md:695` | ADR 四份（主体模型、RBAC3、配置下发、聚合上报） | 已完成 | `docs/adr/0001`、`0003`、`0004`、`0005` | 后两份状态为“提议”，待 D4/D5 拍板；可与实现并行补 |
| — | `probe/README.md:8,10,509,543` | 修订 5 处过时表述（见 `docs/README.md` §3） | 已完成 | 本分支已改 `README.md` 与契约 `:891` | 留档见 `docs/README.md` §3 |
| — | `docs/README.md` 开场 | 外层 `docs/` 清理与迁移收尾 | 已完成 | 外层 `docs/`、`verification/` 已于 2026-11-18 删除 | 备份 `.tmp/backup-20261118/`；记录见 `docs/runbooks/outer-workspace-cleanup.md` §9 |
