# 控制面能力补齐 — 破坏性 proto v2 更改计划（源前缀级查询）

状态：已定，待实现（2026-12-09）
关联：[控制面能力补齐总计划](plan-capability-completion.md)、[Control-Agent-API v1 契约](../../docs/Control-Agent-API-v1.md)
范围：只改 agent 上报契约、control 落库/校验、查询对维度的使用；不含管理面、E6 拦截、Rust 数据面 `AggKey` 变更。

---

## 0. 结论（TL;DR）

1. **查询粒度定为“源前缀级”**：源地址只保留 mask 后的 `src_prefix`（不含源端口），目的地址/端口/协议、direction/family/action/reason/rule_index 全量保留；**不做精确五元组**，因为 `AggKey` 里没有 `src_addr`/`src_port`，要精确五元组必须改数据面聚合键和 56B ABI。
2. **当前没有任何旧 agent 部署**，因此放弃 v1 兼容层：包名从 `control.agent.v1` 升到 **`control.agent.v2`**，旧字段不保留 deprecated 占位、不做双读、不写旧 agent 兼容分支。
3. `key_hash` **保留**为 32B 不透明聚合标识（DB 主键/幂等键），控制面仍然不重算；显式维度列是查询的唯一事实源。
4. `config_version` 放在 **`WindowReport` 窗口级**；`src_prefix_v4_bits`/`src_prefix_v6_bits` 也放窗口级，用于把 mask 后的地址渲染成 CIDR。窗口内不允许混配置版本：agent 必须把新配置的应用推迟到当前窗口关闭后。
5. 本 proto 计划约 **12 人日**（Rust 4.0 / BE 5.5 / QA 2.5）；相对原“v1.1 加法”方案（WP0+WP1=7.0）增加 **5.0 人日**，总控制面计划由 22 人日增至约 27 人日，2 BE 排期由 3 周增至约 4 周。

---

## 1. 目标与非目标

### 1.1 目标

- v2 契约能无损表达“源前缀级”聚合：一条 `Aggregate` 直接携带查询所需的全部维度，控制面不再从 `key_hash` 反推。
- 删除 v1 的兼容包袱：单一包名、单一字段集、单一校验路径；代码、测试、文档、CI 不再出现“旧 agent 字段缺失”的分支。
- 明确窗口级元数据语义：同一窗口的所有聚合行共享 `config_version` 与源前缀长度。
- 给出可直接执行的 WBS、迁移、校验、测试、上线/回滚步骤。

### 1.2 非目标

- 不把 `AggKey` 改成精确五元组（不加 `src_addr`/`src_port`；不改 56B 布局、`key_hash` 算法、eBPF map 容量）。
- 不做 `cc-mgmt`/`cc-web`、登录/RBAC、提案/发布、审计、机器台账、agent 注册/证书签发（管理面计划负责）。
- 不做 E6 拦截原因/规则的产生；`action/reason/rule_index` 本期只保证字段可传、可存、可查，E6 前通常为 `PASS/0/0`。
- 不做查询 API 认证（沿用主计划 D-B：loopback/netpol，管理面补 service 身份）。
- 不做多副本/HA、跨集群、历史 v1 数据迁移。

---

## 2. 破坏性策略

### 2.1 为什么选择破坏性更新

- 现状控制面只有 `key_hash`，没有维度列；若走加法，需要长期维护“旧 agent 上报 NULL / 新 agent 上报值”的双语义，查询、索引、NULL 处理、测试都会长期分叉。
- 目前没有任何旧 agent 部署，兼容性没有真实收益；破坏性更新能把“窗口级配置版本/前缀长度”这类无法用 nullable 补齐的语义一次做对。
- 维护性优先：v2 只有一套必填字段和一套校验，不保留 deprecated 字段号，不保留旧包名的生成类。

### 2.2 版本与命名

| 项 | v2 决定 |
|---|---|
| proto 文件 | 仍为 `agent/proto/control.proto`（副本 `app/src/main/proto/control.proto`），内容整体替换为 v2 |
| package | `control.agent.v2` |
| Java package | `io.probe.control.agent.v2`；`java_multiple_files = true`；`java_outer_classname = "AgentControlProto"` |
| service | 名称仍为 `AgentControl`；RPC 集合不变（Register/Heartbeat/GetConfig/AckConfig/ReportWindows/GetCursor/Watch） |
| 旧 v1 | 代码、生成类、文档、测试中的 `control.agent.v1` 全部删除；不保留 v1 proto 副本 |
| 契约文档 | 新增 `probe/docs/Control-Agent-API-v2.md`（以 v1 文档为底稿重写 ABI/上报/演进章节），删除或明确标记 v1 文档为历史归档；README/索引改指 v2 |
| 镜像/部署 | control 与 agent 必须同版本成对部署；不承诺混合版本互通 |

### 2.3 兼容、回滚与上线前提

- **无混合集群**：v2 control 只接受 `control.agent.v2`；v1 agent 调用会得到 gRPC `UNIMPLEMENTED`（方法不存在），这是预期行为，不写兼容层。
- **上线前预检**：确认 `control.agent` 无已登记/已上报 agent，`report`/`report_window`/`report_sample` 为空或可丢弃；任一非空即暂停，走人工确认/快照，不做自动删除。
- **数据库是破坏性的**：迁移前做快照；`control-015` 直接按 v2 必填列重建上报表；不提供反向迁移。回滚 = 恢复快照 + 回退 control/agent 镜像到 v1 tag（v1 代码只存在于 git tag/旧镜像，不在当前分支）。
- 因为当前是预生产、无旧 agent，允许“control+agent 同时切换、失败整体回退”；上线后不做逐 agent 灰度。

---

## 3. 当前字段与缺口（证据）

| 对象 | 现状 | 缺口 |
|---|---|---|
| `WindowReport` | `window_id/window_ms/complete/window_start/truncated/aggregates/samples`（`agent/proto/control.proto:242-260`） | 无配置版本、无源前缀长度；查询无法把窗口关联到规则版本/CIDR |
| `Aggregate` | `key_hash/packets/first_seen_offset_ns/last_seen_offset_ns/sample_dropped/degraded`（`:262-277`） | 无 direction/family/action/reason/rule_index/src_prefix/dst_addr/dst_port/protocol |
| `Sample` | `key_hash/five_tuple/ts_offset_ns`（`:279-286`） | `five_tuple` 是 display-only 文本，不能替代全量聚合 |
| DB | `report` 只有 `key_hash`（`db/control/changelog.sql:125-165`） | 无维度列；`key_hash` 是不可逆摘要 |
| `key_hash` | 32B SHA-256；输入 56B：magic 13 + direction 1 + family 1 + action 1 + reason 1 + rule_index 4 + src_prefix 16 + dst_addr 16 + dst_port 2 + protocol 1（`probe/src/keyhash.rs:8-53`） | 控制面按契约不重算（`docs/Control-Agent-API-v1.md:550`），只能存摘要 |
| 聚合键 | `AggKey` 56B，含 `window_id/rule_id/direction/family/src_prefix/src/dst_addr/dst_port/protocol/action/reason/pad`，**无 src_addr/src_port**（`probe-common/src/lib.rs:109-132`；布局断言 `:272-287`） | 当前粒度 = 源前缀 + 目的地址/端口/协议；精确五元组需改数据面，不在本计划 |
| `rule_id` | `AggKey.rule_id` 是 u32；契约 `Rule.rule_index` 是 1-based（`agent/proto/control.proto:183-193`） | v2 统一命名为 `rule_index`；映射 `AggKey.rule_id -> Aggregate.rule_index` |

**结论**：缺口不是“样本里没有五元组”，而是“全量聚合行没有维度”。源前缀级查询只需要补 `Aggregate` 维度 + 窗口级前缀长度/配置版本，不需要动 `AggKey`。

---

## 4. v2 契约

### 4.1 包与选项

```proto
syntax = "proto3";

package control.agent.v2;

import "google/protobuf/timestamp.proto";

option java_package = "io.probe.control.agent.v2";
option java_multiple_files = true;
option java_outer_classname = "AgentControlProto";
```

`Register/Heartbeat/GetConfig/AckConfig/GetCursor/Watch` 的消息体沿用 v1 语义，只改包名；本计划只列上报相关变更。

### 4.2 `WindowReport`

| # | 字段 | 类型 | 必填 | 语义 |
|---:|---|---|---|---|
| 1 | `window_id` | `uint64` | 是 | 单调窗口号 `ts_ns / window_ns`；不是 wall clock |
| 2 | `window_ms` | `uint32` | 是 | 该窗口的窗口长度 |
| 3 | `complete` | `bool` | 是 | false = shutdown/grace 截断的 partial window |
| 4 | `window_start` | `Timestamp` | 否 | 仅展示；对齐一律用 `window_id` |
| 5 | `truncated` | `bool` | 是 | 因 wire 预算/批次限制丢行；true 且无 aggregates = 显式丢弃整窗 |
| 6 | `config_version` | `uint64` | 是 | 该窗口生效的配置版本；`0` = 无已发布配置/默认配置；必须与窗口内所有行一致 |
| 7 | `src_prefix_v4_bits` | `uint32` | 是 | IPv4 源前缀长度，1..32；`0` = 未知/不适用，该窗口内不得有 family=4 的行（同一窗口可同时含两族） |
| 8 | `src_prefix_v6_bits` | `uint32` | 是 | IPv6 源前缀长度，1..128；`0` = 未知/不适用，该窗口内不得有 family=6 的行（同一窗口可同时含两族） |
| 9 | `aggregates` | `repeated Aggregate` | 是 | 本窗口聚合行 |
| 10 | `samples` | `repeated Sample` | 是 | 本窗口首包样本（display-only） |

规则：
- 同一 `WindowReport` 内所有 `Aggregate` 共享 `config_version` 与两个 bits；agent 必须保证，控制面按窗口级读取，不逐行存版本。
- `src_prefix_v4_bits`/`v6_bits` 来自该窗口生效的 `ProbeConfig.src_prefix_v4/v6`；没有配置时用默认配置实际写入 data path 的值，不允许凭空填 0。
- 若 agent 无法确定（例如读回失败），该窗口应标 `truncated=true` 或不上报，而不是上报猜测值。

### 4.3 `Aggregate`

| # | 字段 | 类型 | 必填 | 语义 / 来源 |
|---:|---|---|---|---|
| 1 | `key_hash` | `bytes` | 是 | 32B 不透明聚合标识；SHA-256(56B 布局)，agent 生成；控制面不重算 |
| 2 | `packets` | `uint64` | 是 | 本窗口该 key 的包数 |
| 3 | `first_seen_offset_ns` | `uint64` | 是 | 相对 `window_id * window_ms` |
| 4 | `last_seen_offset_ns` | `uint64` | 是 | 同上 |
| 5 | `sample_dropped` | `bool` | 是 | 该 key 的样本缺失（内核/用户态丢失、截断、淘汰） |
| 6 | `degraded` | `bool` | 是 | 分类降级；与 `sample_dropped` 无关 |
| 7 | `direction` | `Direction` | 是 | 1=ingress；2=egress 预留；0 非法 |
| 8 | `family` | `Family` | 是 | 4=IPv4；6=IPv6；0/其他非法 |
| 9 | `action` | `Action` | 是 | 0=PASS；1=BLOCK（E6 前恒 0） |
| 10 | `reason` | `uint32` | 是 | 原因码 0..255；0 = 无原因 |
| 11 | `rule_index` | `uint32` | 是 | 0 = 无规则；否则 1-based，对应 `config_version` 的 rules |
| 12 | `src_prefix` | `bytes` | 是 | 16B，原始网络序；IPv4 左对齐、后 12B 为 0；已按 bits mask，控制面不得再 mask |
| 13 | `dst_addr` | `bytes` | 是 | 16B，完整目的地址；IPv4 左对齐 |
| 14 | `dst_port` | `uint32` | 是 | 目的端口 0..65535（host 数值；ICMP 为 0） |
| 15 | `protocol` | `uint32` | 是 | IANA 协议号 0..255；`0` = other/unknown，不能用 `L4Protocol.ANY=0` 的语义解释 |

新增枚举：

```proto
// 0 非法；当前数据面只有 ingress。
enum Direction {
  DIRECTION_UNSPECIFIED = 0;
  DIRECTION_INGRESS = 1;
  DIRECTION_EGRESS = 2;   // reserved; Train 0 不产生
}
```

`Family`/`Action` 沿用 v1 值（`FAMILY_IPV4=4`、`FAMILY_IPV6=6`；`ACTION_PASS=0`、`ACTION_BLOCK=1`），语义仍是“0 是真实 ABI 值”，不要改成 UNSPECIFIED。`L4Protocol` 仅用于配置匹配，不用于 `Aggregate.protocol` 字段类型。

### 4.4 `Sample`（保持 display-only）

| # | 字段 | 类型 | 语义 |
|---:|---|---|---|
| 1 | `key_hash` | `bytes` | 可选但强烈建议；用于关联 `Aggregate`，32B |
| 2 | `five_tuple` | `string` | 展示文本，如 `10.0.1.7:53124 -> 10.0.2.5:8080 tcp`；不反解析为查询列 |
| 3 | `ts_offset_ns` | `uint64` | 相对窗口起点 |

样本不新增维度列；按源前缀筛选样本时用 `(agent_id, window_id, key_hash)` join `report`，不要解析 `five_tuple`。

### 4.5 `key_hash` 的保留与约束

- 保留原因：`report` 的 PK/幂等冲突键仍是 `(agent_id, window_id, key_hash)`；没有它，控制面要为每个聚合行生成行键并处理大复合键。
- 控制面仍**不重算** `key_hash`；`Aggregate` 的显式维度是查询事实源，`key_hash` 只做标识。
- 一致性由 agent 保证：`report.rs` 从同一个 `row.key` 同时生成 `key_hash` 和维度字段；Rust 单测用固定向量断言“维度字段与 hash 输入一致”。
- `key_hash` 布局/魔数保持 `probe.agg.v1`（56B 布局未变）；v2 只是 proto 包升级，不是 hash 算法升级。将来改 56B 布局才引入 `probe.agg.v2`。

### 4.6 窗口级元数据语义（agent 必须遵守）

- `config_version` 与两个 bits 在窗口关闭时写入；同一窗口只允许一个版本。
- **配置延迟应用**：`sync_config` 拿到新 envelope 后，若当前有未关闭窗口（data plane 仍持有该窗口），先把 envelope 挂起（pending），等当前窗口关闭后再 `apply`，然后才更新 `applied_version` 并 `AckConfig(APPLIED)`。等待期间 heartbeat 的 `config_state` 保持 `APPLYING`，不得提前 ACK APPLIED。
- 没有未关闭窗口（无流量/尚未开窗）时立即应用，避免空闲 agent 长时间不生效。
- `window_ms` 变更也走延迟应用：先让旧窗口按旧 `window_ms` 关闭，再让新窗口使用新 `window_ms`。
- 该行为不改变 data plane ABI，只改 agent 配置应用时机；E6 前配置变更很少，最长等待一个窗口 + grace，可接受。

---

## 5. 存储变更

### 5.1 迁移 `control-015-report-v2`

前置：预检通过（无 agent、无上报数据），执行一次 cutover 清空上报表；然后 Liquibase 加必填列。

```sql
-- cutover 脚本（不是 changeset）：先备份/确认，再清空旧上报数据
-- TRUNCATE control.report, control.report_sample, control.report_window;

ALTER TABLE control.report_window
    ADD COLUMN config_version      bigint  NOT NULL,
    ADD COLUMN src_prefix_v4_bits  smallint NOT NULL,
    ADD COLUMN src_prefix_v6_bits  smallint NOT NULL;

ALTER TABLE control.report
    ADD COLUMN direction    smallint NOT NULL,
    ADD COLUMN family       smallint NOT NULL,
    ADD COLUMN action       smallint NOT NULL,
    ADD COLUMN reason        integer  NOT NULL,
    ADD COLUMN rule_index    integer  NOT NULL,
    ADD COLUMN src_prefix    bytea    NOT NULL,
    ADD COLUMN dst_addr      bytea    NOT NULL,
    ADD COLUMN dst_port      integer  NOT NULL,
    ADD COLUMN protocol      smallint NOT NULL;

ALTER TABLE control.report
    ADD CONSTRAINT report_src_prefix_len CHECK (octet_length(src_prefix) = 16),
    ADD CONSTRAINT report_dst_addr_len   CHECK (octet_length(dst_addr) = 16),
    ADD CONSTRAINT report_direction      CHECK (direction IN (1, 2)),
    ADD CONSTRAINT report_family         CHECK (family IN (4, 6)),
    ADD CONSTRAINT report_action         CHECK (action IN (0, 1)),
    ADD CONSTRAINT report_dst_port       CHECK (dst_port BETWEEN 0 AND 65535),
    ADD CONSTRAINT report_protocol       CHECK (protocol BETWEEN 0 AND 255);

ALTER TABLE control.report_window
    ADD CONSTRAINT report_window_prefix_bits CHECK (
        (src_prefix_v4_bits BETWEEN 0 AND 32) AND
        (src_prefix_v6_bits BETWEEN 0 AND 128));
```

- 所有列 `NOT NULL`，**没有**“旧 agent 为 NULL”的语义；`key_hash` 仍是 32B 主键列。
- 索引（与查询计划一起定，先给最小集）：`report(agent_id, action)`、`report(agent_id, rule_index)`、`report(agent_id, dst_port)`、`report(agent_id, src_prefix)`；`report_window(agent_id, window_start)`。
- 大表索引按主计划用 `CREATE INDEX CONCURRENTLY` + `runInTransaction:false`；本计划数据量小，仍按同一规范写。
- `control-016` 样本分区/保留不变；`report_sample` 不新增维度列。
- 迁移只出现在 `db/control/changelog.sql`，不改 mgmt 库。

### 5.2 入库映射

| proto 字段 | `report` 列 | 说明 |
|---|---|---|
| `WindowReport.config_version` | `report_window.config_version` | 窗口级；不写 report 行 |
| `WindowReport.src_prefix_v4_bits/v6_bits` | `report_window.*_bits` | 窗口级 |
| `Aggregate.direction` | `direction` | smallint |
| `Aggregate.family` | `family` | smallint |
| `Aggregate.action` | `action` | smallint |
| `Aggregate.reason` | `reason` | integer |
| `Aggregate.rule_index` | `rule_index` | integer |
| `Aggregate.src_prefix` | `src_prefix` | bytea 16 |
| `Aggregate.dst_addr` | `dst_addr` | bytea 16 |
| `Aggregate.dst_port` | `dst_port` | integer |
| `Aggregate.protocol` | `protocol` | smallint |
| `Aggregate.key_hash` | `key_hash` | 不变；PK 冲突键 |

- `ReportRepository.WindowPayload` 增加 `configVersion`、`prefixV4Bits`、`prefixV6Bits`；`AggregatePayload` 增加 9 个维度字段（`keyHash/packets/...` 保留）。
- `ReportRepository.insert...` 的 `report_window`/`report` SQL 同步加列；`on conflict (agent_id, window_id, key_hash) do nothing` 不变。
- `AgentControlService.toPayloads` 只做类型转换；校验在 `validateWindowShape` 统一做。
- 窗口级字段只写 `report_window`；不要下放到每个 `report` 行，避免冗余。

### 5.3 查询语义

- `group_by=src_prefix`：从 `report.src_prefix` + `report_window.src_prefix_v4_bits/v6_bits` 渲染 CIDR；`bits=0` 时只显示地址。
- 维度过滤：`direction/family/action/reason/rule_index/dst_addr/dst_port/protocol` 直接列过滤；`rule_index` 的规则名可用 `config_version` 关联配置文档（有则显示，无则只显示编号）。
- **不提供** `src_addr`/`src_port` 精确过滤/分组；接口文档明确写“源前缀级”。
- `samples` 仍按 agent/window 返回 `five_tuple`；按前缀筛样本时 join `report`，不解析文本。
- 查询 API 的其他端点、参数保护、认证决策沿用主计划 §7；本计划只改查询对维度的使用。

---

## 6. 任务计划（WBS）

### WP0 契约冻结与 ADR（1.5 人日，BE）

1. 冻结本文件 §4 的字段号/类型/枚举/校验/窗口语义；评审通过后不再改。
2. 新增/改写 ADR：`0021-report-dimensions-v2.md`（破坏性 proto v2、key_hash 去留、窗口级 config_version/bits）；Watch/retention 仍用主计划 0022/0023。
3. 写 `probe/docs/Control-Agent-API-v2.md` 的 §2 ABI、§7.2 key_hash 布局、§13 演进/版本策略；明确 v1 不再兼容。
4. 与 Rust owner、QA 对齐本计划 12 人日与“control+agent 成对部署”。

**DoD**：ADR 评审通过；v2 契约评审通过；字段表/校验表无歧义；Rust/Java owner 确认排期。

### WP1 proto v2 与代码生成（2.0 人日：Rust 1.0 / BE 0.5 / QA 0.5）

1. 替换 `agent/proto/control.proto`：package 改 `control.agent.v2`，新增 `Direction`，替换 `WindowReport`/`Aggregate`，`Sample` 字段号保持；其余消息只改包名。
2. 同步副本 `app/src/main/proto/control.proto`，保持字节一致；`scripts/proto-check.sh` 仍作为 CI 第一道。
3. 重新生成 Rust `prost` 与 Java protobuf 类；全仓替换 `control.agent.v1` / `io.probe.control.agent.v1` 引用；删除 v1 生成物。
4. 加生成代码的编译门禁：`cargo test -p probe-agent`、`mvn -pl app -am test-compile`；CI 不保留 v1 编译目标。

**DoD**：全仓 `grep control.agent.v1` 为空；两份 proto 字节一致；Rust/Java 全量编译通过。

### WP2 agent 字段映射与窗口边界配置（3.0 人日：Rust 2.5 / QA 0.5）

1. `agent/src/report.rs`：从 `row.key` 填 `direction/family/action/reason/rule_index/src_prefix/dst_addr/dst_port/protocol`；`dst_port` 从 `AggKey` 的网络序 u16 转 host 数值；`src_prefix/dst_addr` 直接拷贝 16B。
2. `window.config_version`、`src_prefix_v4_bits/v6_bits`：从已应用配置（`applied_version` + `ProbeConfig.src_prefix_v4/v6`）填；无配置时用默认配置的实际值；新增状态字段并在窗口关闭时写。
3. 配置延迟应用：`sync_config`/`apply_envelope` 增加 pending envelope；有未关闭窗口时等待窗口关闭再 apply/ack；无窗口时立即 apply；heartbeat 期间保持 `APPLYING`。
4. 测试：
   - 固定 `AggKey` 向量 → `Aggregate` 各字段/字节序/枚举值；
   - `key_hash` 与维度来自同一 `row.key`（防止只改一边）；
   - 配置在窗口中途到达：不提前 ACK、不混版本、窗口关闭后 apply；`window_ms` 变更；
   - 空窗口/无流量时立即 apply；shutdown 路径不丢 pending。

**DoD**：agent 单测全绿；chain-check 的 `report_sample` 字段对账更新为 v2 字段；窗口边界行为有测试覆盖。

### WP3 control 校验、落库与迁移（2.5 人日：BE 2.0 / QA 0.5）

1. `AgentControlService.validateWindowShape` 加 v2 校验：`key_hash` 32B；direction/family/action 合法；reason≤255；prefix/addr 16B 且 IPv4 尾 12B 为 0；dst_port≤65535；protocol≤255；bits 范围；`truncated` 语义不变。
2. `ReportRepository` 的 payload/SQL 加 §5.2 字段；窗口级字段写 `report_window`；保持现有 accepted/duplicates/rejected/last_window_id 语义。
3. `control-015-report-v2` 迁移 + cutover 前置检查脚本；fresh initdb 与升级路径都验证；`control-016` 不动。
4. 测试：合法/非法字段各一组；`report_window` 与 `report` 行数一致；重复批次幂等；窗口级字段不被 report 行覆盖。

**DoD**：PG IT（`CC_IT_PG=1`）绿；迁移 fresh+upgrade 绿；非法 payload 被明确拒绝且不产生部分行。

### WP4 查询适配、文档与 CI（1.5 人日：BE 1.0 / QA 0.5）

1. 查询实现按 §5.3：`src_prefix` group/filter 使用窗口 bits 渲染 CIDR；`rule_index` 可选关联 `config_version`；不暴露 `src_addr/src_port`。
2. 更新 API 文档：`group_by` 合法值、`src_prefix` 的 CIDR 语义、样本过滤方式、`truncated` 行为。
3. CI：`proto-check` 检查 v2 两副本；删除旧 agent 兼容测试；`backend-tests` 加 PG；`chain` 断言改用 v2 字段。
4. 删除/归档 v1 文档与代码引用；更新 `control-center/README.md` 的“还没有的”清单。

**DoD**：查询单测/PG IT 绿；文档无 v1 引用；CI 第一道 proto-check 绿。

### WP5 端到端验收与上线演练（1.5 人日：Rust 0.5 / BE 0.5 / QA 0.5）

1. 预检脚本：`control.agent` 无登记、上报表为空；否则中止并输出证据。
2. 非生产环境整套演练：快照 → cutover 清空 → 迁移 → 同时部署 control+agent → 上报 → 查询 → 校验字段。
3. chain/L3：`report/report_window/report_sample` 计数、维度字段、`truncated`、`five_tuple` 关联。
4. 回滚演练：恢复快照 + 回退 v1 镜像；确认 v1/v2 不混合、文档写明只支持成对回退。
5. 输出验收记录与上线 checklist。

**DoD**：预检/演练/回滚三步可重复；验收项 V1–V8 全绿；上线 checklist 签字。

### 估算汇总

| WP | 内容 | Rust | BE | QA | 合计 |
|---|---|---:|---:|---:|---:|
| WP0 | 契约/ADR/文档骨架 | – | 1.5 | – | 1.5 |
| WP1 | proto v2 + 代码生成 | 1.0 | 0.5 | 0.5 | 2.0 |
| WP2 | agent 映射 + 窗口边界配置 | 2.5 | – | 0.5 | 3.0 |
| WP3 | control 校验/落库/迁移 | – | 2.0 | 0.5 | 2.5 |
| WP4 | 查询适配/文档/CI | – | 1.0 | 0.5 | 1.5 |
| WP5 | E2E/上线演练 | 0.5 | 0.5 | 0.5 | 1.5 |
| **合计** | | **4.0** | **5.5** | **2.5** | **12.0** |

关键路径：WP0 → WP1 → WP2（窗口边界行为）→ WP3 → WP4 → WP5。WP2/WP3 可在 WP1 后并行；WP5 最后。
相对主计划：原 WP0+WP1 = 7.0，本计划 12.0，净增 5.0；总计划 22 → 约 27 人日；2 BE + 0.5 QA 约 4 周。

---

## 7. 与总计划的关系

- 本文件是 proto v2 字段/迁移/验收的**唯一来源**；总计划的 D-A、WP1、§6 已改为引用本文件，不再重复字段表。
- 总计划的 WP2（查询 API）、WP3（Watch）、WP4（保留）、WP5（观测/CI）不变，但：
  - 查询 API 的 `src_prefix` 语义按本文件 §5.3；
  - 总计划 A1/A8 按 v2 全字段表述，不测旧 agent NULL；
  - 总工时按 +5 调整，排期按 4 周重排。
- 依赖关系：本计划 WP3（control 落库）完成后，总计划 WP2 才能开始；Watch/retention 不依赖 proto v2，可并行。

---

## 8. 验收项

| # | 检查 | 期望 |
|---|---|---|
| V1 | 包/代码 | 全仓无 `control.agent.v1`；两份 proto 字节一致；Rust/Java 编译通过 |
| V2 | 字段映射 | `direction/family/action/reason/rule_index/src_prefix/dst_addr/dst_port/protocol` 与 `AggKey` 逐项一致；`dst_port` 为 host 数值；IPv4 尾 12B 为 0 |
| V3 | key_hash | 32B；与维度来自同一 key；控制面未重算；固定向量测试通过 |
| V4 | 窗口元数据 | `config_version`/bits 与窗口内所有行一致；配置中途到达不混版本；ACK 不提前 |
| V5 | 迁移 | fresh + upgrade 均成功；列 NOT NULL；check 约束生效；无旧数据依赖 |
| V6 | 查询 | `src_prefix` 分组/过滤按 CIDR；无 `src_addr/src_port` 端点；样本可 join `report`；空结果 200 |
| V7 | 负向校验 | 非法 direction/family/长度/端口/protocol/bits 被拒绝，不产生部分行 |
| V8 | E2E/回滚 | chain 字段对账；预检/演练/回滚可重复；control+agent 成对切换 |

---

## 9. 风险与缓解

| # | 风险 | 缓解 |
|---|---|---|
| P1 | “无旧 agent”假设错误，生产仍有 v1 agent | 预检 `control.agent`+上报表；非空即中止；发布前盘点；不接受混合集群 |
| P2 | 窗口边界配置延迟导致配置生效慢/ACK 延迟 | 只在有未关闭窗口时延迟；无流量立即应用；等待上限一个窗口+grace；heartbeat 保持 APPLYING；指标记录等待时长 |
| P3 | 配置在窗口中途应用，窗口混版本 | 实现 pending envelope + 窗口关闭后 apply；测试覆盖；控制面按窗口级读取 |
| P4 | 维度与 key_hash 不一致（只改一边） | 同一 `row.key` 生成；固定向量单测；评审检查 `report.rs` 映射 |
| P5 | 包名升级导致 Java/Rust 全量编译断裂 | WP1 单独做、先编译门禁；全仓替换引用；CI 不保留 v1 目标 |
| P6 | 破坏性迁移误删数据 | 预检+快照+cutover 脚本需人工确认；不把 TRUNCATE 写进自动 changeset；非生产先演练 |
| P7 | 查询 CIDR 渲染错误（bits=0/24 vs /32） | 窗口级 bits 必填；bits=0 只显示地址；PG IT 覆盖 v4/v6、/0 边界（0 不渲染） |
| P8 | `config_version` 指向不存在的配置 | 允许上报，查询只显示编号/缺失标记；不因配置缺失拒收上报 |
| P9 | 回滚后 v1/v2 数据不兼容 | 明确只支持“快照+v1 镜像”整体回退；文档写清；上线后优先向前修复 |

---

## 10. 开放/已定决策

| # | 决策 | 状态 |
|---|---|---|
| D1 | 查询粒度：源前缀级，不做精确五元组 | 已定（用户 m00375） |
| D2 | 破坏性 v2，无旧 agent 兼容 | 已定（用户 m00375） |
| D3 | `key_hash` 保留为不透明 aggregate_id | 已定（用户选择） |
| D4 | `config_version` 窗口级，agent 延迟到窗口关闭后应用 | 已定（用户选择） |
| D5 | 包名 `control.agent.v2`、v1 删除 | 本计划决定 |
| D6 | 窗口级 `src_prefix_v4_bits/v6_bits` | 本计划决定（查询渲染 CIDR 所需） |
| D7 | `protocol` 用 uint32，不复用 `L4Protocol` | 本计划决定（避免 ANY=0 歧义） |
| D8 | 是否提供历史 v1 数据查询 | **不做**：无旧 agent/无历史数据；若预检发现数据，另行决策 |

---

## 11. 上线步骤（checklist）

1. **预检**：`control.agent` 无登记；`report*` 为空或已确认可丢弃；输出证据并归档。
2. **快照**：控制库快照 + 当前 v1 control/agent 镜像 tag 记录。
3. **落地代码**：WP1–WP4 合并；CI 全绿；`proto-check` v2 绿。
4. **非生产演练**：cutover 清空 → `control-015` → 同时部署 v2 → 上报/查询/负向校验 → chain-check。
5. **生产切换**：维护窗口内成对部署；先 control 后 agent 的间隔尽量短；切换后立即跑 V1–V8。
6. **观察**：上报 accepted/duplicates/rejected、窗口延迟、查询 P95、错误日志；异常则整体回退。
7. **回退**：恢复库快照 + 回退 v1 镜像；不尝试把 v2 数据迁回 v1；回退后记录原因。

---

## 12. 立即行动

1. 评审本文件 §4 字段表与 §5.1 迁移，冻结 ADR 0021；确认 12 人日排期。
2. WP1：改 `agent/proto/control.proto` + 副本，生成代码，先让全仓编译过。
3. WP2：先写 `report.rs` 映射单测（固定向量），再实现 pending config/窗口边界。
4. WP3：写 `control-015` 与 `ReportRepository` 变更；用空库跑 fresh + upgrade。
5. WP4：查询按 §5.3 接维度；删除旧 agent 兼容测试。
6. WP5：预检脚本 + 非生产演练 + chain 字段对账。

---

## 附录 A：v2 proto 关键片段（规范形状）

```proto
syntax = "proto3";
package control.agent.v2;

import "google/protobuf/timestamp.proto";

option java_package = "io.probe.control.agent.v2";
option java_multiple_files = true;
option java_outer_classname = "AgentControlProto";

service AgentControl {
  rpc Register(RegisterRequest) returns (RegisterResponse);
  rpc Heartbeat(HeartbeatRequest) returns (HeartbeatResponse);
  rpc GetConfig(GetConfigRequest) returns (GetConfigResponse);
  rpc AckConfig(AckConfigRequest) returns (AckConfigResponse);
  rpc ReportWindows(ReportWindowsRequest) returns (ReportWindowsResponse);
  rpc GetCursor(GetCursorRequest) returns (GetCursorResponse);
  rpc Watch(WatchRequest) returns (stream ConfigNotification);
}

enum Direction {
  DIRECTION_UNSPECIFIED = 0;
  DIRECTION_INGRESS = 1;
  DIRECTION_EGRESS = 2;
}

message WindowReport {
  uint64 window_id = 1;
  uint32 window_ms = 2;
  bool complete = 3;
  google.protobuf.Timestamp window_start = 4;
  bool truncated = 5;
  uint64 config_version = 6;
  uint32 src_prefix_v4_bits = 7;
  uint32 src_prefix_v6_bits = 8;
  repeated Aggregate aggregates = 9;
  repeated Sample samples = 10;
}

message Aggregate {
  bytes key_hash = 1;
  uint64 packets = 2;
  uint64 first_seen_offset_ns = 3;
  uint64 last_seen_offset_ns = 4;
  bool sample_dropped = 5;
  bool degraded = 6;
  Direction direction = 7;
  Family family = 8;
  Action action = 9;
  uint32 reason = 10;
  uint32 rule_index = 11;
  bytes src_prefix = 12;
  bytes dst_addr = 13;
  uint32 dst_port = 14;
  uint32 protocol = 15;
}

message Sample {
  bytes key_hash = 1;
  string five_tuple = 2;
  uint64 ts_offset_ns = 3;
}
```

其余 `Register/Heartbeat/GetConfig/AckConfig/GetCursor/Watch` 消息体沿 v1 语义，只改包名。
