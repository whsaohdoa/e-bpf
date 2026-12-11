# E8 验收报告：样本上报 / 磁盘 spool / boot epoch / 控制面接收

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 日期：2026-12-09
- 分支：`feat/e8-6-docs`（基线 `origin/main` `74394a4`；本切片只改文档）
- 计划/设计：[`../docs/design/E8-sample-reporting-plan.md`](../docs/design/E8-sample-reporting-plan.md)（验收口径见 §9；本文只引用 §号，不复述其状态）
- 契约：[`../docs/Control-Agent-API-v1.md`](../docs/Control-Agent-API-v1.md) §5.5.1（:559-565，窗口号编码与 legacy 窗口处理）
- PR：#13（E8-1）、#18（E8-2 + E8-3）、#19（E8-4）、#20（E8-5）
- ADR：[`../docs/adr/0016-window-id-boot-epoch.md`](../docs/adr/0016-window-id-boot-epoch.md)（window_id 编码）、[`../docs/adr/0017-spool-overflow-policy.md`](../docs/adr/0017-spool-overflow-policy.md)（spool 溢出与保留策略）；索引 [`../docs/adr/README.md`](../docs/adr/README.md)

本报告记录 E8 各切片的验收证据：哪些结论来自既有运行记录、哪些只做到文档收敛，以及实现的已知限制。
除明确标注“本次”外，本文所有数字均引用既有运行记录（各切片提交说明、PR #20 body、本地 k3d 实跑输出）；
E8-6 是文档收尾切片，本次只在文档分支上**重跑了 Rust 全层门禁**（代码与 main 一致），
control-center 与 k3d 复用既有运行记录；§2.5 另补一条 2026-12-09 核对的 CI L3 实跑记录（见 §2.3、§2.4、§2.5）。

## 0. 结论摘要

| 切片 | 范围 | 结论 | 证据 |
|---|---|---|---|
| E8-1 | 窗口组装 / `ReportWindows` / Tee 双端口（CSV 与上报并存） | **已验证（已合并）** | PR #13、`f7d151c`；`agent/tests/happy.rs` |
| E8-2 | 样本生成、每窗上限、排序 | **已验证（已合并）** | PR #18、`dd746f9`；`agent/src/report.rs` 单测 18 条 |
| E8-3 | 磁盘 spool、配额、空间不足降级 | **已验证（已合并）** | PR #18；`agent/src/spool.rs` 24 条 + `agent/tests/disk_full.rs`、`restart.rs`；E8-3 提交记录 `cargo xtask test --layer all` = 306 passed / 17 suites |
| E8-4 | boot epoch、classify 错误矩阵、对账、关闭顺序 | **已验证（已合并）** | PR #19、`19fc198`；`epoch.rs` 19 / `classify.rs` 16 / `reconcile.rs` 5；E8-4 提交记录 lib 142 + integration 18 |
| E8-5 | 控制面接收、溢出安全保留、truncated 端到端 | **已验证（真 PG + 本地 k3d + CI L3）** | PR #20、`74394a4`；`mvn test` 59/0/36；真 PG 13/0/0；本地 k3d `PASS report_window=8 report=433 report_sample=33 truncated=PASS`；CI L3 `PASS report_window=5 report=423 report_sample=23 truncated=PASS` |
| E8-6 | 文档收尾（本报告、[`TEST-PLAN.md`](TEST-PLAN.md) §5.7、设计/ADR 同步） | **文档收尾**：仅文档改动；本次重跑 Rust 全层门禁 **428 passed / 0 failed（20 个 test target）**，control-center/k3d 复用 PR #20 记录 | 本报告 §2.3、[`TEST-PLAN.md`](TEST-PLAN.md) §5.7 |

## 1. 环境与方法

- 宿主：Windows 11 + Docker Desktop（Linux 容器）。
- Rust：`aya-dev` 容器，仓库挂载到 `/workspace/probe`；宿主无 Rust 工具链，命令一律经 `cargo xtask ...`（分层与 JUnit 输出都依赖它）。
- control-center：JDK 21 容器内执行 Maven（宿主只有 JDK 17）；集成测试需要真 PG 时用 `CC_IT_PG=1` 打开。
- 真机：本地 k3d 集群（E8-5 真机上报）；CI 侧 `chain.yml` 的 L3 是 nightly/手动档。
- 方法：E8-1…E8-5 的结论来自各自提交/PR 的运行记录与本地 k3d 实跑；E8-6 只做文档收敛，
  但在 `feat/e8-6-docs`（代码与 `origin/main` `74394a4` 一致）上**重跑了一次 Rust 全层门禁**（§2.3）；
  control-center 与 k3d 未在本次重跑，引用 PR #20 记录。§2 中每条结果都标注来源。

## 2. 验收命令与结果

### 2.1 Rust agent 单元测试（模块级 `#[test]`）

| 模块 | 数量 | 实现要点 |
|---|---|---|
| `agent/src/report.rs` | 18 | 样本组装、每窗上限、排序（block 优先、同组 key_hash 升序） |
| `agent/src/spool.rs` | 24 | 磁盘 spool 的 `.smp`/`.agg` 原子写、配额/窗数/预留、样本→墓碑→丢窗降级 |
| `agent/src/epoch.rs` | 19 | boot epoch 编解码（`boot_epoch << 40 \| mono_window`）、持久化与恢复 |
| `agent/src/client/classify.rs` | 16 | 七类 `ReportOutcome{Ok,Inconsistent,Retryable,BatchTooLarge,Malformed,AuthFatal,Unknown}` |
| `agent/src/reconcile.rs` | 5 | 响应不一致时的 `GetCursor` 对账 |

### 2.2 Rust agent 集成测试（进程内 mock 控制面）

`agent/tests/` 下与 E8 直接相关的 10 个文件（另 `auth.rs`、`watch.rs` 为既有用例）：

| 文件 | 关键场景 |
|---|---|
| `agent/tests/boot_epoch.rs` | 遗留 epoch=0 窗口默认 claim / 可 quarantine；跨 boot / 未来 epoch 隔离；重启 epoch 递增；state 丢失从 spool header 恢复；无 state 无游标 fail-closed |
| `agent/tests/offline.rs` | 控制面不可用时重试且 spool 存活；断网恢复后按升序续传；离线关闭把窗口留在磁盘 |
| `agent/tests/disk_full.rs` | 窗数/字节配额耗尽时降级为墓碑窗口并仍能上报；样本先于聚合被淘汰 |
| `agent/tests/restart.rs` | 二次运行从游标续传、已上报窗口不重发、不重复；epoch 每 boot 只增一次 |
| `agent/tests/reconcile.rs` | 落后服务端游标的窗口删除并计 gap；不一致响应不删窗且触发对账；回退游标后从服务端值重发 |
| `agent/tests/retry.rs` | `unavailable`/`deadline` 重试与 `retry_after_ms` 优先；revoked 停止；INTERNAL 有限次后留 spool；`report.malformed` 整批 deadletter；`batch_too_large` 拆分重发；UNKNOWN 有限后 deadletter |
| `agent/tests/shutdown.rs` | 关闭顺序：flush 数据面 → shutdown → final report |
| `agent/tests/batching.rs` | 超过 1000 窗拆批；超窗截断后其余窗口仍上报；≤游标的窗口不重发 |
| `agent/tests/cli.rs` | `--help` 契约参数、spool 参数校验、`--report-samples on/off`、缺参 usage、窗口下限、缺证书路径、disk spool 打不开时 fail-closed 不回退 memory |
| `agent/tests/happy.rs` | 应用已发布配置并在心跳中上报；hash 不匹配与 stale 文档被拒绝 |

### 2.3 全层门禁

| 命令 | 结果 | 判据 |
|---|---|---|
| `cargo xtask test --layer all`（容器 `aya-dev`，L0→L1→L2；2026-12-09，本分支 `feat/e8-6-docs`） | **428 passed / 0 failed / 0 ignored**（L0 204、L1 3、L2 24、agent 控制面 197；20 个 test target） | exit 0、`failed=0` |
| 同上（E8-3 时点记录） | 306 passed / 17 suites | 历史证据，用于说明 E8-4 新增了用例 |
| `cargo test`（lib + integration；E8-4 时点记录） | lib 142 passed、integration 18 passed | 历史证据 |

本次运行 `xtask: cargo-nextest not found, fell back to cargo test`，退出码 0；E8-6 不改代码，
该结果同时覆盖 E8-1…E8-5 全部 Rust 测试。**control-center 与 k3d 本次未重跑**，见 §2.4/§2.5。

### 2.4 control-center（PR #20 记录）

| 命令 | 结果 | 判据 |
|---|---|---|
| 无库 `mvn -f control-center/app/pom.xml test` | Tests run **59** / Failures **0** / Skipped **36** | failures=0；36 skipped 全是 PG IT（未置 `CC_IT_PG=1`），跳过 ≠ 失败 |
| 真 PG `-Dtest=ReportSamplesTest,ReportIdempotencyTest,ReportCursorTest -DargLine="-DCC_IT_PG=1 ..."` | Tests run **13** / Failures **0** / Skipped **0** | 真库下 skipped=0，样本/游标/幂等用例全部实跑 |
| `ReportSamplesTest`（`control-center/app/src/test/java/dev/train0/cc/control/ReportSamplesTest.java`） | 5 个用例：`samplesAreStoredFieldByField`（:68）、`replayOfIdenticalSamplesIsAllDuplicates`（:96）、`truncatedWindowAndSampleDroppedAggregateRoundTrip`（:116）、`keyHashLengthIsEnforcedByTheSchema`（:137）、`windowNearLongMaxDoesNotOverflowTheRetentionCheck`（:159） | 字段级入库、幂等重放全 duplicates、truncated/sample_dropped 往返、key_hash 32 字节 CHECK、`window_id` 接近 `Long.MAX` 时保留检查不溢出 |
| 迁移 `control-011` | 给 `control.report_sample.key_hash` 加 32 字节 CHECK（report 表迁移是 `control-009`） | 约束由 `keyHashLengthIsEnforcedByTheSchema` 覆盖 |
| `ReportRepository` 溢出安全保留 | `oldestRetained = cursor > 1000 ? cursor - 1000 : 0` | 由 `windowNearLongMaxDoesNotOverflowTheRetentionCheck` 覆盖 |

### 2.5 本地 k3d 端到端（PR #20 记录）

`control-center/scripts/k3d-agent-check.sh`（内部在 `:136` 调 `chain-check.sh`）输出：

```
PASS report_window=8 report=433 report_sample=33 truncated=PASS
```

并记录 `report_sample fields reconcile with report (0 mismatched rows)`。`chain-check.sh` 的 6 步口径：

1. Pod Ready；2. 第一批造流；3. `report_window`/`report`/`report_sample` 三表有行；
4. 引用完整性 0 orphan；5. `report_sample` 字段级对账 0 mismatched；
6. truncated 端到端（短命第二实例，不同 `machine-id`、`--iface lo`、`--max-samples-per-window 1`）。

判据：`report_window ≥ 1`、`report ≥ 1`、`report_sample ≥ 1`、0 orphan、0 mismatched、`truncated=PASS`；
失败时 `chain-check.sh` 非 0 退出并把现场落到 `out/ci/chain/<ts>/`（`out/` 已被仓库 `.gitignore` 忽略，不入库）。

**CI L3（main，E8-5 合入后，2026-12-09 核对）**：`.github/workflows/chain.yml` 在 main 的 `workflow_dispatch` run **48106659294** 全绿——L2 阻断档（四镜像 build → up → smoke → audit）与 L3 报告态档均 success；L3 日志的端到端断言为 `PASS report_window=5 report=423 report_sample=23 truncated=PASS`，并打印 `0 orphan rows` / `0 mismatched rows`。main 的 push 档 run 48100785371、PR #20 的 PR 档 run 48099643522 同样 success。此处数字来自 Actions 日志，不是本次本地重跑。

## 3. 分层门禁

口径按 [`TEST-PLAN.md`](TEST-PLAN.md) §3（L0 纯逻辑 / L1 契约 / L2 进程内管线 / L3 真机 e2e）：

| 层 | 口径 | E8 覆盖 | 最近证据 | 本次重跑 |
|---|---|---|---|---|
| L0 纯逻辑 | 不碰内核/IO 的纯函数 | 样本组装/上限/排序、spool 元数据、epoch 编解码、classify、对账 | §2.3 本次 428 passed / 0 failed（含 E8-3 306、E8-4 lib 142 历史记录） | 是 |
| L1 契约 | ABI/CSV/wire/CLI 参数契约 | `--report-samples`、`--max-samples-per-window`、`--report-max-window-bytes`、`--spool*` 等参数及校验 | 同上；`agent/tests/cli.rs` | 是 |
| L2 进程内管线 | 进程内 mock 控制面/假 store/注入时钟 | 重试矩阵、对账、关闭顺序、批处理、重启续传、磁盘满降级 | 同上；E8-4 integration 18 | 是 |
| L3 真机 e2e | 真机/特权容器/k3d 上报 | 本地 k3d 真机上报（E8-5） | §2.5 PR #20 记录 | 否（本次未本地重跑）；**CI L3 已在 main 实跑 PASS**（run 48106659294，§2.5），含 `truncated=PASS` |

## 4. 已知限制与未验证项

1. **D7 保留策略未实现**：`report_sample` 的保留/清理仍是独立任务（设计 §10 D7，建议口径见 §10.1：按天 TTL 或分区 drop、样本先删/聚合与游标不动、容量监控与告警、D8 放行 checklist）；生产默认开样本（D8）依赖 D7 与容量评估，尚未拍板。
2. **跨 boot 窗口不合并**：`window_id` 用 boot epoch 区分，逻辑上同一窗口跨重启会按两个窗口上报（不冲突、但不合并）。
3. **memory spool 重启即丢**：`--spool memory` 为进程内队列，不跨重启；只有 disk spool 借 `epoch.json` + spool 文件续传。
4. **样本淘汰与设计文本的偏差**：设计 §6.3 写“新→旧、pass→block”，实现是“新→旧、不区分 pass/block”（以 E8-3 实现为准，设计侧回写属文档收尾）。
5. **本次只重跑了 Rust 门禁**：2026-12-09 在 `feat/e8-6-docs` 上 `cargo xtask test --layer all` = 428 passed / 0 failed；control-center（无库/真 PG）与 k3d e2e 未在本次重跑，仍引用 PR #20 记录。
6. **CI L3 已跑，但真机重启未验收**：`chain.yml` 的 L3 是 nightly/手动档，E8-5 合入后 main 的 dispatch/push 档均 success（§2.5，run 48106659294），CI 已覆盖样本上报；仍未验收的是宿主重启导致的 boot epoch 提升（设计 §11）。
7. **极端容量场景未压测**：单窗超 `MAX_WINDOW_WIRE_BYTES`（3_500_000）、超大批次拆分等路径由集成测试覆盖（`agent/tests/batching.rs`、`agent/tests/retry.rs`），未在真机做容量压测。

## 5. SKIP 项

- **`truncated=SKIP`**（`control-center/scripts/chain-check.sh:439`、`:449`）：step6 需要“Pod 可用 + 起短命第二实例”才能制造 truncated 窗口；第二实例起不来或轮询超时，step6 记 `SKIP`，PASS 行照打但 `truncated` 字段不是 `PASS`。语义是**既不是通过也不是失败**——表示 E8-5 的 truncated 端到端未被验证，引用该输出时不得当作 PASS。
- **整段 SKIP**（`control-center/scripts/k3d-agent-check.sh:140`）：`probe-agent` Pod 未运行时整段 `chain-check` 记 SKIP 而非失败；同理不得作为 E8-5 证据。
- 处理：在 Pod Ready 的环境（本地 k3d，或 CI L3 的 nightly/dispatch）重跑，看到 `truncated=PASS` 才算覆盖。

## 6. 证据索引

| 内容 | 位置 |
|---|---|
| 验收口径 | [`../docs/design/E8-sample-reporting-plan.md`](../docs/design/E8-sample-reporting-plan.md) §9 |
| 窗口号与 legacy 窗口契约 | [`../docs/Control-Agent-API-v1.md`](../docs/Control-Agent-API-v1.md) §5.5.1（:559-565） |
| E8-1 提交 | PR #13、`f7d151c` |
| E8-2 + E8-3 提交 | PR #18、`dd746f9`（squash） |
| E8-4 提交 | PR #19、`19fc198` |
| E8-5 提交 | PR #20、`74394a4` |
| 用例清单 | [`TEST-PLAN.md`](TEST-PLAN.md) §5.7 |
| Rust 单元测试 | `agent/src/report.rs`、`agent/src/spool.rs`、`agent/src/epoch.rs`、`agent/src/client/classify.rs`、`agent/src/reconcile.rs` |
| Rust 集成测试 | `agent/tests/{boot_epoch,offline,disk_full,restart,reconcile,retry,shutdown,batching,cli,happy}.rs` |
| 控制面接收测试 | `control-center/app/src/test/java/dev/train0/cc/control/ReportSamplesTest.java:68,96,116,137,159` |
| 端到端验收脚本 | `control-center/scripts/chain-check.sh:468`（PASS 行）、`:430-447`（step6）；`control-center/scripts/k3d-agent-check.sh:136`（调 chain-check）、`:140`（Pod 不在时 SKIP） |
| ADR 索引 | [`../docs/adr/README.md`](../docs/adr/README.md)（0016、0017） |
| 运行产物 | `out/ci/chain/<ts>/`（由 [`../.gitignore`](../.gitignore) 的 `out/` 忽略，不入库） |

## 附录：现场复现命令

```bash
# 1) Rust 分层门禁（容器 aya-dev；宿主无 Rust 工具链）
docker compose exec aya-dev bash -lc 'cd /workspace/probe && cargo xtask test --layer all'
# 期望：exit 0，failed=0（2026-12-09 本次记录：428 passed / 0 failed，20 个 test target）

# 2) control-center 无库回归
mvn -f control-center/app/pom.xml test
# 期望：Failures 0；PG IT 因未置 CC_IT_PG 而 skipped（记录 59/0/36，跳过不是失败）

# 3) control-center 真 PG
mvn -f control-center/app/pom.xml \
  -Dtest=ReportSamplesTest,ReportIdempotencyTest,ReportCursorTest \
  -DargLine="-DCC_IT_PG=1 -DCC_IT_PG_URL=<jdbc:postgresql://...> -DCC_IT_PG_USER=<u> -DCC_IT_PG_PASSWORD=<p>" \
  test
# 期望：Tests run 13, Failures 0, Skipped 0

# 4) 本地 k3d 端到端（需 cc-agents 命名空间/TLS secret/netpol 就绪）
bash control-center/scripts/k3d-agent-check.sh
# 期望：PASS report_window=8 report=433 report_sample=33 truncated=PASS
# 失败时非 0 退出，现场在 out/ci/chain/<ts>/
```
