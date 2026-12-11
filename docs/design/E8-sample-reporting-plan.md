# E8 样本上报（ReportSink 填 WindowReport.samples）实现方案

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：v0.4（2026-12-09；E8-1…E8-5 已合并 main——#13 `f7d151c`、#18 `dd746f9`、#19 `19fc198`、#20 `74394a4`；E8-6 为文档收尾（本分支，PR 待开），设计已按实现回写；待拍板项见 §10）
- 依据：`docs/backlog.md:27`、`docs/Train0-Plan-6x1.md:236-254`、`docs/Control-Agent-API-v1.md` §2.5/§2.6/§2.7/§5.5、`docs/adr/0005-report-tables-and-key-hash.md`、`agent/proto/control.proto:237-294`
- 代码基线（已核对）：`agent/src/report.rs`、`agent/src/agent_loop.rs`、`agent/src/bin/probe-agent.rs`、`probe/src/{sink,pipeline,aggregate,driver}.rs`、`control-center/app/src/main/java/dev/train0/cc/control/...`

## 0. 结论摘要

1. **样本来源**：不做额外抽样。沿用已冻结口径 `Train0-Plan-6x1.md:241`「每 key 每窗口最多 1 条完整五元组样本」，由现有 `SampleDedup` 保证；每窗口硬上限取 ADR-0005 的 1000 条（`adr/0005:9`），超限按优先级截断并置 `truncated=true`。
2. **通道**：在 probe crate 增加第三个 sink 端口 `SampleSink`（不复用 CSV 的 `Sink`），在 `pipeline.rs` 把样本与聚合在**同一窗口关闭点**送出，`ReportSink` 落盘后由 agent 的上报循环经 `ReportWindows` 发送。proto 不改。
3. **本地缓冲从「内存 VecDeque」改为「有界磁盘 spool」**（`ReportQueue` 目前是 `Arc<Mutex<VecDeque>>`，`report.rs:120-126`，进程重启即丢）。没有磁盘缓冲就无法给出「无控制面」和「磁盘满」两个场景的可执行语义。
4. **游标语义保持控制面权威**（`API:557-561`）：只有 `ReportWindowsResponse.last_window_id` 推进删除位点；`GetCursor` 用于启动/重连对账；rejected 窗口逐窗删除，不阻塞后续窗口。
5. **两个必须回答的异常**：
   - **无控制面 / 明确拒绝**：数据面继续 pump，窗口持续 spool；上报按契约 1/2/4s→30s 退避单飞重试；认证类/格式类失败不无限重试，分别「停机保留 spool」与「隔离到 deadletter 并继续」。
   - **磁盘满且最旧记录未上报**：**永不删除最旧未上报聚合**。先丢样本（新窗口优先；实现不区分 pass/block，见 §6.3），仍不够则把**新窗口降级为「缺口墓碑」**（空 `WindowReport` + `truncated=true`，几十字节）；恢复后按序补发，控制面能区分「没流量」与「agent 丢数据」。见 §6.3。

## 1. 范围

**做**

- `WindowReport.samples` 非空，字段满足契约：`key_hash` 32B（Q5，agent 侧算，`API:932`）、`five_tuple`（仅展示）、`ts_offset_ns` 相对窗口起点（`proto:272-279`）。
- 样本选取/截断策略、`truncated` 语义（backlog 要求先定，`backlog:27`）。
- 有界本地 spool + 离线/磁盘满/重启恢复。
- 上报错误分类与游标对账、监控计数。
- Rust 单测（L0）、agent 集成测试（mock）、control-center 样本落库测试、E10 验收脚本补充。

**不做（明确排除）**

- proto/表结构变更（`report_sample` 表已在 `changelog.sql:158-165`）。
- 控制面查询 API/页面（S2-6/S2-7）。
- `report_sample` 的保留/清理任务（必要但独立，见 §10 D7）。
- 采样率、动态采样、样本回放。
- `report` 行的更正路径（服务端是 `on conflict do nothing`，`ReportRepository.java:88-100`）。
- CSV 7 列格式变更。

## 2. 现状与差距

| 环节 | 现状（证据） | 差距 |
|---|---|---|
| 样本出口 | 已由 E8-1 关闭：`probe/src/sink.rs` 的 `ReportSample`/`SampleSink`，pipeline 在窗口关闭点（`report_closed`/`flush_pending`）送出样本，`ReportSink` 实现 `SampleSink` | 已关闭（E8-1，PR #13 / `f7d151c`） |
| 窗口组装 | `report.rs` 的 `write_rows` 已 join 样本并实现确定性选取/截断，`truncated`/`sample_dropped` 已按 D2/D3 置位（E8-2） | 已关闭（E8-2） |
| 写顺序 | pipeline 现在先 samples 后 aggs（`report_closed`/`flush_pending`），`ReportSink` 在窗关闭时一次组装「聚合+样本」 | 已关闭（E8-1） |
| 缓冲 | 已由 E8-3 关闭：`agent/src/spool.rs` 的有界磁盘 spool（`.agg`/`.smp` 两文件、原子 rename + 目录 fsync、配额/样本淘汰/墓碑、启动扫描恢复），`ReportQueue` 已删除 | 已关闭（E8-3） |
| 上报循环 | 已由 E8-3 关闭：独立 `Reporter` task 持 `Arc<dyn Spool>` + 自己的 `Backoff`，主循环只 poll 其 `JoinHandle`，重试/退避不阻塞 pump/心跳/watch；panic 后重启 task 而非退出进程 | 已关闭（E8-3） |
| 游标 | `last_ack` 原子量由 `GetCursor` 初始化并随响应推进；成功响应 `drop_through(last_window_id)`，rejected 逐窗 `delete_window`，`< cursor-1000` 的落后窗口直接删除并记 `gap_windows_total`（E8-3）；完整错误分类/对账与 boot epoch 仍归 E8-4 | 已关闭（E8-4：七类错误分类、不一致对账、boot epoch；见 §3 D9、§6.1/§6.2） |
| 关闭 | `final_report` 在 `attached.shutdown()` 之前（`probe-agent.rs:329-362`），之后 `flush_pending` 写出的窗口永远不会发 | 已关闭（E8-4：`flush_pending` → shutdown → 最终 report，`shutdown.rs` 回归） |
| 控制面 | 已接收 samples 并入库（`AgentControlService.java:291-313`、`ReportRepository.java:102-112`） | 已关闭（E8-5）：`report_sample.key_hash` 32 字节 CHECK（changelog `control-011`）+ 字段级对账；保留策略仍为独立任务（§10 D7） |
| 验收 | `ReportIdempotencyTest.java:60-84` 只断言 1 条 sample | 已关闭（E8-5）：`ReportSamplesTest` 覆盖入库/重放/墓碑，k3d 实跑字段级对账 0 mismatched（§8） |

## 3. 设计决策（建议冻结）

| ID | 决策 | 建议值/行为 | 理由 |
|---|---|---|---|
| D1 | 样本选取 | 不做概率抽样；每 `(window_id, AggKey)` 1 条，保留窗口内首包；窗口上限 `MAX_SAMPLES_PER_WINDOW=1000`（ADR-0005:9）；超出按「block 优先、再按 key_hash 升序」截断 | 与已冻结计划一致；确定性便于测试与复算 |
| D2 | 截断 | 单窗口线上字节预算 `MAX_WINDOW_WIRE_BYTES=3.5 MiB`（4 MiB 上限留余量）；窗口内先保聚合再配样本；任何行被略去 → `WindowReport.truncated=true`；聚合被略去的 key 其样本一并丢弃，保证 key 不自相矛盾 | `truncated` 已定义为「为塞进批上限截断」（`proto:252-253`），需在契约里写明「聚合或样本任一被略去」 |
| D3 | `sample_dropped` / `degraded` | **`sample_dropped` = 该 key 的样本缺失（任何原因：ringbuf 满、userspace 丢、spool 淘汰、批截断）**；`degraded` 只表示分类降级，不用于样本丢失 | 计划 `Train0:243` 让背压丢 pass 样本置 `degraded`，与 `proto:268-269` 和 kernel `AggValue` 语义冲突；统一到 `sample_dropped` 更可解释 |
| D4 | spool | 磁盘、有界、每窗口两文件（`.agg` 元数据+聚合，`.smp` 样本）；`.smp` 可单独淘汰（O(1) unlink）；提交点 = `.agg` 的 tmp+rename+目录 fsync | 磁盘满时样本淘汰不能重写整个窗口；崩溃安全 |
| D5 | 溢出策略 | 默认「保护最旧未上报」：满时先淘汰样本（新→旧，实现不区分 pass/block），仍不够再**把新窗口降级为墓碑**，绝不删最旧聚合；可选 `--spool-overflow=drop-oldest` 显式选择牺牲旧数据 | 删头会让游标跳变且服务端 `window_too_old` 使旧数据永不可补；删尾只丢最新，保留连续可补发前缀 |
| D6 | 游标 | 控制面权威；启动/重连先 `GetCursor`；响应 `last_window_id` 推进删除；`rejected_windows` 逐窗删除并记缺口；`accepted+duplicates+rejected != n` 记告警但不越权删除 | `API:547,561`、`ReportRepository.java:114-141` |
| D7 | 上报与数据面解耦 | 独立 `Reporter` task（own client handle + spool handle），主循环继续 heartbeat/config/pump；或 `main_loop` 内 select 发送 future 与 pump 定时器 | 现有 `send_batch().await` 离线重试时阻塞 pump（30s 退避一次） |
| D8 | `INTERNAL` 可重试性 | 视为可重试；**落地为**：`Reporter` 对 `INTERNAL` 最多重试 5 次（`MAX_INTERNAL_ATTEMPTS=5`），仍失败则 hold 30s 后继续留在 spool、下一轮再试，**不进 deadletter**；`UNKNOWN` 才在 3 次后 deadletter（`agent/src/agent_loop.rs:77-88`）。并提议契约 §12 增补 `INTERNAL` 或服务端返回 `x-retry-after-ms` | 服务端 DB 故障映射 `INTERNAL/server.error`（`AgentErrorHandler.java:29-53`）；按现契约直接 deadletter 会把 DB 重启变成数据丢失 |
| D9 | boot epoch | **已拍板，E8-4 实现**：`window_id = boot_epoch << 40 \| mono_window`（契约 §5.5.1），epoch 24 位、mono 40 位，`1 <= boot_epoch <= 2^23-1`（保证 wire ≤ 2^63-1）。epoch 原子持久化在 `<state-dir>/epoch.json`（默认 `/var/lib/probe-agent/`，**与 spool 目录分开**，否则运维清 spool 会重置 epoch）。启动规则：同 `os_boot_id` + 同 machine_id 复用；异 boot/首次启动 → `max(state.epoch, cursor>>40, spool_max_epoch)+1`；离线且无 state 但 spool 非空 → `spool_max_epoch+1`；state 与 spool 都空且离线 → fail-closed 并提示恢复 state 或联网；epoch 在 attach/首窗口前落盘，写失败 fail-closed，超过上限拒绝启动。`Register.boot_id` 仍每次进程随机（日志串联），spool header 的 `boot_hash` 改由 `os_boot_id` 派生（同开机重启可续传）。E8-3 遗留 `epoch=0` 按「认领」：`0<window_id<2^40` 以裸 mono id 发送，`window_id==0` 或 `>=2^40` 隔离到 `quarantine/`；`--spool-legacy=claim\|quarantine`（默认 claim）。 | 否则宿主重启回零 → `window_too_old` 全拒；控制面 `report_window` PK 仍 `bigint` 无需改表，SPA/JSON 超过 2^53 按字符串处理 |

## 4. 文件级改动

### 4.1 probe crate（数据面）

| 文件 | 改动 |
|---|---|
| `probe/src/sink.rs` | 新增 `pub struct ReportSample { window_id: u64, key_hash: [u8;32], ts_offset_ns: u64, five_tuple: String, block: bool }`；新增 `pub trait SampleSink { fn write_report_samples(&mut self, samples: &[ReportSample]) -> Result<()>; }`；新增 `format_protocol(u8)->&'static str` 与 `format_five_tuple(&Event)->String`（IPv4 `a.b.c.d:p`，IPv6 `[..]:p`，`->` 连接，协议小写，长度上限 128，超长截断加 `…`） |
| `probe/src/pipeline.rs` | `Session::new` 增加 `Option<Box<dyn SampleSink + Send>>`；`write_samples` 在 `Event::from_abi` 后计算 `AggKey::from_sample(raw, config)`（`:404` 同源）与 `key_hash`、`ts_offset_ns = raw.ts_ns - window_start_ns(raw.window_id, config.window_ns)`（`aggregate.rs:347-349`），喂给 `SampleSink`；**把 `write_samples` 调到 `write_aggs` 之前**（`:234-240`、`:280-290`） |
| `probe/src/driver.rs` | `Probe::attach` 增加 sample sink 参数并透传 `Session`（`:129-169`）；`probe/src/bin/probe.rs` 与 `tests` 传 `None` |
| `probe/src/aggregate.rs` | 不改语义；`SampleDedup::take_closed/take_all`（`:291-317`）保留，`ReportSample` 由 `raw.window_id` 恢复窗口号 |

说明：样本通道不复用 `Sink`，避免 CSV 与上报互相绑定；`--csv-dir` 与上报可同时启用（两个端口各自收数据）。

### 4.2 agent crate（控制面客户端）

| 文件 | 改动 |
|---|---|
| `agent/src/report.rs` | `ReportSink`：持有 `Arc<Mutex<SampleStash>>`（窗口→样本，仅存活到同窗口聚合到达）；`impl SampleSink`（handle 版）把样本放进 stash；`impl AggSink::write_rows` 组装 window 时从 stash 取样本、套用 D1/D2 的选取与截断、置 `truncated`/`sample_dropped`，把窗口写入 spool；删除 `pop_batch` 的「整窗丢弃」逻辑（`:187-195`），改为截断；`flush()` 落 spool 的 fsync |
| `agent/src/spool.rs`（新） | `Spool`：窗口文件布局、原子写、目录 fsync、配额、样本淘汰、墓碑、启动扫描/恢复、`delete_through(cursor)`、`oldest_batch(MAX_WINDOWS, MAX_BYTES)`、`stats()`；`MemorySpool` 供单测/无盘模式；E8-4：header `epoch` 存 `boot_epoch<<40 \| mono_window`、`boot_hash` 改由 `os_boot_id` 派生、`open` 接收 os_boot_id+epoch、scan 按 §3 D9 认领遗留窗口、索引/文件名跨 epoch 统一用 wire id（展示/计算时间时 mask 出 mono） |
| `agent/src/agent_loop.rs` | 新增 `Reporter`（或改造 `main_loop`）：从 spool 取批 → 发送 → 按响应删除/清 rejected → 错误分类与退避；`send_batch` 的账户核对（`:845-856`）保留；去掉 `send_batch().await` 对 pump 的阻塞（`:739-740`）；`GetCursor` 后 `spool.drop_through`；关闭顺序改为 flush→final report→spool 保留 |
| `agent/src/client/*` | `ReportWindows` 错误分类器：`Retryable` / `BatchTooLarge` / `Malformed` / `AuthFatal` / `Internal` / `Unknown`；保留 `x-retry-after-ms`（`tonic.rs`/`backoff.rs` 现成） |
| `agent/src/bin/probe-agent.rs` | `build_sinks`（`:375-404`）改为「始终构造 ReportSink + SampleSink；`--csv-dir` 只是额外 CSV sink」；新参数见 §4.4；`state-dir` 默认 `/var/lib/probe-agent`（`:104-110`）下建 `spool/`；E8-4 启动顺序：读 `/proc/sys/kernel/random/boot_id` → 读写 `<state-dir>/epoch.json` → 打开 spool（随机 boot_id 只给 Register/日志，不当作 spool 身份） |
| `agent/src/clock.rs` | 不改；窗口对齐仍用 monotonic（`window_id`） |

### 4.3 control-center（最小改动，E8 验收需要）

- `ReportRepository.java`/`changelog.sql`：给 `report_sample.key_hash` 补 `CHECK (octet_length=32)`（与 `report` 一致，`changelog.sql:143-157`），`five_tuple` 长度上限由 agent 保证；新增/补充样本行为测试。
- 新增 `ReportSamplesTest`：samples 随窗口入库；重放不新增行；`truncated`/`sample_dropped` 回读；空窗口（墓碑）写 `report_window` 且 `row_count=0`（`ReportCursorTest.java:83-97` 已覆盖空窗游标）。
- `report_sample` 保留策略：独立任务（§10 D7）。
- 契约文档补 `truncated`/`sample_dropped` 语义（`API` §5.5、`proto` 注释）。

### 4.4 新参数（默认值可按部署调）

| 参数 | 默认 | 说明 |
|---|---|---|
| `--state-dir` | `/var/lib/probe-agent`（`PROBE_AGENT_STATE_DIR`） | state 根：`applied.json`、`epoch.json`、默认 `spool/`；清空它等于丢 epoch，须停机备份 |
| `--spool=disk\|memory` | disk（`PROBE_AGENT_SPOOL`） | memory = 有界内存队列，声明易失；磁盘 spool 打不开时不会静默降级 |
| `--report-samples=on\|off` | on | off = 退化为只报聚合（现行为） |
| `--spool-dir` | `<state-dir>/spool` | 磁盘 spool |
| `--spool-max-bytes` | 256 MiB | 窗口文件总配额 |
| `--spool-max-windows` | 8640（24h@10s） | 窗口数上限；同时受字节配额约束 |
| `--spool-reserve-bytes` | 64 MiB | 卷剩余空间低于此值进入压力模式；含墓碑预留（~0.4 MiB/24h） |
| `--spool-overflow=drop-newest\|drop-oldest` | drop-newest | 见 D5 |
| `--spool-legacy=claim\|quarantine` | claim | spool 里 `epoch=0` 的 E8-3 遗留窗口：claim=按裸 mono id 认领发送；quarantine=移入 `quarantine/`（见 §3 D9） |
| `--max-samples-per-window` | 1000 | D1 |
| `--report-max-window-bytes` | 3_500_000 | D2 |

## 5. 数据流与状态机

```
eBPF ringbuf ──> pipeline::ingest(去重/首包)
                     │ window 关闭 (report_closed)
                     ├─> write_samples ──> SampleSink ──> ReportSink(sample stash)
                     └─> write_aggs    ──> ReportSink(AggSink) ──> 合并+截断 ──> spool
                                                                  │
                            Reporter task: oldest_batch ──> ReportWindows ──> resp
                                                                  │
                                     last_window_id ──> spool.delete_through ──> 空间释放
```

| 状态 | 进入条件 | 行为 | 退出 |
|---|---|---|---|
| `Live` | 正常发送 | 每窗落盘后立即上报；成功即删 | 发送连续失败 → `Offline` |
| `Offline` | `UNAVAILABLE`/`DEADLINE_EXCEEDED` 等 | 退避 1/2/4s…30s 单飞重试；数据面不停；spool 增长 | 成功 → `Recovering`；认证类 → `Halted` |
| `Pressure` | `statvfs` 剩余 < reserve | 先淘汰样本（新→旧，不区分 pass/block，见 §6.3），窗口照常落盘 | 空间恢复 → `Live` |
| `Full` | 聚合也写不下 | 新窗口写墓碑（`truncated=true`，无行）；不删最旧；上报恢复即退出 | ack 删除后空间释放 → `Recovering` |
| `Recovering` | 从 Offline/Full 恢复 | 按窗口序补发；每成功一批删一批 | backlog 清空 → `Live` |
| `Halted` | 认证/吊销/身份不符 | 停止上报，保留 spool，数据面照常，非 0 退出（契约 §5.3） | 需人工/重启 |

## 6. 异常行为（核心）

### 6.1 异常一：没有网络可达的控制面

**触发**：TCP/TLS 连接失败、`UNAVAILABLE`、`DEADLINE_EXCEEDED`（netpol、控制面 Pod 未起、DNS）。

**行为**

1. 数据面不受影响：`pump()` 继续按 200ms 节奏 drain ringbuf；窗口照常关闭、样本照常去重、`ReportSink` 照常落盘。上报在独立 task，不占用 pump。
2. 上报单飞 + 契约退避（`API:103`：1/2/4s，上限 30s，无最大次数）；`x-retry-after-ms` 取 max。**不 panic、不退出、不丢 spool**。
3. 游标不前进（本来也没有 ack）；spool 成为唯一进度来源。`pending_reports`（`proto:129-134`）由 spool 窗口数填充。
4. **容量**：默认 8640 窗/256 MiB；按「每窗 1k key + 1k sample ≈ 150 KB」估算，字节配额约约束到 ~1700 窗（≈4.7h@10s），窗口配额 24h。哪个先到用哪个。
5. 恢复：`GetCursor` 对账（服务端可能已有一部分，重复是安全的）→ `drop_through(cursor)` → 旧→新按 1000 窗/4 MiB 合批补发。24h backlog ≈ 9 个满批，即使每批 10s deadline 也在分钟级追平。
6. 无数据丢失（在配额内）；超出配额的窗口按 §6.3 降级为墓碑，**可显式看到缺口**。

**不重试/不同路径的失败**

- `UNAUTHENTICATED`/`PERMISSION_DENIED`/`FAILED_PRECONDITION(agent.revoked)`：不停机重试（避免日志风暴与无效连接），进入 `Halted`：保留 spool、数据面继续、非 0 退出（`API:516`）。证书轮换需重启。
- `INTERNAL/server.error`：按 D8 有限重试（上限后继续 spool），不丢数据、不 deadletter。
- 连接成功但协议错（`UNIMPLEMENTED` for ReportWindows）：视为版本不匹配，`Halted` + CRIT 日志。

**观测**：`report_retries_total{class}`、`spool_windows`、`spool_bytes`、`oldest_window_id`、`last_ack_window_id`；日志限速（每状态变化 1 条 + 每 60s 1 条汇总）。

### 6.2 异常一附：控制面明确拒绝

| 控制面响应 | 分类 | agent 行为 | 数据影响 |
|---|---|---|---|
| `RESOURCE_EXHAUSTED` + `report.batch_too_large`（>1000 窗/4 MiB，`AgentControlService.java:223-227`） | 拆批重试 | 对半拆批（先按窗口数，再按字节）；尊重 retry-after | 无（正常防呆，不应发生） |
| `RESOURCE_EXHAUSTED` + `request.too_large`（codec 4 MiB） | 拆批重试 | 同上；并检查单窗是否超 D2 预算 | 无 |
| `INVALID_ARGUMENT` + `report.malformed`（窗口不严格递增/`window_id=0`/`window_ms=0`，`AgentControlService.java:279-289`） | 不可重试 | 整批送 `deadletter/`（有界，默认 32 MiB），继续下一批；CRIT + 计数器；不阻塞后续窗口 | 该批窗口数据丢失（本地保留可人工捞） |
| `rejected_windows[] = report.window_too_old`（`window_id+1000<cursor`，`ReportRepository.java:73-76`） | 逐窗跳过 | 只删这些窗口，游标照 `last_window_id` 前进，记 `gap_windows_total` | 该窗口永久缺失（记日志/计数） |
| `FAILED_PRECONDITION(agent.revoked)` / `PERMISSION_DENIED(agent.identity_mismatch)` | 致命 | `Halted`：停止上报、保留 spool、非 0 退出 | 不丢，待人工 |
| `UNAUTHENTICATED`（证书过期/缺失） | 致命（需重启） | 同上 | 不丢 |
| `DEADLINE_EXCEEDED` | 可重试 | 退避重试；服务端可能已提交 → 重放是 duplicates | 无 |
| `INTERNAL/server.error` | 有限可重试（D8） | 见 §6.1 | 无 |
| 任一响应但 `accepted+duplicates+rejected != 提交窗口数` | 协议异常 | WARN + `response_mismatch_total`；只按 `last_window_id` 删除；剩余下一轮重发（幂等） | 无 |
| per-window 未知 `error_code` | 未知 | 不删、不无限重试：最多重试 3 次后 `deadletter/` | 该窗口丢失 |

### 6.3 异常二：本地空间不足，且保有的最旧记录尚未上报

这是必须钉死语义的场景。**不变量**：

- **I1**：`window_id <= 已 ack 游标` 的文件可以删；**大于游标的聚合文件永不因空间不足被删除**。
- **I2**：样本是可丢的辅助数据；聚合/窗口元数据是主数据。
- **I3**：每一次丢失必须有计数；窗口级丢行必须可被控制面看见（`truncated=true` 墓碑）。
- **I4**：顺序不变：spool 永远按 `window_id` 升序发送；绝不跳发新窗口（跳发会导致服务端游标前跳，旧窗口 `window_too_old` 永不可补）。

**分级处理（窗口关闭时按顺序尝试）**

```
admit(window):
  1. 若 free < reserve 或超配额：
       evict_samples(newest → oldest)   # 只 unlink 整份 .smp，O(1)；实现不区分 pass/block
       若仍不够 → 2
  2. 写 .smp 失败/超样本配额：
       丢本窗全部样本，在 .agg 中逐 key 置 sample_dropped=1；重试
  3. 写 .agg 失败（ENOSPC 或超配额）：
       改写「墓碑」：WindowReport{window_id, window_ms, complete, truncated=true,
                                  aggregates:[], samples:[]}
       # 几十字节，从 tombstone 预留区支出
  4. 连墓碑都写不下（极端）：
       整窗丢弃 + spool_dropped_unrecorded_total++ + CRIT；控制面将看到 window_id 跳号
```

**关键行为说明**

1. **最旧未上报的聚合记录保留**：它的 `.agg` 已经落盘，读/发送都不需要额外空间；控制面恢复后按序补发。磁盘再满也不会动它。
2. **新数据让路**：新窗口要么只保留聚合（丢样本），要么变成墓碑（丢聚合、保留窗口号与 `truncated` 标记），要么在最极端时整窗丢弃并计数。**不会**因为「要写新窗口」去删旧窗口——那会造成无法恢复的头部空洞。
3. **样本淘汰顺序：新→旧，不区分 pass/block**（E8-3 实现取舍；设计原拟「新→旧、pass→block」未落地——`.smp` 是窗口级整文件，无法按行只删 pass 样本，且按发送顺序旧→新先淘汰新窗口已能最大化「实际送达」的证据量）。被淘汰窗口的聚合行在发送时置 `sample_dropped=true`（D3）。
4. **恢复**：上报成功 → `last_window_id` 前进 → 删除 ≤ 游标的窗口文件（含墓碑）→ 空间释放 → 退出 `Full`，下个窗口按正常路径落盘；墓碑补发让控制面看到缺口，而不是静默缺窗。
5. **可区分性**：控制面侧 `report_window.truncated=true ∧ row_count=0` = agent 明确告知「此窗口数据被丢」；`row_count=0 ∧ truncated=false` = 真没流量（ADR-0005:25-27 的意图）。
6. **ENOSPC 的竞态**：预检查（`statvfs`）之后仍可能 ENOSPC（其他进程/日志写入）。写文件用 `tmp + write_all + fsync + rename + fsync(dir)`，任何一步 ENOSPC → 清理 tmp、按上面分级降级、**不删旧文件**；退避 1s 再接受下一个窗口，避免打满日志/syscall。
7. **CSV 同时失败**：CSV sink 包成 best-effort（错误计数 + WARN，不上抛），否则可选 CSV 的磁盘失败会连带杀死上报管线。
8. **只读/不可写 spool 目录**：启动时写探测文件失败 → 明确报错退出（默认），或显式 `--spool=memory` 走有界内存队列（声明为易失）。

### 6.4 其他常见异常（假想）

| # | 异常 | 行为 | 数据影响 / 恢复 |
|---|---|---|---|
| 1 | **进程被 kill -9 / 崩溃** | 已 rename+fsync 的窗口保留；未提交窗口丢失；启动扫描清 tmp/孤儿 `.smp`，按 `(epoch, boot_hash)` 检查后补发（同 epoch 同 boot_hash 才续传；遗留 `epoch=0` 按 D9 认领） | 最多丢当前窗口；重发是 duplicates，安全 |
| 2 | **宿主重启，`window_id` 回零** | 由 D9 boot epoch 解决：`window_id_wire = epoch<<40 \| mono`，epoch 存 `<state-dir>/epoch.json`（原子写，独立于 spool 目录）。异 `os_boot_id` 或 machine_id 变化 → epoch+1；新窗口号必然大于游标，不再 `window_too_old`。控制面保留「落后超 1000 拒绝」作为防御（比较写成溢出安全形式）。state 丢失且离线时 fail-closed（见 #19/#21），不静默把整段数据变成 `window_too_old`。 | 无丢失：上一开机 backlog 按旧 epoch 补发；误清 state 时最多多一个 epoch（无害，单调性保持） |
| 3 | **证书过期/被吊销/CN 不符** | `Halted`：停止上报、保留 spool、非 0 退出；数据面继续 | 恢复需换证书重启；spool 在 |
| 4 | **控制面 DB 故障（INTERNAL）** | 有限重试（D8），不丢 | DB 恢复后补发 |
| 5 | **响应丢失但服务端已提交**（超时/断连） | 重发 → duplicates；游标从响应/GetCursor 拿 | 无 |
| 6 | **GetCursor 远大于本地最小窗口**（machine_id 复用、状态丢失、D6） | `spool.drop_through(cursor)`；对 `< cursor-1000` 的直接删并记缺口 | 旧窗口丢失（本来也送不进去） |
| 7 | **GetCursor 偏小**（DB 回滚/恢复） | 正常补发；控制面按 upsert 幂等处理 | 无 |
| 8 | **单窗口 > 4 MiB** | 按 D2 截断（保聚合优先、样本从 1000 上限往下减），`truncated=true`；绝不整窗丢弃 | 窗口内部分行丢失但可见 |
| 9 | **窗口内样本与聚合不一致** | 样本 key 不在本窗聚合集合 → 丢样本；聚合缺样本 → `sample_dropped` | 无脏数据 |
| 10 | **配置在窗口中途变更（window_ms 变化）** | 旧窗口先 `flush_pending` 再 `set_config`（现有约束，`pipeline.rs:256-265`）；spool 内窗口自带 `window_ms`；顺带修复 `ReportSink.window_ns` 不随配置更新的现存缺陷 | 边界窗口可能 `complete=false`，数据不重开 |
| 11 | **离线期间 ringbuf 溢出** | pump 不阻塞后由内核置 `sample_dropped=1`；聚合 count 不受影响 | 样本少、聚合全 |
| 12 | **样本风暴（每窗 >1000 key）** | 按 D1 截断（block 优先 + key_hash 升序），`truncated=true` | 样本有损、聚合完整 |
| 13 | **同一 machine_id 双实例（D6）** | Register 冲突/`agent.identity_mismatch`；要求显式 `PROBE_AGENT_MACHINE_ID`；拒绝双实例同时 replay spool | 避免两台机互相覆盖游标 |
| 14 | **spool 文件损坏（位翻转/半写）** | 启动时逐文件 decode 校验；坏文件移入 `deadletter/`（有界，超限删最旧 deadletter）；记缺口 | 该窗口丢失，其余不受阻 |
| 15 | **优雅关闭（SIGTERM）** | 5s 预算：`flush_pending()`（现顺序有 bug，见 §2）→ 一次 `complete=false` 的最终上报（2s deadline，不重试）→ 退出；未发完的留在 spool | 下次启动补发 |
| 16 | **客户端时钟跳变/NTP** | 窗口对齐用 mono，不受影响；`window_start` 仅展示可能偏；`server_time` 只做日志 | 无 |
| 17 | **控制面 4 MiB 收包上限余量** | 单窗 3.5 MiB + 批 4 MiB 双约束；发送前用 `encoded_len` 再核 | 无 |
| 18 | **deadletter/ 撑满磁盘** | deadletter 独立小配额（32 MiB），超限删最旧；不影响主 spool | 仅影响人工排查 |
| 19 | **spool 目录被运维清空/换盘** | 启动扫描为空 → WARN "backlog lost by operator?"；**不重置 epoch**（epoch 在 state-dir），窗口号继续递增，从 `GetCursor+1` 继续，不会因清 spool 引发 `window_too_old`。运行中被清：发送时读取失败按「该窗口已丢」移出索引并计数（与读损坏分开），建议重启 agent 让 scan 状态收敛。`quarantine/`/`deadletter/` 随目录消失（排障证据丢失）。 | 旧 backlog 丢失（人为）；上报连续性保持 |
| 20 | **上报 task 崩溃** | `Reporter` 内部 panic 边界：error 返回主循环，重启 task 不退出进程；spool 是真相来源 | 无 |
| 21 | **state-dir 的 `epoch.json` 丢失/损坏** | 解析失败按缺失处理（WARN），启动按「首次启动」规则重算：在线用 `GetCursor` 派生 `+1`，离线用 `spool_max_epoch+1`；两者都无 → fail-closed 退出并提示恢复 state 或联网。epoch 文件 `tmp+fsync+rename+fsync(dir)` 原子写，写失败 fail-closed。 | 最多多一个 epoch（无害）；不会静默覆盖旧数据 |

## 7. 容量与性能

- 单窗口最坏：1000 聚合（~55 B/条）+ 1000 样本（~100 B/条）+ 头 ≈ 160 KB；D2 上限 3.5 MiB 只在极端 key 爆炸时生效。
- 落盘：每 10s 一次 `.smp`+`.agg` fsync（毫秒级），在 pump（200ms 周期）内可接受；若实测影响 draining，改为「内存交接 + 独立 writer thread」（预留演进点）。
- 服务端存储：8.64M 样本/天/agent（1k key/window、10s 窗）≈ 1.3 GB/天 + 索引；**上线前必须有保留策略**（§10 D7），否则 E8 一开就是存储风险。
- 恢复吞吐：1000 窗/批 → 24h backlog ≈ 9 批。

## 8. 测试与验收

**Rust L0（`cargo xtask test --layer l0`，`agent --lib`）**

- `report.rs`（18 个单测）：`write_rows` 合并样本后 `samples` 非空、`key_hash` 与 aggregate 一致、`ts_offset_ns` 落在 `[0, window_ns)`、每 key 1 条；超 1000 截断且 `truncated=true`、被丢样本的聚合 `sample_dropped=true`（`more_than_max_samples_are_truncated_deterministically`，`report.rs:1023`）；单窗超字节预算不再整窗丢（`an_oversized_window_is_truncated_not_dropped`，`report.rs:851`，替换旧的 `report.rs:310` 用例）。**PASS**（E8-2 合并门 `cargo xtask test --layer all`；PR #18 记录 306 passed / 17 suites）。
- `spool.rs`（24 个单测）：原子提交/启动扫描/`delete_through`；字节与窗口配额；样本淘汰顺序（新→旧，**不区分 pass/block**，`spool.rs:1924`）；配额耗尽 → 墓碑（`spool.rs:1819`）；墓碑发送；损坏文件隔离（`spool.rs:2102`）；boot 不一致隔离（`spool.rs:2139`）；tmp 清理。**PASS**（同一 #18 门禁）。
- `epoch.rs`（19 个）/ `client/classify.rs`（16 个）/ `reconcile.rs`（5 个）：wire 编码与掩码、epoch 上限与 fail-closed、七类错误分类、不一致对账。用例随 E8-4 入库（#19）；E8-6 收尾时全层门禁重跑覆盖（428 passed / 0 failed，见 `verification/REPORT-e8.md` §2.3）。
- `probe` crate：`write_samples` 先于 `write_aggs`、`SampleSink` 收到正确 `(window_id,key_hash,ts_offset,five_tuple)`、CSV 行为不变——随 E8-1 入库（#13），本表不重复计数。

**agent 集成（mock，`cargo test -p agent --tests`）**

- `happy.rs`：`samples` 非空且与 aggregates 的 `key_hash` 对上；无样本 key / 整窗无样本置 `sample_dropped`（`happy.rs:161-239`）。**PASS**（#18 门禁）。
- `offline.rs`：`UNAVAILABLE` 重试后成功、spool 不丢、恢复后按窗号升序补发、duplicates 计数（`offline.rs:130/205/245`）。**PASS**（#18 门禁）。
- `retry.rs`（原计划的 `reject.rs` 并入此处）：`report.malformed` → deadletter 且下一窗口继续（:305）、`batch_too_large` → 拆批重发（:338）、`UNKNOWN` 3 次后 deadletter（:390）、`INTERNAL` 5 次后留 spool 不 deadletter（:260）。随 E8-4 入库（#19）；E8-6 全层门禁重跑覆盖。
- `disk_full.rs`：`--spool-max-bytes` 极小 → 旧窗保留、新窗墓碑、恢复后补发、样本先于聚合淘汰（`disk_full.rs:159/244/311`）。**PASS**（#18 门禁）。
- `restart.rs`：同一 spool 目录二次启动 → 先 `GetCursor`、再补发、不重复插入（`restart.rs:185/264/300`）。**PASS**（#18 门禁）。
- `boot_epoch.rs`：遗留窗口 claim/quarantine、跨 boot 隔离、state 丢失从 spool header 恢复、无 state 且无游标 fail-closed、epoch 不超上限。随 E8-4 入库（#19）；E8-6 全层门禁重跑覆盖。

**control-center**

- `ReportSamplesTest`（`control-center/app/src/test/java/dev/train0/cc/control/ReportSamplesTest.java`）：samples 逐字段入库（:68）、重放幂等、`truncated`/`sample_dropped` 往返、32B `key_hash` CHECK（changelog `control-011`）、长窗口号不溢出保留检查（:159）。**PASS**：真 PG 实跑 `mvn -Dtest=ReportSamplesTest,ReportIdempotencyTest,ReportCursorTest -DargLine="-DCC_IT_PG=1 ..."` → Tests run 13, Failures 0, Skipped 0（PR #20 记录）。
- 无 PG 的 `mvn test`：59 run / 0 fail / 36 skipped——跳过的是 PG IT，不是失败。
- 空墓碑窗口游标前进由既有 `ReportCursorTest.java:83-97` 覆盖。

**E10（真机链路）**

- 本地 k3d 实跑（`control-center/scripts/k3d-agent-check.sh`）：`PASS report_window=8 report=433 report_sample=33 truncated=PASS`；step5 `report_sample fields reconcile with report (0 mismatched rows)`（`chain-check.sh:323`）。**PASS（本地一次运行）**。
- step6 在第二个短命实例不可用时输出 `truncated=SKIP`（`chain-check.sh:95-96`），不伪造 PASS。
- **CI L3 已验证**：E8-5 合入后 main 的 `workflow_dispatch` run 48106659294 全绿，L3 输出 `PASS report_window=5 report=423 report_sample=23 truncated=PASS`（0 orphan / 0 mismatched；PR #20 档 48099643522 亦 success），CI 已覆盖样本上报。
- **未验证**：真机重启（boot epoch 提升）验收仍需在 E10 回归补一次。

**门禁**：`cargo xtask test --layer all` 在 E8-2/E8-3 合并门记录为 306 passed / 17 suites（PR #18）；E8-4（#19）/E8-5（#20）之后由 E8-6 收尾时重跑：2026-12-09 `cargo xtask test --layer all` = 428 passed / 0 failed（20 个 test target），明细见 `verification/REPORT-e8.md` §2.3。Rust 侧 `report.rs`/`spool.rs` 的 ENOSPC 用配额模拟，不依赖真磁盘满。

## 9. 交付顺序与状态

| 切片 | PR | main 上的 commit | 内容 | 状态 |
|---|---|---|---|---|
| E8-1 | #13 | `f7d151c` | 样本端口 + `WindowReport.samples` + L0/agent 测试 | 已合并 |
| E8-2 | #18 | `dd746f9`（squash） | 选取/截断/`truncated`/`sample_dropped`，替换整窗丢弃 | 已合并（与 E8-3 同一 PR） |
| E8-3 | #18 | `dd746f9`（squash） | 磁盘 spool + 原子提交 + 配额 + 恢复 + 墓碑 + `Reporter` 解耦 | 已合并（合并门 306 passed / 17 suites） |
| E8-4 | #19 | `19fc198` | 错误分类矩阵、游标对账、关闭顺序、boot epoch（§3 D9、ADR-0016） | 已合并 |
| E8-5 | #20 | `74394a4` | 控制面样本测试 + 32B CHECK 迁移 + E10 验收脚本 | 已合并（真 PG 13 run；本地 k3d 与 CI L3 均实跑 PASS，见 §8） |
| E8-6 | 本分支（PR 待开） | 文档收尾提交 | 文档收尾（本计划 v0.4、ADR-0016/0017、契约 §5.5 引用） | 已完成，仅文档（待合并） |

**进度**：E8-1…E8-5 均已合入 `main`，样本上报链路已在本地 k3d 与 CI L3 打通（§8；CI run 48106659294）；E8-6 只做文档收敛，不改代码/契约。原 v0.3 的「E8-2 提交 `868a3d8`」是分支内旧提交，合入 main 时被 squash 为 `dd746f9`（PR #18）；「E8-4 实现未开始、E8-5/E8-6 未开始」的说法作废。

## 10. 待拍板

下表 D 编号是**待拍板序号**，与 §3 设计决策的 D1–D9 不是同一套编号（同主题以 §3 为准）。

| ID | 问题 | 默认（不拍板按此执行） | 状态 | 影响 |
|---|---|---|---|---|
| D1 | 每窗 1000 样本上限（ADR-0005:9 vs 「1 样本/key」） | 采用 1000 | 已落地（E8-2） | 决定截断/容量 |
| D2 | `truncated` 是否覆盖「聚合或样本任一被略去」 | 是，并更新契约 | 已落地（E8-2；契约 §5.5 已写） | 语义一致性 |
| D3 | `sample_dropped` 是否覆盖 spool 淘汰/批截断 | 是（统一「样本缺失」） | 已落地（E8-2/E8-3：淘汰与批截断均置位） | 控制面可解释性 |
| D4 | spool 溢出默认：保旧 vs 保新 | 保旧（新窗墓碑） | 已落地（E8-3：`--spool-overflow=drop-newest` 默认，ADR-0017） | 数据保留语义 |
| D5 | `INTERNAL` 是否可重试 | 是（有限次） | 已落地（E8-4：5 次后留 spool、不 deadletter；§3 D8） | DB 故障时的数据丢失风险 |
| D6 | E8 是否含 boot epoch | **已拍板：E8-4 实现，见 §3 D9** | 已实现（#19 `19fc198`，ADR-0016） | 真机可用性 |
| D7 | `report_sample` 保留/清理 | 独立任务：按天 TTL（7/30 天可配）或按天分区后 drop partition；D8 放行前完成 | **未实现**（E8 范围外独立任务；建议口径见 §10.1） | 存储增长 1.3 GB/天/agent |
| D8 | 生产是否默认开样本上报 | Train0 默认开；生产以 D7 完成 + 容量评估为门禁 | **未拍板**（依赖 D7 + 容量评估） | 风险可控 |
| D9 | CSV 与上报同时开启的默认值 | `--csv-dir` 存在时两者都开 | 已落地（E8-1 起 `TeeAggSink` 同时写 CSV 与上报，两个端口各自收数据） | 兼容旧用法 |

### 10.1 D7 建议口径（2026-12-09 记录，待 PO 拍板）

`report_sample` 的保留/清理尚未实现；以下是建议方案，D7 拍板后按此排期（独立任务，不改 E8 已交付契约）：

1. **删除方式**：优先 `report_sample` 按天分区 + drop partition（删除快、无长事务锁）；不分区则按天 TTL 定时删除，保留期 7/30 天可配置（默认 30 天，与 `report` 聚合行保留期同口径）。
2. **删除次序与关联**：样本先删，`report` 聚合行与 agent 游标不动；已删样本对应的 `truncated`/`sample_dropped` 标记仍在窗口行上，语义不受影响，不因样本消失而回填。
3. **容量护栏**：监控 `report_sample` 行数、表大小、日增量并设告警阈值。估算：1k 样本/window、10 s 窗 → 8.64M 样本/天/agent ≈ 1.3 GB/天 + 索引（§4.1）。
4. **D8 放行 checklist**：D7 策略合并 + 一次容量评估（单机/多机日增量与磁盘余量）+ 监控与告警上线，三者齐备才允许生产默认开样本（Train 0 默认已开）。

约束：不涉及契约字段与 wire 格式；S2-6/S2-7 的查询出口设计需假定样本可被清理，分页/时间窗不得假设样本永久保留。

## 11. 风险

1. **boot epoch（已随 E8-4 落地，风险转为回归覆盖）**：若 epoch 持久化/提升逻辑回退，宿主重启后 agent 会静默无法上报（`window_too_old`）；E10 真机重启验收仍未做——CI L3 已在 main 实跑 PASS（run 48106659294，含 `truncated=PASS`），但不含宿主重启场景。
2. **服务端无样本保留策略**：E8 开启即放大存储，需与 D7 同时上线；D7 建议口径见 §10.1（E8-6 记录，待拍板）。
3. **`truncated`/`sample_dropped` 语义变更**：需同步 `API` §5.5、`proto` 注释与 ADR，否则两侧对「坏数据」解释不一致。
4. **盘写延迟进入数据面 pump**：若实测 ringbuf 溢出增多，按 §7 演进为独立 writer。
5. **`report` 行无更正路径**：截断后无法补报（服务端 `do nothing`）；只能靠 `truncated` 标记与后续窗口。
6. **双实例 / machine_id 漂移**：同一 machine_id 跑两个实例会破坏游标语义。E8 已接线并沿用 ADR-0013 的固定 machine_id（不随 Pod 名漂移），部署时仍必须保证每 machine_id 单实例；`backlog:44` 的历史建议时点已过，残余风险在运维约束。
