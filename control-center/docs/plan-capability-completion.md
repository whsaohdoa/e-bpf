# 控制中心控制面能力补齐实现计划（W3+）

> 本文件是**计划**，不是状态。当前进度以 [`docs/STATUS.md`](../../docs/STATUS.md) 为准；控制面 gRPC 服务端的历史计划见 [`plan-control-plane-impl.md`](plan-control-plane-impl.md)。本计划不修改生产代码、不更新 backlog 状态，评审通过后再拆 issue。
>
> 基线：2026-12-09，`origin/main` `f788e2a`（#22 proto v2 已合并）；错误码边界 P0/P1（WP0b）并入本计划。
> 范围：`cc-control` 控制面与 agent 通道——上报维度、查询、Watch、样本保留、观测与 CI，以及 agent 侧破坏性 proto v2（见 [plan-proto-v2.md](plan-proto-v2.md)；无旧 agent 兼容）。
> 不含：`cc-mgmt`/`cc-web` 管理面（该部分另行计划）；agent 注册/证书签发、内部服务身份/鉴权、E6 规则匹配、Rust 数据面、TLS 改造、多副本/HA 也不在本计划。
> 边界：本计划的 `/internal/v1/traffic/*` 是控制面查询契约，未来由管理面消费；本期沿用 compose loopback / k3d netpol 的网络隔离，不新增认证（风险 R7、开放问题 Q3）。
> **proto 部分已单独成文**：字段、破坏性版本、迁移、窗口级 `config_version` 与源前缀 bits 以 [plan-proto-v2.md](plan-proto-v2.md) 为准；本文件涉及 proto 的 D-A、WP1、§6、A1/A8、R1/R6 按该文件更新。

---

## 0. 结论（一页）

**现状**：agent 通道（E8/E10）已端到端可用；控制面仍有五个能力缺口：`control.report` 只存 32B `key_hash`，无法按 action/rule/dst_port/src_prefix 查询（精确五元组不在本期范围）；`Watch` 返回 `UNIMPLEMENTED`；`report_sample` 无 TTL/分区；无控制面指标与 readiness；CI 只编译不跑 PG 集成。另有两处错误码缺口：`request.too_large` 未实现，`report.batch_too_large` 只有窗数维度（4 MiB 由 codec 拦截、无业务码），`server.error` 无单测——P0/P1 见 WP0b。

**规模**：6 个工作包，**28 人日**（BE 16.0 / QA+CI 8.0 / Rust 4.0），2 BE + 0.5 QA 约 **4 周**；只有 1 BE 时约 6 周。其中 proto 破坏性 v2 单独 12 人日，见 [plan-proto-v2.md](plan-proto-v2.md)。

**交付边界**：

- **本期交付 G3-CC**：control 能接收、存储、按源前缀/目的地址/端口/协议/action/reason/rule 查询，用合成数据或真实 pass 数据验收；不承诺精确五元组；
- **不承诺 G3-E2E**：真实 8080 拦截原因/规则 ID 依赖 E6，验收标 `E6-DEPENDENT`，由 PO 签字豁免；
- **破坏性 proto v2**：无旧 agent 部署，删除 v1 兼容层；`key_hash` 保留为不透明标识，`config_version` 窗口级；control 与 agent 必须成对部署，回滚整体回退。

**开工前最需要定**：proto v2 字段/窗口语义（D-A，见 v2 计划 §4）、查询 API 本期是否加认证（D-B）、Watch 是否本期做（D-C）、样本保留 30 天是否足够（D-D）、4 MiB 批上限的业务码口径（D-G）。

---

## 1. 目标、范围、非目标

### 1.1 目标

| # | 目标 | 验收 |
|---|---|---|
| O1 | agent 上报带结构化维度，control 落库 | v2 agent 的 `report/report_window/report_sample` 有 action/reason/rule/src_prefix/dst_addr/dst_port/protocol；无旧 agent 分支 |
| O2 | control 提供内部查询 API | summary/timeseries/topn/windows/samples 可查，P95 <500ms（1k 窗口） |
| O3 | `Watch` 可用，agent 不必只靠轮询 | 发布后 ≤500ms 推送；`cc.watch.enabled=false` 回 UNIMPLEMENTED，agent 回退轮询 |
| O4 | 样本可保留/可清理 | 按天分区，超 30 天 drop；dry-run 只报告不删除 |
| O5 | 控制面可观测、CI 可信 | 指标/readiness 可查；PG 集成在 CI 真跑 |

### 1.2 非目标

- 管理面（`cc-mgmt`/`cc-web`）全部功能——由管理面计划负责；
- agent 注册/激活/吊销、证书签发与轮换；
- 内部服务身份（service JWT/mTLS）与 `/internal/v1/*` 鉴权；
- E6 规则匹配、数据面改动、TLS 改造、多副本/HA；
- 查询结果的可视化（Web）与权限裁剪。

### 1.3 前提与边界

1. agent 通道 mTLS 与六个 gRPC 方法保持现状，本计划只加 `Watch` 实现和 proto 字段。
2. `/internal/v1/*` 只在 compose loopback / k3d netpol 可达；本计划不新增认证，接受过渡期风险（§11 R7）。
3. 管理面未来消费查询 API 时，由管理面计划补 service 身份与权限；本计划只冻结查询契约。
4. E6 未实现期间，G3-CC 用合成数据或真实 pass 数据验收；不伪造拦截原因。

---

## 2. 现状与差距

| 能力 | 现状（证据） | 缺口 |
|---|---|---|
| 上报维度 | `control.report` 只有 `key_hash`（32B 不可逆）；`report_sample.five_tuple` 是文本；agent 侧 `report.rs:298` 手里有完整 `row.key` | 无 action/reason/rule/源前缀/目的地址/端口/协议列，无法按维度查询 |
| 查询 | control 无 traffic 查询 API；只有写入路径 | 无 summary/timeseries/topn/windows/samples |
| Watch | `AgentControlService.java:259-265` 返回 `UNIMPLEMENTED`，契约允许（§3/§5.7/L4） | 未实现；agent 只能轮询 |
| 保留 | `report_sample` 无 TTL/分区；8.64M 样本/天/agent ≈1.3GB/天 | 无清理、无容量监控 |
| 可观测 | 无 Micrometer registry、无统一 request_id、readiness 只覆盖 DB | 指标/日志/readiness 不全 |
| CI | `control-center.yml` 仅 `mvn package`；PG IT 被 `CC_IT_PG` 跳过 | 无 PG service job，集成测试实际不跑 |
| 错误矩阵 | v2 契约 §2/:119-124、§5.11/:967-980 要求 `request.too_large`（>1 MiB 非上报消息）与 `report.batch_too_large`（>1000 窗或 >4 MiB）；服务端只实现窗数维度（`AgentControlService.java:233-236`），`request.too_large` 不存在，>4 MiB 由 codec 拒成裸 `RESOURCE_EXHAUSTED`，`server.error` 无独立单测 | WP0b：P0-1 实现 1 MiB 业务校验；P0-2 按 D-G 对齐 4 MiB 口径；P1-1 补 `server.error` 单测 |

---

## 3. 决策

| 编号 | 决策 | 建议 | 理由/影响 |
|---|---|---|---|
| D-A | proto 版本与字段 | **破坏性 v2**：包名升到 `control.agent.v2`，删除 v1 兼容；字段/窗口语义见 [plan-proto-v2.md](plan-proto-v2.md) §4；`key_hash` 保留，`config_version` 与源前缀 bits 窗口级 | 无旧 agent；决定 Rust agent、control 存储、查询契约；与 v1 不互通 |
| D-B | 查询 API 本期是否加认证 | 本期不加，沿用 loopback/netpol；管理面计划补 service 身份；若 PO 要求本期即加，选 mTLS 专用端口 8083（+3 人日，后置） | 8080 同时承载探针/Ingress，直接加 mTLS 会波及 probe/Traefik |
| D-C | Watch 是否本期做 | 本期做；`cc.watch.enabled=false` 作为回退开关，保留 UNIMPLEMENTED 语义 | 契约已允许 UNIMPLEMENTED，风险可控 |
| D-D | 样本保留策略 | `report_sample` 按天分区，保留 30 天，每日 03:00 UTC drop；dev 默认 dry-run | 单表无 TTL，容量按天增长 |
| D-E | G3 口径 | 拆 G3-CC（本期）与 G3-E2E（blocked on E6）；验收脚本标 `E6-DEPENDENT` | 否则计划无法诚实承诺 G3 |
| D-F | TopN 维度 | rule/action/dst_port/src_prefix；family/direction 作为过滤 | 覆盖验收所需，避免无边界聚合 |
| D-G | 4 MiB 批上限的错误码口径 | **保持两侧 codec 4 MiB（契约 v2 :123），超 4 MiB 由传输层返回裸 `RESOURCE_EXHAUSTED`（无 `x-error-code`）；契约 §2/:119-120 与 §5.11/:976 措辞改为“字节上限由传输层强制，业务码只覆盖窗数维度”；服务端不引入 interceptor** | 合规 agent 自身 4 MiB 上限（`agent/src/report.rs:46`）不会触发；interceptor 改写 codec 异常依赖 grpc-java 内部行为，不可靠；备选是服务端 inbound 提到 8 MiB + 业务校验 4 MiB，能产码但放大单连接内存且要改契约（+1 人日） |

---

## 4. 目标架构

```text
probe-agent
  │  gRPC Report / Watch（mTLS，既有通道）
  ▼
cc-control
  ├─ ingest: report / report_window / report_sample（v2 维度列）
  ├─ query : /internal/v1/traffic/{summary,timeseries,topn,windows,samples}
  ├─ watch : WatchStreamRegistry + NotifyDispatcher
  └─ job   : ReportRetentionJob（每日分区 drop）
        │
        ▼
   Postgres（control 库）
```

不引入新的服务、队列或缓存；查询直接走 Postgres；Watch 为单实例内存注册表（HA 不在本期）。

---

## 5. 工作包（WBS）

### WP1 proto v2 + control 存储（见独立计划）

proto v2 的 schema/codegen、agent 字段映射、窗口边界配置、control 校验/迁移/查询适配，统一在 [plan-proto-v2.md](plan-proto-v2.md) §6 的 WP0–WP5 执行（12 人日，替代原 WP0 任务 1 与 WP1 的 5.5 人日）。本文件不再重复字段表，避免两处漂移；本文件剩余工作包从 WP2 开始。

**依赖**：proto v2 的 WP3（control 落库）完成。

### WP0b 错误码边界补齐（1.0，可插队）

**任务**
1. **P0-1 `request.too_large`**：`register`/`heartbeat`/`getConfig`/`ackConfig`/`getCursor`/`watch` 入口校验 `request.getSerializedSize() > 1 MiB` → `AgentRpcException(RESOURCE_EXHAUSTED, "request.too_large", …)`，不带 `x-retry-after`（[grpc-control-plane.md:277](grpc-control-plane.md)）；单测覆盖 2 MiB `Register` 与恰 1 MiB 边界。
2. **P0-2 4 MiB 口径（D-G）**：按推荐方案只改文档/契约措辞（v2 §2、§5.11 表；`grpc-control-plane.md:510` 已有“4 MiB 由 `inbound.message.max-size` 拦”的说明），服务端代码不动；保留 `AgentControlErrorTest.oversizedReportRequestIsRejectedByTheTransport`（:165-192）并加注释；若 D-G 改选备选，才改 `application.yml:81` 4MB→8MB + service 校验 + 重写该测试（+1 人日）。
3. **P1-1 `server.error` 单测**：新增 `AgentErrorHandlerTest`：`AgentRpcException` → status + `x-error-code` + 按提示/非提示的 retry-after；`StatusException` 原样透传；`RuntimeException` → INTERNAL + `server.error`，描述固定 `internal server error`（不泄漏异常消息）。实现见 `AgentErrorHandler.java:25-52`。
4. **P1-2 身份错误用例**：`AgentIdentityTest:139-170` 已覆盖 `identity_mismatch`（PERMISSION_DENIED）与 `revoked`（FAILED_PRECONDITION），勾选完成、不新增。

**DoD**：1 MiB 非上报消息稳定返回 `request.too_large`；4 MiB 行为与 D-G 一致且测试注释清楚；`server.error` 有独立单测；`mvn -pl app test` 绿。
**依赖**：无（插队项）；D-G 措辞需契约 owner 确认。

### WP2 查询 API 与性能（4）

**任务**
1. 冻结查询 API 参数/响应/错误码（§7）与“源前缀级”口径；冻结 G3-CC 验收数据。
2. 实现 `/internal/v1/traffic/summary|timeseries|topn|windows|samples`（§7.1）。
3. SQL 统一带 `agent_id = ANY(?)` + `window_start` 范围；TopN 按 rule/action/dst_port/src_prefix；分页 keyset。
4. 索引：`report(agent_id, window_start)`、`report(window_start)`、`report(agent_id, rule_index)`、`report(agent_id, action)`；大表用 `CREATE INDEX CONCURRENTLY` + `runInTransaction:false`。
5. 参数保护：范围 ≤30 天、`agent_ids` ≤50、`limit` ≤200；空结果显式返回空数组，不报错。
6. **测试（1）**：PG IT 1k 窗口 P95 <500ms；TopN 正确性；空值/0 语义；越界参数 400。

**DoD**：G3-CC 用合成/真实 pass 数据可查 action/reason/rule/源前缀/目的地址/端口/协议（无精确五元组）；P95 <500ms；查询不改变写入语义（G2 回归）。
**依赖**：proto v2 的 WP3（control 落库）；D-B/D-F。

### WP3 Watch（3.5）

**任务**
1. `WatchStreamRegistry`：agent_id→stream，单 agent 单连接；重复连接关闭旧流。
2. `NotifyDispatcher`：`ConfigPublisher` 发布后向在线 agent 推最新版本；有界队列（只保留最新）；心跳 30s；错误/断连清理。
3. `cc.watch.enabled=false` 时 `Watch` 回 `UNIMPLEMENTED`，agent 回退轮询；开关可热更新或重启生效（二选一，写清）。
4. 契约更新：首帧/版本/心跳/错误语义；写 ADR 0022（推送/回退/背压）；测试推送 ≤500ms、断连重连、回退。

**DoD**：发布后 ≤500ms 推送；关闭开关后 agent 回退轮询且 chain-check PASS；无流泄漏。
**依赖**：WP1（新版本事件）；D-C。

### WP4 样本保留与分区（3.5）

**任务**
1. `control-016`：`report_sample` 以 `window_start` 按天分区重建；保留旧表一版用于回滚。
2. `ReportRetentionJob`：每日 03:00 UTC，drop 超 30 天分区；`cc.report.retention-dry-run=true` 时只报告；记录 drop 分区/行数/失败。
3. 分区维护：新建未来分区、删除过期分区；维护窗口/锁表说明写入 PR。
4. 写 ADR 0023（分区/保留/维护窗口）；`probe/docs/runbooks/retention.md`：容量估算、dry-run、回滚、告警。
5. 测试：分区迁移 fresh+upgrade；dry-run 不改数据；drop 后查询仍可用；时区边界。

**DoD**：30 天前分区被 drop；dry-run 报告可读；查询跨分区无回归。
**依赖**：WP1；D-D。

### WP5 观测、CI 与验收（4）

**任务**
1. **观测（2）**：Micrometer Prometheus；指标 `cc_report_lag`、`cc_query_latency`、`cc_watch_connections`、`cc_watch_push_latency`、`cc_retention_dropped`、`cc_report_rows`；结构化日志含 `request_id/agent_id/version`；readiness 覆盖 DB、gRPC、watch。
2. **CI（1.5）**：`control-center.yml` 加 `backend-tests`（Postgres 16 service + `deploy/images/cc-pg/initdb` + `CC_IT_PG=1 mvn test`）；`proto-check` 保持第一道；`chain.yml` L3 加查询断言（summary 计数 >0、TopN 有数据、`truncated` 场景仍 PASS），先非阻断，连续 2 次绿转阻断。
3. **性能（0.5）**：nightly 跑 `p95.sh` + 新 `QueryLatencyTest`，非阻断但发趋势。
4. **验收脚本**：扩展 `chain-check.sh` 或新增 `scripts/control-plane-check.sh`，覆盖 §8.2 A1–A8。

**DoD**：指标/readiness 可查；CI 三类检查绿；A1–A8 可重复执行。
**依赖**：WP1–WP4。

### 估算汇总

| WP | 内容 | BE | QA/CI | Rust | 合计 |
|---|---|---:|---:|---:|---:|
| proto v2 | 契约/编码/映射/迁移（见 [plan-proto-v2.md](plan-proto-v2.md)） | 5.5 | 2.5 | 4.0 | 12.0 |
| WP0b | 错误码边界（P0/P1，可插队） | 0.5 | 0.5 | – | 1.0 |
| WP2 | 查询 API/性能 | 3 | 1 | – | 4 |
| WP3 | Watch | 2.5 | 1 | – | 3.5 |
| WP4 | 保留/分区 | 2.5 | 1 | – | 3.5 |
| WP5 | 观测/CI/验收 | 2 | 2 | – | 4 |
| **合计** | | **16.0** | **8.0** | **4.0** | **28** |

---

## 6. 数据与契约变更

### 6.1 Liquibase 迁移（破坏性）

| 文件 | changeset | 内容 | 备注 |
|---|---|---|---|
| `db/control/changelog.sql` | `control-015-report-v2` | 清空旧上报表后，`report` 加 9 个 **NOT NULL** 维度列；`report_window` 加 `config_version`/`src_prefix_v4_bits`/`src_prefix_v6_bits`；加查询索引 | 无旧 agent/无历史数据；详见 [plan-proto-v2.md](plan-proto-v2.md) §5.1 |
| 同上 | `control-016-sample-retention` | `report_sample.window_start` 按天分区重建 + 索引 | 维护窗口；保留旧表一版回滚 |

**迁移规则**：① 新 changeset 不修改旧文件；② fresh initdb 与已有卷升级两条路径都验证（`scripts/up.sh` + `scripts/migrate.sh`）；③ 分区/重建在 PR 写锁表与回滚步骤；④ 大表索引用 `CREATE INDEX CONCURRENTLY` + `runInTransaction:false`；⑤ 时间统一 UTC；⑥ 迁移前预检无旧 agent/无上报数据，空库才允许 NOT NULL 加列。

### 6.2 proto v2（破坏性）

以 [plan-proto-v2.md](plan-proto-v2.md) §4 为唯一字段规范：包名 `control.agent.v2`；`WindowReport` 增加窗口级 `config_version`/`src_prefix_v4_bits`/`src_prefix_v6_bits`；`Aggregate` 增加 direction/family/action/reason/rule_index/src_prefix/dst_addr/dst_port/protocol；`key_hash` 保留为不透明标识；`Sample` 不变。

- 源真相 `agent/proto/control.proto`；副本 `app/src/main/proto/control.proto` 必须字节一致（`scripts/proto-check.sh`）。
- 部署顺序：control 与 agent **成对部署**，不兼容旧 agent；回滚整体回退。
- 契约同步：`probe/docs/Control-Agent-API-v2.md`；v1 文档归档/删除，不再引用。

### 6.3 存储语义

- `control.report` 维度列全部 **NOT NULL**；没有“NULL = 旧 agent/不适用”语义；`0` 是真实值（如 PASS/reason 0），查询不得把 0 当空。
- `report_window` 存窗口级 `config_version` 与源前缀 bits；`report` 行不重复存这些字段。
- `report_sample.five_tuple` 保留文本，仅展示；样本维度通过 `key_hash` join `report`，不从文本反解析。
- 不提供 `src_addr`/`src_port` 精确五元组列；查询口径固定为“源前缀级”。
- `action/reason/rule_index` 的取值由 agent/E6 定义；E6 未实现时通常为 PASS/0/0。

---

## 7. API 契约

### 7.1 查询（cc-control，仅内部）

| 方法/路径 | 参数 | 说明 |
|---|---|---|
| `GET /internal/v1/traffic/summary` | `agent_ids,from,to,group_by=rule/action/dst_port/src_prefix,limit` | 维度汇总，packets/samples |
| `GET /internal/v1/traffic/timeseries` | `agent_ids,from,to,interval=1m/5m/1h,group_by` | 时间序列，最多 2000 点 |
| `GET /internal/v1/traffic/topn` | `agent_ids,from,to,by=rule/action/dst_port/src_prefix,limit` | TopN，默认 20，最大 100 |
| `GET /internal/v1/traffic/windows` | `agent_ids,from,to,limit,cursor` | 窗口列表，keyset |
| `GET /internal/v1/traffic/samples` | `agent_ids,window_start,limit,cursor` | 样本，含 five_tuple |

**通用约定**：`from/to` ISO-8601 UTC；`agent_ids` 逗号分隔、≤50；范围 ≤30 天；`limit` ≤200；响应 `{items,next_cursor}` 或 `{points}`；错误 `{code,detail,requestId}`；`X-Request-Id` 必传/回传。

### 7.2 错误码

`invalid_range`（400）、`too_many_agents`（400）、`invalid_dimension`（400）、`report_unavailable`（503）、`not_found`（404）、`internal_error`（500）。空结果返回 200 + 空数组，不返回 404。

### 7.3 Watch（gRPC）

- 首帧：agent 带 `agent_id` + `known_version`；control 返回当前版本或等待变更。
- 变更：`ConfigPublisher` 发布后推送最新版本；同一 agent 只保留最新一条，旧版本丢弃。
- 心跳：30s；超过 90s 无心跳关闭流，agent 重连。
- 回退：`cc.watch.enabled=false` 返回 `UNIMPLEMENTED`；agent 继续 `GetConfig` 轮询。
- 错误：`FAILED_PRECONDITION`（agent 未激活/版本不可用）、`UNAVAILABLE`（control 关闭）。

### 7.4 既有接口

`POST /internal/v1/config-versions` 保持现状（本期不鉴权、不改语义），仅作为 G1 性能与 Watch 触发的测试入口；其鉴权由管理面计划负责。

---

## 8. 测试与验收

### 8.1 分层

| 层 | 内容 | 命令/位置 | 门禁 |
|---|---|---|---|
| 单测 | proto 字段映射、ingest、查询参数校验、分区命名、Watch 状态机 | `mvn -Dtest=... test` | PR 阻断 |
| PG 集成 | 迁移 fresh+upgrade、维度写入/查询、TopN、keyset、分区 drop、P95 | `CC_IT_PG=1 mvn test`（新 job） | PR 阻断 |
| 契约 | 两份 v2 proto 字节一致；全字段校验；Watch 首帧/心跳；无 v1 生成代码/引用 | `scripts/proto-check.sh` + 单测 | PR 阻断 |
| E2E | E10 report 字段对账 + 查询断言 + `truncated` 场景 | `chain-check.sh` | nightly（先非阻断） |
| 性能 | G1 P95≤3s；查询 P95<500ms（1k 窗口）；关窗可见≤5s | `p95.sh` + `QueryLatencyTest` | nightly（先非阻断） |
| 保留 | dry-run 不改数据；drop 后查询可用；时区边界 | PG IT | PR 阻断 |

### 8.2 验收检查（控制面）

| # | 检查 | 期望 |
|---|---|---|
| A1 | v2 agent 全字段上报 | direction/family/action/reason/rule/src_prefix/dst_addr/dst_port/protocol 均落库且非 NULL；无旧 agent 兼容分支 |
| A2 | v2 上报一致性 | 维度可查（源前缀级，无精确 src_port）；`report/report_window/report_sample` 计数一致；`key_hash` 可关联样本 |
| A3 | summary/timeseries/topn/windows/samples | 结果正确；空数据 200；越界 400 |
| A4 | 查询性能 | 1k 窗口 P95 <500ms；范围/条数保护生效 |
| A5 | Watch | 发布后 ≤500ms 推送；关闭开关回 UNIMPLEMENTED 且 agent 轮询正常 |
| A6 | 保留 | dry-run 只报告；drop 30 天前分区；查询跨分区无回归 |
| A7 | 观测/readiness | 指标存在；DB/gRPC/watch readiness 正确 |
| A8 | 契约/回归 | v2 两副本一致；全仓无 v1 proto 包名（`control.agent` 的 v1 命名空间，已被 v2 取代）；G1 P95≤3s；G2 写入语义不变 |
| A9 | 错误矩阵 | 2 MiB `Register` → `RESOURCE_EXHAUSTED` + `request.too_large`（无 retry-after）；1001 窗 → `report.batch_too_large`；5×900KB（>4 MiB）批 → 传输层 `RESOURCE_EXHAUSTED` 且无 `x-error-code`（D-G）；`AgentErrorHandlerTest` 覆盖 `server.error`；身份错误证据见 `AgentIdentityTest` |

### 8.3 E6 与 G3 口径

- **G3-CC**：用合成数据（固定 action/reason/rule）或真实 pass 数据验证“能查、能聚合、能展示 five_tuple 与源前缀 CIDR”；不声称真实拦截原因，不承诺精确五元组。
- **G3-E2E**：真实 8080 拦截数据带原因/规则——**blocked on E6**；对应验收标 `E6-DEPENDENT`，需 PO 签字，不计入本计划交付。
- **G2**：不改数据面；用 E10 现有 `report/report_window/report_sample` 计数与 `truncated` 回归，确保新查询不改变写入语义。

---

## 9. 排期与里程碑

**假设**：2 BE（全职）、0.5 QA/CI、Rust agent owner 4.0 人日协作；4 周（20 个工作日）。只有 1 BE 时约 6 周。

| 周 | 工作 | 里程碑/出口 |
|---|---|---|
| W1 | proto v2 契约/ADR；proto/codegen + agent 映射；`control-015-report-v2` | **M1 契约与写入**：v2 全字段能写、能查（SQL）；无 v1 引用 |
| W2 | proto v2 窗口边界配置 + 迁移演练；WP2 查询 API + 索引 + PG IT | **M2 查询闭环**：G3-CC 达成；P95 <500ms |
| W3 | WP3 Watch；WP4 保留/分区；A1–A8 前半 | **M3 控制面完整**：Watch/retention 可用 |
| W4 | WP5 观测/CI/验收；预检/演练/回滚 | **M4 完整性**：指标/CI 全绿；A1–A8 可重复执行 |

每个里程碑给出可演示脚本与回滚点；proto v2 是关键路径，本文件 WP3/WP4 可与其后段并行，WP5 最后收口。

---

## 10. CI / 部署 / 配置变更

### 10.1 CI

- `control-center.yml` 新增 `backend-tests`：Postgres 16 service，按序执行 `deploy/images/cc-pg/initdb/*.sql`，`CC_IT_PG=1 mvn test`；保留 `mvn package`。
- `proto-check` 保持第一道；`chain.yml` L3 加 report 查询断言（先非阻断，连续 2 次绿转阻断）。
- 性能 job：nightly 跑 `p95.sh` + `QueryLatencyTest`，非阻断但发趋势。
- 不新增前端 job（本计划不含 Web）。

### 10.2 部署/迁移

- 只涉及 control 库：`control-015-report-v2`、`control-016`；无 mgmt 迁移、无新密钥、无 Web 构建。
- 部署顺序：**control 与 agent 成对部署**（proto v2 不兼容旧 agent）；切换前预检无旧 agent/无上报数据，切换前做库快照；回滚 = 恢复快照 + 回退到切换前镜像，不做混合版本。
- 破坏性迁移在维护窗口执行；保留旧表一版仅用于 `control-016` 分区回滚；PR 写明锁表时间与回滚。

### 10.3 配置项（`application.yml` / env）

| 键 | 默认 | 说明 |
|---|---|---|
| `cc.report.sample-retention-days` | `30` | 样本保留天数 |
| `cc.report.retention-dry-run` | `true`（dev） | 只报告不 drop |
| `cc.report.retention-cron` | `0 0 3 * * *` | 每日 03:00 UTC |
| `cc.watch.enabled` | `true`（W3 后） | false 回 UNIMPLEMENTED |
| `cc.watch.heartbeat` | `30s` | 心跳间隔 |
| `cc.watch.queue-size` | `1` | 每 agent 只保留最新 |
| `cc.query.max-range-days` | `30` | 查询范围保护 |
| `cc.query.max-page-size` | `200` | 分页上限 |
| `cc.query.max-agents` | `50` | 单次 agent 数 |

### 10.4 指标

`cc_report_lag`、`cc_query_latency`、`cc_watch_connections`、`cc_watch_push_latency`、`cc_retention_dropped`、`cc_report_rows`；结构化日志含 `request_id/agent_id/version`；readiness 覆盖 DB、gRPC、watch。

---

## 11. 风险与缓解

| # | 风险 | 概率/影响 | 缓解 |
|---|---|---|---|
| R1 | proto v2 与 Rust agent 不同步 | 中/高 | 成对部署；WP1 编译门禁；全仓无 v1 引用；预检无旧 agent；不做混合集群 |
| R2 | E6 未实现导致 G3-E2E 无法验收 | 高/高 | 只承诺 G3-CC；验收标 `E6-DEPENDENT`；PO 签字；不把 E6 塞进本计划 |
| R3 | 分区迁移锁表/回滚复杂 | 中/中 | 维护窗口；copy+swap；保留旧表一版；dev/CI 演练；dry-run |
| R4 | 查询性能不达标 | 中/中 | 索引 + `EXPLAIN` + 1k 窗口 IT；限制范围/条数；必要时预聚合 |
| R5 | Watch 背压/内存 | 中/低 | 有界队列、只保最新、心跳、开关回退；只对在线 agent 推 |
| R6 | 破坏性迁移误删/预检失败 | 中/中 | 预检无旧 agent/无数据；快照；cutover 脚本人工确认；非生产演练后再上 |
| R7 | 内部查询 API 无认证 | 中/高 | 本期靠 loopback/netpol；管理面计划补 service 身份；记录为已接受风险；若 PO 要求即加，走 8083 mTLS |
| R8 | CI PG service 与 compose 初始化漂移 | 中/低 | 复用 `deploy/images/cc-pg/initdb` 单一来源；fresh+upgrade 都测 |
| R9 | 单实例内存 Watch 限制 | 确定/低 | 本期单副本；文档写清扩容前置；HA 非目标 |
| R10 | 时区/时钟导致误删 | 低/中 | 全 UTC；dry-run 先跑；删除前校验分区边界 |

---

## 12. 文档与评审

| 文档 | 动作 |
|---|---|
| `probe/docs/adr/0021-proto-v2.md` | 新增：破坏性 v2 字段/窗口语义/无 v1 兼容 |
| `probe/docs/adr/0022-watch.md` | 新增：Watch 推送/回退/背压 |
| `probe/docs/adr/0023-sample-retention.md` | 新增：分区/保留/维护窗口 |
| `probe/docs/Control-Agent-API-v2.md` | 新增：v2 字段、Watch、迁移；v1 文档归档删除；§2/§5.11 的 4 MiB 措辞按 D-G 修订 |
| `control-center/docs/plan-proto-v2.md` | 配套：proto 变更 WBS/字段/迁移/验收 |
| `control-center/README.md` | §6“还没有的”更新：查询/Watch/保留/指标完成后勾选 |
| `probe/docs/runbooks/retention.md` | 新增：dry-run/drop/回滚/容量 |
| `probe/docs/STATUS.md`、`probe/docs/backlog.md` | 合入后更新状态（本计划不改） |

评审：ADR + 契约评审一次（G5）；E6 口径需 PO 签字。

---

## 13. 立即行动（本周）

0. **插队（0.5–1 人日）**：错误码边界 P0/P1（WP0b）——`request.too_large` 1 MiB 校验 + `AgentErrorHandlerTest`；确认 D-G 后改契约 §2/§5.11 措辞。
1. 冻结破坏性 proto v2（[plan-proto-v2.md](plan-proto-v2.md) §4），写 `Control-Agent-API-v2.md` 与 ADR 0021；两份 proto 同步，`proto-check` 先绿。
2. 落 v2 schema + Rust agent 字段映射（proto 计划 WP1）；编译与单测；全仓无 v1 引用。
3. 落 `control-015-report-v2` + control 写入/校验；cutover 预检无旧 agent/无数据，dev 迁移演练。
4. 实现查询 API + PG IT；先用合成数据跑通 G3-CC（源前缀级）。
5. 实现 `WatchStreamRegistry` + `NotifyDispatcher`，保留 `cc.watch.enabled` 回退；设计 `control-016` 分区/保留。
6. 加 `backend-tests` PG job；把查询断言接进 `chain-check.sh`（先非阻断）。

---

## 14. 开放问题

| # | 问题 | 需要谁定 |
|---|---|---|
| Q1 | 30 天样本保留是否满足合规/容量？单 agent 1.3GB/天，30 天约 39GB | PO/运维 |
| Q2 | Watch 本期做还是后置？本期做需要 agent 侧配合验证回退 | 后端 + Rust owner |
| Q3 | 查询 API 本期是否必须加认证？若必须，是否接受 8083 mTLS（+3 人日） | PO/安全 |
| Q4 | TopN 维度是否够（rule/action/dst_port/src_prefix）？是否需要 dst_addr family | 产品/后端 |
| Q5 | 分区维护窗口与保留旧表一版的期限 | 运维 |
| Q6 | G3-CC 合成数据的 action/reason/rule 取值由谁提供 | 产品/E6 owner |
| Q7 | D-G：4 MiB 字节上限坚持“传输层强制”（推荐，0 代码）还是改 8 MiB codec 换业务码（+1 人日、要改 v2 §2）？ | 契约 owner + PO |
