# E6-a 数据面规则执行实现计划书（v0.4）

- 状态：v0.4（2026-12-12，草案待评审）；D1–D4 已由 PO 于 2026-12-12 认可（§10），本文件只覆盖 **E6-a**；E6-b 的边界见 §11，E6-c（分片缓存 + L4 级重组）的 forward-compat 设计与已拍板 D5–D8 见 §12 第 6 条
- v0.2 变更（2026-12-12）：按“状态检测 forward-compat”评审回写三处零成本占位——`config_generation` 覆盖多表、`RuleEntry.state_mask` 预留、决策分级骨架 + §12 第 5 条；D1–D4 与所有结构大小不变。同轮 review 修订：标题版本号、`0` 语义措辞、`apply_policy_stage` 移出 generation 判定并约束零 insn 增量、补 `state_mask` 布局/语义测试与规范化条目
- v0.3 变更（2026-12-12）：按 PO 确认口径写入“分片缓存 + L4 级重组”（§12 第 6 条，D5–D8）；`MatchFields.flags` 预留（§4.2）、`frag_resolve` 阶段位（§5.1）、`pad[5]` 字段用途（§3.4）、§9/§11 归口；E6-a 结构与大小零变化。同日补充（状态检测评审）：§12 第 5 条增“挂点无关性 / 不引入 TC”约束，§3.2 `state_mask` 补 UNKNOWN 与淘汰语义（E6-a 仍恒 0，结构零变化）
- v0.4 变更（2026-12-12）：修正 v0.3 §3.2 与 §4.1 的硬冲突——`RuleEntry` 补齐 `family`/`protocol`（offset 64/65 + `pad[6]`），大小 64→72 B，`RuleTable` 2056→2312 B（双槽 ≈4.6 KB）；`align_of` 断言按实际值改为 4。匹配语义、D1–D8 与 `U-RULE-01..11` 不变
- 依据：`docs/backlog.md:23`、`docs/Train0-Plan-6x1.md:57`、`README.md:138-140,182`、`agent/proto/control.proto:193-214`、`docs/Control-Agent-API-v2.md:469,764-768,845-857`
- 代码基线（已核对）：`probe-common/src/lib.rs:109-173`、`probe-ebpf/src/main.rs:203-207`、`probe/src/driver.rs:188-303`、`agent/src/config.rs:25,154-163,310-323`、`agent/src/agent_loop.rs:336,1094-1104`
- 关联 issue：P0-B #31（备注已声明“规则形状已冻结，只差执行；计划拆 3 个 PR”）

## 0. 结论摘要

1. **E6 拆两段**：E6-a = 只执行规则（`default_action` 仍只允许 PASS，不做分片/封装丢弃，CSV 列数不变）；E6-b = fail-closed 策略面（`default_action=DROP`、分片/封装丢弃、CSV 加 `reason` 列），**blocked on PO 的 fail-open 决策**（`README.md:518`、`docs/backlog.md:31`）。本计划书只交付 E6-a。
2. **冻结结构零改动**：`SampleEvent`（64 B）与 `AggKey`（56 B）**布局一个字节都不动**，E6-a 只是把其中预留的 `action/reason/rule_id` 字段从恒 0 变成真实取值。这是本次设计最重要的约束——E6 是“纯执行”，不是布局改造。
3. **新增 ABI 面只有三样**：`RuleEntry`（72 B）+ `RuleTable`（2312 B，双缓冲）+ `REASON_*` 常量；`ProbeConfig` 增加 `config_generation: u32`，正好填进原有 4 字节自然填充洞，**大小仍是 32 B**，`CONFIG_VERSION` 1→2。
4. **规则进内核对每包只多一次 lookup**：`RULES: Array<RuleTable, 2>` 整表取指针后线性扫描，不逐条 `bpf_map_lookup_elem`；`config_generation == 0`（无按代生效配置）时连这次 lookup 都不做，Train 0 的行为与性能完全不变。
5. **匹配语义是 `probe-common` 的纯函数**（`evaluate()` + `MatchFields`），内核把 map 里的规则数组按常量长度转成切片后调用——与现有 `parse`/`Pkt` 的分层范式一致，全部语义由 L0 单测覆盖，避免“内核与用户态语义分叉”。
6. **能力开关**：`rules_execution` 翻 `true`，ack 不再带 `degraded_features:["rules"]`；`default_action` 仍硬拒绝非 PASS（契约 §6.3 不变）。
7. **3 个 PR**：PR1 ABI 冻结面（行为零变化）→ PR2 执行与接线 → PR3 验收证据与文档收尾（§8）。
8. **分片缓存（E6-c）方向已确认、不破 ABI**：首片学 L4 头、非首片查 `FRAG_CACHE` 补端口；`RuleEntry`/`RuleTable`/`SampleEvent`/`AggKey` 一个字节不动，只需新增 map、`L3Info`/`MatchFields` 预留字节、`ProbeConfig.pad[5]` 两字段（`CONFIG_VERSION` 2→3）与 STATS 扩展（§12 第 6 条）。

## 1. 范围

**做**

- `RuleEntry` / `RuleTable` / `REASON_*` / `ProbeConfig.config_generation` 的 ABI 定义与布局单测（`probe-common`）。
- `probe-common::evaluate()` 纯匹配逻辑：优先级排序、首命中、family/protocol/前缀/端口匹配、默认动作。
- eBPF 侧：`RULES` map、规则表读取、XDP verdict（命中 BLOCK 返回 `XDP_DROP`）、generation 自校验。
- 用户态 apply 协议：双缓冲写表 → 回读校验 → flush 旧窗口 → 翻转 generation；`CONFIG_VERSION=2`。
- agent 侧：`ConfigDocument.rules` 规范化成 `Vec<RuleEntry>`（复用 `agent/src/cidr.rs` 的解析结果），`rules_execution=true`，去掉降级 ack。
- 测试：L0（U-ABI/U-RULE）、L1（配置校验 + CSV 不变）、L2（假 AggStore 拦截行）、L3（E-08/E-09 真机打流）。
- 文档：`README.md` ABI 表 + 已知限制 E6 行、契约 §4.3/§6.2/§6.3、`TEST-PLAN.md` 用例、`REPORT-e6.md`、STATUS/backlog/CHANGELOG 收尾。

**不做（明确排除）**

- `default_action=DROP` 解禁、fail-closed、分片/封装丢弃、CSV 列数变更（全在 E6-b，§11）。
- proto 变更：`Rule`/`RuleMatch` 消息不动，只有 `rules_execution` 的**取值**变化；`MAX_RULES=20` 契约上限不变。
- control-center：Java/SQL 全部不动（`reason`/`rule_index` 已是 integer 列，`Control-Agent-API-v2.md:584-586`）。
- 规则热更新的窗口对齐策略变更、规则命中 TopN、按规则限速/计数（后续任务）。
- 跨构建 ABI 兼容（现有政策已明确不承诺，`README.md:185-192`）。

## 2. 现状与差距

| 环节 | 现状（证据） | 差距 |
|---|---|---|
| 事件字段 | `SampleEvent` 已含 `action/reason/rule_id`（`lib.rs:71-104`、`README.md:138-140`） | 恒 0，需填真实值 |
| 聚合键 | `AggKey` 已含 `rule_id/action/reason`，56 B 布局为容纳它们专门调过序（`lib.rs:109-132`） | 恒 0，需按命中结果填 |
| 内核执行 | 只有空 hook：`action=ACTION_PASS; rule_id=0; reason=0`（`main.rs:203-207`）；无规则表 map | 无匹配逻辑、无 drop 路径 |
| 配置结构 | `ProbeConfig` 32 B 含 `default_action`，4..8 是自然填充洞（`lib.rs:157-173`） | 无规则代次字段，无规则表通道 |
| 文档校验 | agent 已校验“≤20 条 / priority 唯一 / rule_index 连续 / CIDR / 端口值域”（`config.rs:169-307`） | 无 `dst_ports` 条数上限；`to_probe_config` 丢弃 rules（`config.rs:310-323`） |
| 能力协商 | `rules_execution` 恒 false，带规则配置降级接受 + `degraded_features:["rules"]`（`agent_loop.rs:336,914-924`、契约 §6.3） | 需翻 true 并去掉降级路径 |
| 规则下发 | `ConfigDocument.rules` 已在线上传输并被哈希校验（`README.md:497-515`）；agent 能收到但丢弃 | 规范化后写入内核 map |
| 上报口径 | 契约已把 `Aggregate.rule_index` 定义为 1-based、0=未命中，并给出 A/B `key_hash` 向量（契约 §7.2） | 执行后必须能复算出 `2da4fcf4…` |

## 3. ABI 冻结面

### 3.1 不变的结构（硬约束）

- `SampleEvent`：**恒 64 B**，偏移不变；`reserved` 仍恒 0。
- `AggKey`：**恒 56 B**，偏移不变；`pad: [u8;5]` 仍显式写 0（未初始化填充会拆散逻辑键，`README.md:163-165`）。
- `AggValue` 32 B、`STATS_LEN=8`、`AGG_MAX_ENTRIES=131072` 不变。
- 不新增 `EVENT_ABI_VERSION`：本仓库 eBPF 对象经 `include_bytes_aligned!` 嵌进二进制，对象与 loader 永远同构建（`README.md:187-192`）。

### 3.2 `RuleEntry`（72 B）

`#[repr(C)]`、`Copy`、无指针；所有字段显式初始化（含 `state_mask`）。

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `rule_index` | `u32` | 1-based；直接落 `AggKey.rule_id`；0 保留 |
| 4 | `priority` | `u32` | 1..=1000；**仅诊断/回读校验，匹配逻辑不看**（表已按 priority 升序装载） |
| 8 | `dst_port_count` | `u8` | `dst_ports` 有效个数 0..=`MAX_RULE_PORTS`(8) |
| 9 | `src_prefix_len` | `u8` | 0..=32/128；仅 `has_src_prefix=1` 时有效 |
| 10 | `src_family` | `u8` | 前缀地址族 4/6；与 `RuleMatch.family` **无关** |
| 11 | `dst_family` | `u8` | 目的地址族 4/6；仅 `has_dst=1` 时有效 |
| 12 | `action` | `u8` | `ACTION_PASS=0` / `ACTION_BLOCK=1` |
| 13 | `has_src_prefix` | `u8` | 0/1；0 = 不限源 |
| 14 | `has_dst` | `u8` | 0/1；0 = 不限目的地址 |
| 15 | `state_mask` | `u8` | **E6-a 恒 0 且不参与匹配**；预留给后续状态检测：0 = 任意，NEW/ESTABLISHED/RELATED/INVALID 各占一位（位值在状态检测设计稿冻结，E6-a 不定义）、**UNKNOWN 不占位**——无表项 / 被淘汰 / 无法判定即 UNKNOWN，处置（放行或丢弃）由状态策略配置给出，见 §12 第 5 条 |
| 16 | `src_prefix` | `[u8;16]` | 已按 `src_prefix_len` 掩码的网络序字节，IPv4 左对齐补 0 |
| 32 | `dst_addr` | `[u8;16]` | 网络序原始字节，IPv4 左对齐补 0 |
| 48 | `dst_ports` | `[u16;8]` | 网络序；`[dst_port_count..]` 恒 0 |
| 64 | `family` | `u8` | 0 = 任意，4 / 6 = 包地址族精确匹配（§4.1 `family` 谓词）；`src_family`/`dst_family` 只约束前缀/目的地址所属族，与它互不推导 |
| 65 | `protocol` | `u8` | 0 = 任意，否则为 IANA 协议号（§4.1 `protocol` 谓词） |
| 66 | `pad` | `[u8;6]` | 恒 0；E6-c 若需每规则位再分配（同样遵守 `CONFIG_VERSION` 版本纪律） |

`size_of == 72`、`align_of == 4`（`#[repr(C)]` 下最大字段对齐为 4；Array map value 由内核按 8 字节对齐，结构自身不强制 8）。

**为什么 `src_family`/`dst_family` 必须单独存**：`RuleMatch.family` 允许 `FAMILY_ANY=0`，而 `src_prefix`/`dst_addr` 是具体地址族。若只按 16 字节比较，`FAMILY_ANY + 10.0.0.0/8` 会误命中首字节同样为 `0x0a` 的 IPv6 地址；IPv4 目的地址左对齐补 0 后也可能与低 12 字节为 0 的 IPv6 地址逐字节相等。用地址族字段做闸门，语义才是确定的。

### 3.3 `RuleTable`（2312 B）

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `generation` | `u32` | 与 `ProbeConfig.config_generation` 精确相等才可用；同一 generation 覆盖本代所有按代生效的表（§12 第 5 条） |
| 4 | `count` | `u32` | 有效规则条数 0..=`MAX_RULES`(20)；内核夹取到 `RULE_CAP` |
| 8 | `rules` | `[RuleEntry; 32]` | `RULE_CAP = 32`，空槽全 0（`rule_index=0`） |

`RULE_CAP=32` 而不是 20：契约上限 20 保持不变，ABI 留 12 条余量，将来放宽上限不必改布局（布局改动虽允许，但每次都要整仓重编）。

### 3.4 `ProbeConfig`（仍 32 B）与常量

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `version` | `u32` | `CONFIG_VERSION` 1→**2** |
| 4 | `config_generation` | `u32` | **新增**；**本代配置**：本代所有按代生效的表（今天只有 `RuleTable`，将来如状态策略/超时）共用它；0 = 无按代生效配置（规则表不装载）；非 0 时 `slot = generation & 1` |
| 8 | `window_ns` | `u64` | 不变 |
| 16 | `grace_ns` | `u64` | 不变 |
| 24 | `ipv4_prefix_len` | `u8` | 不变 |
| 25 | `ipv6_prefix_len` | `u8` | 不变 |
| 26 | `default_action` | `u8` | 不变；E6-a 由 agent 保证恒 PASS |
| 27 | `pad` | `[u8;5]` | E6-a 恒 0；**E6-c 预留**：`frag_policy@27`（`u8`，0=drop/1=pass）、`frag_ttl_ms@28`（`u32`，小端），见 §12 第 6 条 |

`size_of == 32`、`align_of == 8` 保持不变（新字段占用原 4..8 的自然填充洞，其余偏移不动）。`CONFIG_VERSION=2` 的意义是“4..8 从填充变成有语义”：旧值 1 在 `load_config` 里会走 `STATS_CONFIG_MISSING` 缺省路径（`main.rs:88-104`），不会把填充字节当 generation。E6-c 启用 `pad[5]` 时 `CONFIG_VERSION` 再 2→3（`frag_policy`/`frag_ttl_ms` 从“填充”变“语义”，同 E6-a 的版本纪律）；E6-a 不动这两个字节。

新增常量：

| 常量 | 值 | 含义 |
|---|---|---|
| `RULE_CAP` | 32 | 内核表容量 |
| `REASON_NONE` | 0 | 无原因（未命中任何规则） |
| `REASON_RULE_MATCH` | 1 | 命中规则；`rule_id != 0` |

E6-a 的 `reason` 是 `rule_id != 0` 的纯函数，因此**聚合 CSV 16 列不需要加 reason**（§4.3）。E6-b 引入非规则原因时才需要加列。

### 3.5 兼容与更新义务

改 ABI 的同一提交内必须完成（`AGENTS.md` §4、`docs/README.md:33`）：

1. `probe-common/src/lib.rs` 布局单测：`ProbeConfig` 32 B + `config_generation@4`，`RuleEntry` 72 B 逐字段 `offset_of!`（含 `family@64`/`protocol@65`），`RuleTable` 2312 B。
2. `README.md` ABI 表新增 `RuleEntry`/`RuleTable`/新字段，并在已知限制 E6 行改写（`README.md:611-613`）。
3. 契约同步：`reason` 语义（`Control-Agent-API-v2.md:469`）、`dst_ports` 条数上限（§6.2）、`rules_execution=true` 后的能力表（§6.3）；`key_hash` 向量（§7.2）**不改**，作为执行的回归断言。

## 4. 匹配语义

### 4.1 逐字段谓词

| 字段 | 命中条件 |
|---|---|
| `family` | 0 = 任意；否则 `pkt.family == family` |
| `protocol` | 0 = 任意；否则 `pkt.protocol == protocol`（IANA 号，与 `L4Protocol` 数值一致） |
| `src_prefix` | `has_src_prefix=0` → 任意；否则 `pkt.family == src_family` **且** `mask_src_prefix(pkt.src, src_prefix_len) == src_prefix` |
| `dst_addr` | `has_dst=0` → 任意；否则 `pkt.family == dst_family` **且** `pkt.dst == dst_addr` |
| `dst_ports` | `dst_port_count=0` → 任意；否则 `pkt.dst_port` ∈ `dst_ports[..count]` |
| `action` | 命中即取该规则的 action |

### 4.2 顺序与边界

- **按 `priority` 升序装载，首命中即返回**。文档数组顺序 = `rule_index`，与匹配顺序是两个独立维度（契约里 `priority` 唯一，所以全序确定）。
- `enabled=false` 的规则**不装载**（不留空槽、不参与匹配）；`rule_index` 允许有洞，因为身份是它本身而不是数组位置。
- 无规则（`generation=0` 或 `count=0`）：`action = default_action`、`rule_id = 0`、`reason = REASON_NONE`。
- **非首分片与 ICMP 的端口**：`pkt.dst_port` 为 0（`README.md:213-215`），因此“带端口的规则不会命中它们”。E6-a 明确接受这个 fail-open 语义并写进已知限制；E6-b 给 `REASON_FRAGMENT` 安全丢弃口径、E6-c 用首片缓存补端口（§11、§12 第 6 条）。
- 匹配使用**原始包地址**，绝不能用 `AggKey.src_prefix`（它已被配置前缀 /24、/64 掩码，拿它比 /32 规则会错命中）。
- `state_mask` 在 E6-a **不参与匹配**：恒写 0、`evaluate()` 直接忽略该字节；状态检测接入时才生效（§12 第 5 条）。
- **分片与端口（E6-c 契约，E6-a 不实现）**：首片（IPv4 `offset=0 && MF=1`；IPv6 Fragment 头 `offset=0`）解析 L4 头并以 `(family, src, dst, proto, fragment_id)` 写入 `FRAG_CACHE`；同 ID 非首片查表补 `dst_port`，命中后与首片一样参与 §4.1 谓词与聚合。未命中默认 `frag_policy=drop`（fail-closed）并计 STATS——`pass` 模式可绕过端口规则，只在明确接受该风险时配置。`MatchFields` 为此预留 `flags: u8`（bit0=fragment、bit1=unresolved；E6-a 恒 0、`evaluate()` 忽略）。

### 4.3 结果落到事件与聚合

| 情形 | `action` | `rule_id` | `reason` | CSV（16 列） |
|---|---|---|---|---|
| 命中规则（action=BLOCK） | 1 | `rule_index` | 1 | `action=block, rule_id=n` |
| 命中规则（action=PASS） | 0 | `rule_index` | 1 | `action=pass, rule_id=n` |
| 未命中 | `default_action`（E6-a 恒 0） | 0 | 0 | `action=pass, rule_id=0` |

`AggKey::from_sample`（`lib.rs:210-229`）已经从样本复制这三个字段，用户态无需任何改动即可与内核键一致；`key_hash` 也因此自动包含规则维度。

## 5. 执行与 apply 协议

### 5.1 内核读取顺序（`try_probe`）

```
let config = load_config();                    // 1 次 lookup（今天就有）
let mut decision = Decision{ action: config.default_action, rule_id: 0, reason: REASON_NONE };
let fields = frag_resolve(fields, &pkt);   // E6-a 恒等 stub；E6-c 补非首片端口（§12 第 6 条）
if config.config_generation != 0 {
    let slot = config.config_generation & 1;
    if let Some(table) = RULES.get(slot) {      // 唯一新增的 lookup
        if table.generation == config.config_generation {
            let n = (table.count as usize).min(RULE_CAP);
            // SAFETY: RULE_CAP == table.rules.len() 常量，切片不会越过 map value
            let rules = unsafe { core::slice::from_raw_parts(table.rules.as_ptr(), RULE_CAP) };
            decision = probe_common::evaluate(rules, n, &fields);
        } else {
            stat_inc(STATS_CONFIG_MISSING);     // 表写了一半：跳过规则，按 default 走
        }
    }
}
// 决策分级：E6-a 恒等；状态检测在 evaluate 之上叠加，且对 generation==0 同样生效
decision = apply_policy_stage(decision, &fields);
// ……照旧：建 AggKey / aggregate / emit_sample，最后按 decision.action 决定 verdict
return if decision.action == ACTION_BLOCK { XDP_DROP } else { XDP_PASS };
```

- 常量长度切片是 verifier 友好的关键：`from_raw_parts(ptr, RULE_CAP)` 让每次 `rules[i]` 的边界都可证。
- 规则表异常**绝不**导致丢包或跳过聚合：最坏是按 `default_action` 处理，且计数可见。
- `unsafe` 必须带 `// SAFETY:`（`AGENTS.md` §4）。
- **决策分级**：`evaluate()` 只产出“无状态级结果”；内核在它之后固定保留 `apply_policy_stage()` 阶段（E6-a 为恒等函数，没有状态数据可查）。该调用放在 generation 判定**之外**，`generation==0`（无规则）时同样执行，后续状态策略不依赖规则表存在。stub 必须 `#[inline(always)]` 恒等，PR2 需用 `bpftool` insn 数证明零增量（否则预留阶段就是净开销）。将来接入状态检测时新阶段可覆盖 `decision.action/rule_id/reason`，第一级语义与 L0 单测不受影响。
- **分片解析阶段**：`evaluate()` 之前固定调用 `frag_resolve()`（E6-a 恒等 stub `#[inline(always)]`，PR2 同口径证明零 insn 增量）；它必须在 generation 判定之外——聚合键的端口也依赖它；E6-c 在此查 `FRAG_CACHE`（§12 第 6 条），未命中的处置（默认 drop）不回头改已产出决策。

### 5.2 用户态 apply 协议（`probe/src/driver.rs`）

```
apply_config(cfg, rules):
  1. 断言 rules.len() <= MAX_RULES(20) 且 cfg.config_generation != 0
  2. slot = cfg.config_generation & 1
  3. 写 RULES[slot] = RuleTable{ generation, count, rules }      // 先写整张表
  4. 回读 RULES[slot]，逐字段断言 generation/count/rules 相等
  5. session.flush_pending()                                      // 旧窗口按旧规则落完（沿用 driver.rs:188-200 的顺序）
  6. 写 CONFIG = cfg                                              // 单点翻转
  7. 回读 CONFIG，断言 version==2 且 config_generation 相等
  8. session.set_config(readback)
```

- **原子性**：读方只看 `CONFIG.config_generation` 一个字段选槽；表先写满并回读通过才翻 generation，读方要么看到旧代（旧槽完整）、要么看到新代（新槽完整），不存在混合。
- **失败回退**：步骤 3/4 失败 → `CONFIG` 未动，旧规则继续生效，返回 `bpf.write_config_failed`；步骤 6 失败 → 旧 generation 仍生效（map update 失败不改旧值）。两种情况都不停数据面。
- **generation 生成**：userspace 维护单调计数，从 1 开始、跳过 0（`0` 表示“无按代生效配置，规则表不装载”）。启动 bootstrap（CLI/`probe-agent` 首次 attach）恒 `generation=0`、不写 `RULES`。本字段命名为 `config_generation` 而不是 `rules_generation`：将来状态策略/超时等按代生效的表要能在同一个 generation 下与规则表原子翻转（§12 第 5 条）。
- 契约影响：agent ack 从“降级接受”改为“真实 apply 成功后 `APPLIED` 且无 `degraded_features`”；apply 失败映射到既有错误码（`agent/src/error.rs:46`），**不新增错误码**。

### 5.3 聚合、样本与窗口

- 被 BLOCK 的包**仍然聚合、仍然采样**：`aggregate()`/`emit_sample()` 在 verdict 之前完成。这是“拦截可观测”的前提，也是 e2e 唯一能断言命中结果的通道（接收端看不到被丢的包）。
- 同一五元组的 pass 与 block 因 `action` 不同落入不同 `AggKey` → 同窗口最多两行；不存在“计数被吞”。
- `apply_config` 先 flush 再翻代，保证同一行的 key 只对应一份规则集（与今天换窗口配置的处理一致）。
- `STATS_PACKETS_TOTAL` 语义是“已解析包”，现在含被丢弃的包；`verification/REPORT-e6.md` 与 README 需注明。

### 5.4 verifier 与性能预算

| 项 | 预算 | 验证方式 |
|---|---|---|
| 新增 lookup | `generation==0` 时 0 次；有规则 +1 次 `Array.get` | 代码审查 + perf 对比 |
| 匹配循环 | ≤32 次 entry 比较，首命中提前退出 | — |
| 程序指令数 | 目标 < 当前 2 倍；若 LLVM 全展开超 ~1 万 insn，把单条比较拆成 `#[inline(never)]` | `bpftool prog show` 的 `xlated` insn 数，PR2 记录前后值 |
| 预留阶段 | `apply_policy_stage()` stub 零 insn 增量（`#[inline(always)]` 恒等） | PR2 记录合入前后 `bpftool` insn 数 |
| memlock | `RULES` 双槽 2×2312 B ≈ 4.6 KB（对比 AGG 96 MB 可忽略） | 运行中 `bpftool map show` |
| 吞吐 | 不得让现有 e2e 变慢；记录 `verification/run_perf.sh` 前后值 | PR2/PR3 附数字 |

## 6. 文件级改动清单

| 文件 | 改动 |
|---|---|
| `probe-common/src/lib.rs` | `CONFIG_VERSION=2`；`ProbeConfig.config_generation@4`；`RULE_CAP`、`MAX_RULE_PORTS`、`REASON_*`；`RuleEntry`、`RuleTable`、`MatchFields`、`Decision`、`evaluate()`；布局单测（`lib.rs:451` 字面量补字段） |
| `probe-ebpf/src/main.rs` | 新增 `RULES: Array<RuleTable, 2>`；`load_config` 之外加 `resolve_decision()`；`try_probe` 用 decision 填 `AggKey`/`SampleEvent` 并返回 `XDP_DROP`/`XDP_PASS`（替换 `:203-207` 空 hook、`:244-245` 恒 PASS） |
| `probe/src/driver.rs` | `configure()` 写/读两个 map（`:273-303`）；`Probe::apply_config(cfg, rules)`（`:195-200`）；attach/bootstrap 传空规则；`ProbeConfig` 字面量补字段 |
| `probe/src/app.rs` | `validate()` 补 `config_generation: 0`（`:259-266`）；CLI 不暴露规则（bootstrap 恒无规则） |
| `probe/src/aggregate.rs`、`probe/src/sink.rs`、`probe/tests/{pipeline,csv_schema}.rs` | `ProbeConfig` 字面量机械补字段（`:471`、`:743`、`:46`、`:176`） |
| `agent/src/config.rs` | `MAX_RULE_PORTS=8` 校验 + 单测；`ValidatedConfig` 携 `Vec<RuleEntry>`；`to_probe_config`→`to_data_plane()`（`:310-323`），复用 `cidr.rs` 的解析结果；规范化时 `RuleEntry.state_mask` 恒写 0；删除 `degraded` 的 `"rules"` 分支（`:154-163`） |
| `agent/src/cidr.rs` | 如当前只返回校验结果，则改为同时返回 `(bytes, len, family)` 供规范化复用，避免二次解析 |
| `agent/src/driver.rs` | `DataPlane::apply_config` 增 `rules: &[RuleEntry]`（`:190`）；bootstrap 空规则（`:148-160`） |
| `agent/src/agent_loop.rs` | `rules_execution: true`（`:336`）；apply 日志（`:914-924`）；ack 不再填 `degraded_features`（`:1094-1104`） |
| `agent/src/mock/mod.rs` | `RecordingApply` 实现新签名（`:1220`）；降级相关断言与注释（`:184-185`） |
| `agent/tests/{shutdown,deferred_config}.rs`、`agent/src/report.rs:1494` | 测试替身与字面量补字段 |
| `docs/Control-Agent-API-v2.md` | §4.3 `reason` 语义（`:469`）；§6.2 `dst_ports` ≤8（`:752`）；§6.3 能力表改为“`rules_execution=true` 时不再降级”（`:764-766`）；§7.2 不动 |
| `README.md` | ABI 表新增 `RuleEntry`/`RuleTable`/`ProbeConfig.config_generation`；已知限制 E6 行改写（`:611-613`）；聚合 CSV 说明（`:318-319` 的“恒为 pass/0”改口径） |
| `verification/TEST-PLAN.md` | `U-ABI` 行扩到 07/08，新增 `U-RULE-01..10`、`E-08/E-09`（`:183`、`:259-265`） |
| `verification/REPORT-e6.md` | 新建：分层结果、insn/性能数字、`key_hash` 向量复算、已知限制 |
| `docs/{STATUS,backlog,CHANGELOG}.md` | 收尾时按现有格式回填（PR3） |

**不改**：`agent/proto/control.proto`（`Rule`/`RuleMatch` 不动）、control-center Java/SQL、CSV 列定义、`SampleEvent`/`AggKey`/`AggValue` 布局、`STATS_LEN`。

## 7. 测试与验收矩阵

| 层 | 用例 | 断言 |
|---|---|---|
| L0 | `U-ABI-07` | `ProbeConfig` 32 B 且 `config_generation@4`；`RuleEntry` 72 B 逐字段偏移（含 `state_mask@15`、`family@64`、`protocol@65`）；`RuleTable` 2312 B |
| L0 | `U-RULE-01` | 空表（n=0）→ `default_action`、`rule_id=0`、`reason=0` |
| L0 | `U-RULE-02` | `family` ANY/4/6：v6 包不被 v4 规则命中，反之亦然 |
| L0 | `U-RULE-03` | `protocol` ANY/精确；ICMP/ICMPv6（`dst_port=0`）不被任何端口规则命中 |
| L0 | `U-RULE-04` | `src_prefix` /0 /8 /24 /32 边界；兄弟前缀（10.0.1.5 vs 10.0.2.0/24）不命中 |
| L0 | `U-RULE-05` | `family=ANY` + IPv4 前缀不命中首字节相同的 IPv6 地址（地址族闸门） |
| L0 | `U-RULE-06` | `dst_addr` 单地址；IPv4 零填充地址不与低 12 字节为 0 的 IPv6 地址混淆 |
| L0 | `U-RULE-07` | `dst_ports` 命中/不命中/多端口；`dst_port_count=0` 表示任意 |
| L0 | `U-RULE-08` | 全序语义：两条都匹配取 priority 更小者；首命中即返回 |
| L0 | `U-RULE-09` | `enabled=false` 不装载后，其后规则仍按 priority 顺序生效（规范化函数单测） |
| L0 | `U-RULE-10` | 结果三元组：命中 BLOCK → `(1, idx, 1)`；命中 PASS → `(0, idx, 1)`；未命中 → `(default, 0, 0)` |
| L0 | `U-RULE-11` | `state_mask` 写非 0 时匹配结果不变（E6-a 忽略该字节）；agent 规范化恒写 0 |
| L1 | agent 配置契约 | `dst_ports` 超过 8 个 → `config.invalid_document`；带 20 条规则 → `APPLIED` 且 `degraded_features` 为空；`rules_execution=true` |
| L1 | CSV schema | 聚合仍 16 列、列序不变；`action` ∈ {pass, block}、`rule_id` 为 1-based（`probe/tests/csv_schema.rs`） |
| L2 | 假 AggStore 管线 | 命中 BLOCK 的包生成 `action=block, rule_id=n` 行与带 `rule_id` 的样本；同五元组 pass/block 成两行；apply 先 flush 再翻代 |
| L3 | `E-08` 规则拦截端到端 | 下发 1 条 block-8080 规则 → 接收端 0 个包；聚合 CSV 有 `action=block, rule_id=1, count=N` 行；未命中流量仍 `action=pass` |
| L3 | `E-09` 规则热更新 | 换配置后新窗口按新规则、旧行已 flush；`generation` 单调推进且无 `STATS_CONFIG_MISSING` 增长 |
| 契约 | `key_hash` 向量复算 | 执行后用户态重建 B 行键，`key_hash == 2da4fcf4…`（`Control-Agent-API-v2.md:845-857`）；A 行仍为 `2bd34765…` |
| 回归 | 现有门禁 | 无规则配置下 `E-01..E-07` 全绿、行为与今天逐字节一致（`generation=0` 快路径） |

## 8. 交付顺序

| PR | 标题 | 内容 | DoD | 回退 |
|---|---|---|---|---|
| PR1 | `feat(common): 冻结 E6 规则执行 ABI` | §3 全部结构 + `evaluate()` + 布局单测 + README ABI 表 | 行为零变化（`generation` 恒 0）；`cargo xtask test --layer all` 全绿；`cargo xtask bpf` 通过 | 纯新增/纯字面量，revert 无残留 |
| PR2 | `feat(ebpf,agent): 执行规则并上报 capability` | `RULES` map、双缓冲 apply、agent 规范化与接线、`rules_execution=true`、L1/L2 用例 | `E-08` 真机通过；insn 数/性能数字附 PR；无规则路径 `E-01..E-07` 全绿 | 保留 `generation=0` 开关语义；revert 即回到纯观测 |
| PR3 | `test(verification): E6-a 证据与文档收尾` | `E-08/E-09` 固化、`key_hash` 向量断言、`REPORT-e6.md`、契约/README/TEST-PLAN/STATUS/backlog/CHANGELOG | 契约 §4.3/§6.2/§6.3 与实现一致；`REPORT-e6.md` 含实测数字 | 文档改动，revert 不影响代码 |

每个 PR 独立可合并：PR1 不改变任何运行时行为；PR2 无规则时与 PR1 前完全等价；PR3 只有证据与文档。

## 9. 风险与回退

| 风险 | 等级 | 处置 |
|---|---|---|
| verifier 拒绝常量切片 / 循环上界不可证 | 中 | PR2 第一步就 `cargo xtask bpf` + attach 冒烟；备选：把 `evaluate` 改为逐条 `#[inline(always)]` 谓词（内核内联、L0 仍测同一谓词函数） |
| LLVM 展开 32×16 字节比较导致 insn 膨胀 | 中 | 记录 `bpftool prog show` 前后 insn 数，超预算则拆 `#[inline(never)]` 比较函数 |
| 表写一半被读到 | 低 | generation 自校验 + 先写表后翻代；异常只降级到 `default_action` 并计 `STATS_CONFIG_MISSING` |
| 端口规则对非首分片/ICMP 不生效 | 中 | E6-a 明确记录为已知限制（fail-open）；E6-b 给 `REASON_FRAGMENT` 安全口径，E6-c 用首片缓存补齐端口并默认 drop 未命中（§12 第 6 条） |
| `CONFIG_VERSION` 变化影响 E-05 用例 | 低 | 扩展 E-05：`version != 2` 仍触发 `STATS_CONFIG_MISSING` 且 XDP_PASS |
| agent 侧签名变更波及 mock/测试替身 | 低 | PR2 一次性改完 `driver.rs`/`mock`/`tests`，`cargo xtask test --layer l1` 兜底 |
| 规则跨配置版本复用 `rule_index` 导致控制面展示错配 | 低 | 上报已带窗口 `config_version`，按版本关联文档；**不把 config 版本塞进 56 B 键**（键与 `key_hash` 已冻结） |

## 10. 已拍板决策（2026-12-12，PO 认可）

| # | 决策 | 结论 |
|---|---|---|
| D1 | E6 是否包含 fail-closed/分片封装丢弃 | **拆分**：E6-a 只执行规则；E6-b 等 PO 的 fail-open 决策（`README.md:518`） |
| D2 | 是否允许改 `ProbeConfig` 布局 | **允许，但利用 4..8 填充洞**：大小仍 32 B，仅新增 `config_generation@4`；`CONFIG_VERSION` 1→2 |
| D3 | `dst_ports` ABI 上限 | `MAX_RULE_PORTS = 8`；文档校验新增“超过 8 个拒绝”，契约 §6.2 同步 |
| D4 | E6-a 是否改 CSV | **不改**：`reason` 是 `rule_id != 0` 的纯函数，16 列不变；加 `reason` 列归 E6-b |
| — | `RULE_CAP` | 32（契约上限仍 20，留 ABI 余量） |
| — | 匹配顺序/身份 | 按 `priority` 升序首命中；`rule_index` 是身份、允许因 `enabled=false` 有洞 |
| — | 匹配逻辑位置 | `probe-common` 纯函数 + 常量长度切片，内核只做 map 访问与 verdict |

## 11. E6-b 的边界（不在本计划内，必须先解前置）

- **前置**：`README.md:518` 的 fail-open 决策由 PO + 安全拍板；`docs/backlog.md:31` 仍标“阻塞”。
- **内容**：`default_action=DROP` 解禁（契约 §6.3、`agent/src/config.rs:320`）；非首分片与不支持封装的安全丢弃；`REASON_DEFAULT_POLICY` / `REASON_FRAGMENT` / `REASON_ENCAP` 三个常量；`ProbeConfig.default_action` 成为真实策略。
- **与 E6-c 的归口**：首片学习/缓存查表/L4 级端口补齐属 **E6-c**（§12 第 6 条），E6-b 只消费其结果并定义 `REASON_FRAGMENT` 的触发口径，不重复实现分片解析。
- **必然的 ABI/CSV 连锁**：E6-b 一旦产生 `rule_id=0` 且 `action=block` 之外的原因码，16 列 CSV 会出现“除 reason 外完全相同的重复行”，因此必须把 CSV 从 16 列扩到 17 列（`action,reason,rule_id`，与契约 §4.4 顺序一致），并同步 `README.md` + `TEST-PLAN.md` + L1/L2 断言。
- **不在本计划验收范围**：`key_hash` 不变，控制面无需改动。

## 12. 开放项与后续任务（forward-compat）

TCP/UDP 单接口 ingress 的只观测实现及进入规则前的待定策略见[流观测契约](E7-ingress-flow-observation.md)。

1. `E-08/E-09` 是否进默认 e2e（带特权容器；当前默认 `cargo xtask e2e` 覆盖 E-01..E-07）。
2. PR1 合入时 `CONFIG_VERSION` 已变 2，是否需要先在 `STATUS.md` 记一条“main 上出现 version=2 但 generation 恒 0”的过渡说明。
3. `dst_ports` 上限 8 是否写进契约 §6.2 正文（而不是只在校验表备注）。
4. insn/吞吐基线取哪台环境（真机特权容器 vs k3d），PR2 在 PR 描述里固定口径。
5. **状态检测的 forward-compat（已占位，不在 E6-a 实现）**：结构上留好三处——① `config_generation` 让状态策略等按代生效的表能与规则表**同代原子翻转**；② `RuleEntry.state_mask`（offset 15，E6-a 恒 0、不参与匹配）预留状态位掩码（NEW/ESTABLISHED/RELATED/INVALID）；③ `evaluate()` 之后固定的 `apply_policy_stage()` 阶段。报表若需要“新连接/已建立”维度，`AggKey.pad[5]` 与 `SampleEvent.reserved` 足够扩维且不改 56/64 B，但必须同步改 `AggKey::from_sample`，否则样本去重会错；扩维字节恒 0 时已发布的 A/B `key_hash` 向量仍有效，非 0 行才需新增向量（CSV 亦需加列）。真实成本不在 ABI：状态 map 至少 **+1 次每包 lookup**（且无法整表一次查完），memlock 另算（conntrack 1M × ~40 B ≈ 40 MB，而 `AGG` 已占 96 MB），同一条流的多核首包竞争需要 `bpf_spin_lock` 或 per-CPU 近似（现在数据面无锁无原子）；状态 map 的键必须**独立于 `window_id`**（10 s 窗口 ≠ 连接寿命）。DPI/L7 状态超出当前 XDP 解析深度，**不属于兼容范围**，要换数据面位置。
   - **挂点无关性（E6 阶段不碰 TC，但保留未来扩展）**：① 状态层与挂点解耦——状态位/语义、UNKNOWN 与淘汰（LRU/TTL）语义、TTL 口径写进契约，`state_mask` 只约定位语义、不绑定实现，状态来源将来可在 XDP 与 TC 之间替换；② 状态表键与挂点/窗口无关（5 元组 + 预留方向字段，独立于 `window_id`），共享、非 per-CPU，热路径只读、仅在首包/状态转移/过期时写；③ 决策分级（`evaluate()` 无状态、`apply_policy_stage()` 有状态）保证换状态来源不动规则匹配与报表；④ 将来接入 TC（双向 established / RELATED / 准确超时 / 复用 nf_conntrack）只替换状态来源或增加 egress 挂点，须补 ADR 与契约/`CONFIG_VERSION` 版本；E6 各 PR 不引入 TC 程序、TC attach、map pinning、`bpf_ct_*` kfunc 或 per-CPU 状态表。
6. **分片缓存 + L4 级重组（E6-c，forward-compat 设计；PO 2026-12-12 拍板 D5–D8）**
   - **目标与边界**：把 IPv4/IPv6 分片的 L4 头补齐到与未分片报文同形，使端口规则与 5 元组聚合对分片流量同样成立。只做“首片学 L4 头 → 同 ID 分片补端口”，**不做 payload 重组**：L4 头必在首片（TCP/UDP/SCTP/DCCP 的端口在 L4 头前 4 B，IPv4 首片负载 ≥8 B）；payload 重组需要缓冲、乱序重排、重叠校验与重注入，XDP 没有重注入能力，属于 tc/内核栈方案。
   - **已拍板**：D5 未命中默认 **drop**（fail-closed；`pass` 模式可绕过端口规则，只在明确接受该风险时配置）；D6 容量 **64K 条**、TTL **2 s**（`frag_ttl_ms` 默认 2000）；D7 IPv6 扩展头范围：**仅当 base Next Header 链上出现 Fragment 头时才遍历**，有界 ≤8（HBH 0 / Routing 43 / DestOpt 60 / Fragment 44；AH 51 按长度跳过，ESP 50 停止视为不可解析），不含 Fragment 的链保持现状（`protocol` 仍报 base Next Header），避免改变非分片 IPv6 的既有口径；D8 缓存值带 `tcp_flags`（供 E7 状态检测复用，其余协议记 0）。
   - **结构**：`FRAG_CACHE: LruHashMap<FragKey, FragValue>`（`BPF_MAP_TYPE_LRU_HASH`），跨 CPU 共享。键由地址族、协议、源/目的地址和分片 ID 组成。IPv4 ID 零扩展，IPv6 ID 保留 32 位。值包含网络序端口、TCP flags、最终协议和 `bpf_ktime_get_ns()` 时间戳。时间差不大于 `frag_ttl_ms × 1_000_000` ns 时命中。map 实测内存见 [E6 报告](../../verification/REPORT-e6.md#82-verifier-与性能)。
   - **pipeline**：`parse`（E6-c 扩展 IPv6 Fragment）→ `frag_resolve`（首片 `offset=0 && MF=1` 写缓存并照常解析；非首片查缓存补端口，miss 计 STATS 并按 `frag_policy` 处置）→ `evaluate` → `apply_policy_stage`。`frag_resolve` 位于 generation 判定之外（聚合也要端口）；非分片包在 parse 后即知 frag 位，零额外 lookup（符合 §5.4 预算）。
   - **实现状态**：C1 已于 #79（`1c7ff6e`）合入，E7 已于 #80（`b94ab1e`）合入。当前工作树完成 C2/C3，启用 `FRAG_CACHE`、generation 外的端口补齐和分片策略。配置 v3 的 `frag_policy@27`、`frag_ttl_ms@28` 使用原尾部 5 B，`ProbeConfig` 为 32 B。`STATS_LEN=14`，分片使用已有索引 4–7，E7 使用 8–13。`SampleEvent`、`AggKey`、`RuleEntry`、`RuleTable` 布局及 CSV 列数继续使用既有契约。
   - **IPv6 键细节**：直接承载 TCP/UDP 时 `FragKey.proto` 是 L4 协议。Fragment 后仍有扩展头时，非首片无法读取最终 L4 协议，因此键使用所有分片共有的 Fragment Next Header；值在原填充字节保存最终 `protocol`，命中后一起补齐。`FragKey`/`FragValue` 大小为 40/16 B。E-10 覆盖 Fragment→Destination Options→UDP 链。无 Fragment 的链保留 base Next Header，原子分片（offset=0、M=0）沿用该口径且不会学习缓存。
   - **策略细节**：默认 drop 的未解析非首片在策略阶段覆盖规则判决，写 `action=block, rule_id=0, reason=0` 并递增专用计数。显式 pass 继续匹配没有端口谓词的规则，端口谓词全部跳过。首片只在端口满足 IP 声明长度与实际帧边界时学习，TCP flags 来自完整 TCP 头。缓存不刷新命中时间，同 ID 最后一次成功的首片写入生效。
   - **风险**：IPv4 ID 回绕/伪造首片可污染缓存（last-write-wins）→ 短 TTL + 有限容量 + 默认 drop 兜底；乱序（非首片先到）无法缓冲等待（XDP 无重注入），按 miss 处置；坏 checksum 分片也能学端口（不做 payload 校验，接受并记录）。
   - **测试**：新增 `E-10`（首片→非首片命中端口规则与聚合归并；乱序；无首片；IPv6 分片；TTL 过期/ID 复用）与 `E-11`（只发非首片绕过尝试被 drop、伪造首片边界）；L0 加 `U-FRAG-01..`（分片解析、缓存键构造、TTL、flags 语义）；insn/性能数字进 `REPORT-e6.md`。
   - **拆分**：C1 `parse` 扩展 + `L3Info` + STATS（只增加“看得见分片”，行为不变）→ C2 `FRAG_CACHE` + `frag_resolve` + pipeline 接线 → C3 `frag_policy`/TTL 默认 + E6-c 测试 + README/契约/聚合语义收尾。E6-c 不在本文件 E6-a 的 PR1–PR3 内。
