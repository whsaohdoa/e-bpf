# e-bpf — XDP 观测数据面 + 控制中心（Train 0）

本仓库包含两个可以独立构建、独立运行的部分：

| 部分 | 技术栈 | 入口 | 状态 |
|---|---|---|---|
| `probe/` 数据面 | Rust（aya）+ eBPF（`bpfel-unknown-none`） | 本文件 | 可用：窗口聚合 + 两份 CSV，L0–L3 测试 |
| `control-center/` 控制面 | Spring Boot 4.1.2 / Java 21 + Postgres 17 + Vite/React + compose/k3d | [`control-center/README.md`](control-center/README.md) | `control.agent.v2.AgentControl` gRPC 服务端已实现六个方法（`Watch` 仍 `UNIMPLEMENTED`），管理面 API 尚未实现 |

两者**已端到端打通**：Rust 侧 `probe-agent` 会说 gRPC 并上报聚合与窗口样本（E8，见「控制面通信（Train 0）」），`control-center/` 的 `AgentControl` 已实现六个方法（`Watch` 仍 `UNIMPLEMENTED`）；k3d 侧的 `cc-agents` 命名空间与特权 `probe-agent` Pod 已由 E8/E10 接线，E8-5 本地 k3d 实跑 `report_sample=33`（证据见 [`verification/REPORT-e8.md`](verification/REPORT-e8.md)）；`control-mock` 仍只用于本地联调（dev-only），不是生产控制面。`probe` 二进制本身仍只写本地 CSV、不上报。逐项当前状态的唯一权威是 [`docs/STATUS.md`](docs/STATUS.md)。
改代码看 `CONTRIBUTING.md`（构建、测试分层、门禁、真机验证），硬性约定与禁区看 `AGENTS.md`。

本文其余部分只讲 `probe/`。

## 概述

在 XDP ingress 观察流量：解析 Ethernet →（可选 802.1Q/802.1ad VLAN）→ IPv4 **或**
IPv6，必要时取 TCP/UDP 端口，然后在**内核 per-CPU 哈希表里按窗口聚合**，只把每个
`(window_id, AggKey)` 的**首包样本**（64 字节）经 ringbuf 送给用户态。用户态按固定
周期扫描、合并各 CPU 槽位、关闭已结束的窗口，最终写出两份 CSV：

- **样本 CSV**（`--out`，7 列）：每窗口每键最多一行，记录首包五元组。
- **聚合 CSV**（`--agg-out`，16 列）：每窗口每键一行，`count` 是该窗口内该键的**完整
  包数**。

`probe` CLI 以 generation 0 运行，默认放行。`probe-agent` 下发规则后，只有命中 `BLOCK` 才返回 `XDP_DROP`，被拦截的包也参与聚合与采样。

```
            NIC / veth ingress
                    │
                    ▼
    ┌───────────────────────────────────────────────┐
    │ probe-ebpf（XDP，PASS / DROP）                 │
    │  parse Ethernet → [VLAN×2] → IPv4 / IPv6      │
    │  每包恰好一次 bpf_ktime_get_ns()               │
    │  window_id = ts_ns / CONFIG.window_ns          │
    │  AGG[window_id, AggKey]++（per-CPU 哈希）       │
    │  本 CPU 本窗口该键首包 → SAMPLES ringbuf（64B） │
    │  样本预留失败 → STATS[SAMPLE_FAILED]++          │
    └───────────┬───────────────────────┬───────────┘
                │ CONFIG / RULES（按代更新） │ SAMPLES ringbuf 256 KiB
                ▼                       ▼
    ┌───────────────────────────────────────────────┐
    │ probe（用户态，tokio）                         │
    │  写 CONFIG → 回读 → attach XDP                 │
    │  每 --flush-ms 收样本、按 (window_id, key) 去重 │
    │  每 --scan-ms 扫 AGG：读槽位 → 合并 → 删除      │
    │  关闭条件：window_end + grace ≤ now            │
    │  → packets.csv（样本） + aggregates.csv（聚合） │
    └───────────────────────────────────────────────┘
```

## 代码布局

五个 crate，依赖方向单向（`probe` / `probe-ebpf` / `testkit` → `probe-common`）：

```
probe-common/   唯一 ABI 定义（no_std）：SampleEvent / AggKey / AggValue / ProbeConfig + 布局单测
probe-ebpf/     XDP 数据面（no_std）：解析、CONFIG、per-CPU 聚合、首包样本、STATS
probe/          用户态：CLI、CONFIG 下发/回读、attach、ringbuf 与 AGG 扫描、CSV 落盘
testkit/        e2e 共用件：AF_PACKET 发帧、veth/命名空间辅助、CSV 断言
xtask/          开发入口 `cargo xtask`：分层测试、BPF 构建、e2e、发帧、报告
```

完整文件清单、「按职责找文件」表与控制中心的目录说明见 `CONTRIBUTING.md#4-代码地图`。

## 数据面流程

1. **入口**：`probe(ctx)` 调用 `try_probe`，按优先级升序取首条匹配规则，默认 `XDP_PASS`。没有 per-packet 日志、格式化或动态分配。
2. **解析**：Ethernet(14 B) → 最多两层 `0x8100`/`0x88A8` VLAN（每层 4 B）→ 按内层
   ethertype 分流：`0x0800 → IPv4`、`0x86DD → IPv6`。其它 ethertype、截断包、
   version/ihl 非法的包直接 `XDP_PASS`，不产生聚合、不产生样本。
3. **时间戳**：解析成功后**每包只调用一次** `bpf_ktime_get_ns()`。同一个 `ts_ns`
   同时用于 `window_id = ts_ns / window_ns` 和 `first_seen`/`last_seen`，因此样本里的
   `ts_ns` 与聚合时间戳来自同一时基。
4. **读取 CONFIG**：`CONFIG[0]` 是用户态 attach 之前写入的 `ProbeConfig`；数据面读取
   `window_ns` 与两个前缀长度。CONFIG 缺失/非法时使用安全回退：`window_ns == 0` →
   `DEFAULT_WINDOW_NS = 10 s`，前缀长度越界则 clamp，并累加
   `STATS[STATS_CONFIG_MISSING]`。分片配置不可用时采用默认 drop 和 2000 ms。
   分片解析后先查表或学习端口，再执行规则与分片策略。该步骤也适用于 generation 0。
5. **聚合**：构造 `AggKey`（源前缀按 CONFIG 里对应 family 的长度掩码，`direction`
   恒为 `DIRECTION_INGRESS = 1`；`action`/`rule_id`/`reason` 来自规则判决——命中 BLOCK 规则为
   `block`/1-based `rule_id`/`1`，命中 PASS 规则为 `pass`/1-based `rule_id`/`1`，
   普通未命中时为 `pass`/`0`/`0`，未解析非首片触发 drop 时为 `block`/`0`/`0`），
   在 per-CPU `AGG` 哈希表里 `count += 1` 并更新 `first_seen`/`last_seen`。
   `count` 从 0 变成 1 的那个包就是“本 CPU、本窗口、该键的首包”。
6. **样本**：仅首包尝试 `SAMPLES.reserve::<SampleEvent>()` 写一条恰好 64 B 的记录；
   ringbuf 满时累加 `STATS[STATS_SAMPLE_FAILED]`，并把该槽位的
   `AggValue.sample_dropped` 置 1。样本失败**不影响 count**，也不改变规则判决。
7. **统计**：`STATS` 是 per-CPU array，索引见下；用户态退出时按 CPU 求和。

`AGG` 满（插入失败）时累加 `STATS[STATS_AGG_OVERFLOW]` 并跳过该包的样本尝试，数据面
继续运行；本阶段不做 LRU/淘汰，容量由窗口时长与键基数决定。

## map 契约

| map | 类型 | 条目数 | key | value | 说明 |
|---|---|---:|---|---|---|
| `CONFIG` | `Array` | 1 | `u32` 索引 | `ProbeConfig`（32 B） | attach 前初始化，更新时回读校验，数据面只读 |
| `RULES` | `Array` | 2 | `u32` 索引 | `RuleTable`（2312 B） | agent 更新时先写入并校验下一代槽位，再切换 CONFIG |
| `AGG` | `PerCpuHashMap` | 131072 | `AggKey`（56 B） | `AggValue`（32 B） | 每 CPU 独立计数；窗口结束后由用户态读走并删除 |
| `SAMPLES` | `RingBuf` | 256 KiB | — | `SampleEvent`（64 B） | 每 CPU 每窗口每键最多一条首包样本 |
| `FLOWS` | `Array` | 16384 个桶，关闭时 1 个 | `u32` 桶索引 | 200 B，含锁及 4 个流槽 | TCP/UDP 共用，容量上限 65536 流 |
| `FRAG_CACHE` | `LRU_HASH` | 65536 | `FragKey`（40 B） | `FragValue`（16 B） | 跨 CPU 共享，首片更新时间戳，同键最后一次成功写入生效 |
| `STATS` | `PerCpuArray` | 14 | `u32` 索引 | `u64` | per-CPU 计数器，索引见下表 |

**本阶段没有 `DROPS` map**：样本预留失败已并入 `STATS[STATS_SAMPLE_FAILED]`，退出统计
里的 `kernel_dropped` 就是它，字段名沿用旧实现以兼容验证脚本。

`STATS` 的索引由 `probe-common` 定义。

| 索引 | 常量 | 含义 |
|---:|---|---|
| 0 | `STATS_PACKETS_TOTAL` | 成功解析的包数（所有 CPU 求和 = `packets_total`） |
| 1 | `STATS_AGG_OVERFLOW` | `AGG` 插入失败次数 |
| 2 | `STATS_SAMPLE_FAILED` | 样本 ringbuf 预留失败次数（= 退出统计的 `kernel_dropped` / `sample_failed`） |
| 3 | `STATS_CONFIG_MISSING` | 使用回退配置的包数（不进入固定 stdout 行，供扩展） |
| 4 | `STATS_FRAG_FIRST` | 已识别的 IPv4/IPv6 首片数，可从 map 读取 |
| 5 | `STATS_FRAG_HIT` | 非首片从未过期的缓存补齐端口 |
| 6 | `STATS_FRAG_MISS` | 非首片未查到缓存或缓存已过期 |
| 7 | `STATS_FRAG_DROP_UNRESOLVED` | 未解析非首片被分片策略丢弃，仍计入聚合和采样 |
| 8 | `STATS_FLOW_FIRST` | 新建方向流槽，包含淘汰后重新出现的流 |
| 9 | `STATS_FLOW_REPEAT` | 命中尚在空闲 TTL 内的同向元组 |
| 10 | `STATS_FLOW_EXPIRED` | 命中已超时的同向流槽，重新开始观察 |
| 11 | `STATS_FLOW_UNKNOWN` | `PASS` 的 IP 包无法取得可靠 TCP/UDP 元组 |
| 12 | `STATS_FLOW_UPDATE_FAILED` | 可追踪包无法取得流桶，跳过更新 |
| 13 | `STATS_FLOW_REPLACED` | 首次观测复用了已有流槽，属于 `FLOW_FIRST` 的子集 |

> **内存注意**：`AGG` 是 per-CPU 哈希，值区大小按 CPU 数放大。本环境（20 vCPU）
> 实测 `bpftool map show`：`AGG` memlock = **100,664,832 B（96.0 MiB，约 768 B/元素）**，
> `SAMPLES` 275,864 B、`CONFIG` 416 B、`STATS` 1,728 B，四个 map 合计约 **96.3 MiB**。
> 估算公式为 `key 56 B + value 32 B × CPU 数 + 内核元素头`，CPU 更少时近似线性下降；
> 数值来源与复现命令见 `verification/REPORT-aggregation.md` §4.3。

## ABI 布局

`probe-common/src/lib.rs` 是内核与用户态**唯一**的结构定义，`#[repr(C)]`、`Copy`、
无指针；`probe-common` 的 `cargo test` 用 `offset_of!` 逐字段钉住布局，任何漂移都会
让单测失败。

### `SampleEvent`（64 B，ringbuf 记录）

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `ts_ns` | `u64` | `bpf_ktime_get_ns()`（CLOCK_MONOTONIC，ns） |
| 8 | `window_id` | `u64` | `ts_ns / window_ns`，内核用 CONFIG 的 `window_ns` 计算 |
| 16 | `src_addr` | `[u8;16]` | 网络序原始字节；IPv4 左对齐、其余补 0 |
| 32 | `dst_addr` | `[u8;16]` | 同上 |
| 48 | `src_port` | `u16` | 网络序；ICMP/ICMPv6 或无 L4 头时为 0 |
| 50 | `dst_port` | `u16` | 网络序；同上 |
| 52 | `protocol` | `u8` | IPv4 protocol / IPv6 base header 的 Next Header |
| 53 | `family` | `u8` | 4 = IPv4，6 = IPv6 |
| 54 | `action` | `u8` | 规则判决动作：`ACTION_PASS = 0` / `ACTION_BLOCK = 1`；`config_generation = 0` 时恒 0 |
| 55 | `reason` | `u8` | `REASON_NONE = 0` / `REASON_RULE_MATCH = 1`；`config_generation = 0` 时恒 0 |
| 56 | `rule_id` | `u32` | 命中规则的 1-based 下标；未命中或 `config_generation = 0` 时 0 |
| 60 | `reserved` | `u32` | 恒 0 |

`size_of == 64`、`align_of == 8`。**结构中不存在版本字段**，也没有对应的版本常量。

### `AggKey`（56 B，per-CPU `AGG` 的 key）

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `window_id` | `u64` | 窗口索引 |
| 8 | `rule_id` | `u32` | 命中规则的 1-based 下标；未命中或 `config_generation = 0` 时 0 |
| 12 | `direction` | `u8` | `DIRECTION_INGRESS = 1` |
| 13 | `family` | `u8` | 4 / 6 |
| 14 | `src_prefix` | `[u8;16]` | 已按前缀长度掩码；IPv4 左对齐 |
| 30 | `dst_addr` | `[u8;16]` | 目的地址原始字节 |
| 46 | `dst_port` | `u16` | 网络序；0 表示 ICMP/无端口 |
| 48 | `protocol` | `u8` | IPv4 protocol / IPv6 Next Header |
| 49 | `action` | `u8` | `0` = pass，`1` = block（规则判决） |
| 50 | `reason` | `u8` | `0` = 无原因，`1` = 规则命中 |
| 51 | `pad` | `[u8;5]` | 显式补齐，恒 0 |

`size_of == 56`、`align_of == 8`。**字段顺序是有意调整过的**：把 `rule_id` 放在
`window_id` 之后，随后才是字节字段与 16 B 数组，可以在保持自然对齐的同时把记录压到
56 B；若按“逻辑顺序”（`window_id, direction, family, ...` 最后放 `rule_id`）补齐会
变成 64 B。`pad` 必须显式写 0——否则未初始化的填充字节会把同一个逻辑键拆成多个 map
条目。

### `AggValue`（32 B）与 `ProbeConfig`（32 B）

| 结构 | offset / 字段 | 类型 | 说明 |
|---|---|---|---|
| `AggValue` | 0 `count` | `u64` | 本 CPU 本键本窗口的包数 |
| | 8 `first_seen` | `u64` | 该 CPU 上最早 `ts_ns` |
| | 16 `last_seen` | `u64` | 该 CPU 上最晚 `ts_ns` |
| | 24 `sample_dropped` | `u8` | 该键的样本预留失败过 |
| | 25 `degraded` | `u8` | 预留（Train 0 恒 0） |
| | 26 `pad` | `[u8;6]` | 恒 0 |
| `ProbeConfig` | 0 `version` | `u32` | `CONFIG_VERSION = 3`，启动时校验内核配置布局 |
| | 4 `config_generation` | `u32` | 按代生效配置的代号；0 = 无（规则表不装载），非 0 时须与 `RuleTable.generation` 精确相等，槽位 `& 1` |
| | 8 `window_ns` | `u64` | 窗口宽度；0 触发内核回退 `DEFAULT_WINDOW_NS` |
| | 16 `grace_ns` | `u64` | 窗口结束后的宽限期（用户态扫描使用） |
| | 24 `ipv4_prefix_len` | `u8` | 0..=32 |
| | 25 `ipv6_prefix_len` | `u8` | 0..=128 |
| | 26 `default_action` | `u8` | 未匹配规则的默认动作（Train 0 恒 pass） |
| | 27 `frag_policy` | `u8` | 0 = drop（默认），1 = 继续执行无端口谓词的规则 |
| | 28 `frag_ttl_ms` | `u32` | 缓存有效期，正整数，默认 2000 ms |

### `RuleEntry`（72 B）与 `RuleTable`（2312 B，E6-a PR1 冻结）

E6-a 在 `probe-common` 冻结数据面规则 ABI 与纯函数 `evaluate()`。PR1 冻结 ABI、PR2 完成内核
接线：数据面按 `ProbeConfig.config_generation` 选 `RULES[2]` 双缓冲表，只有表的 `generation`
与之精确相等且非 0 时才执行规则；`config_generation = 0`（bootstrap）时行为与之前
逐字节一致——0 次额外 lookup、恒 `XDP_PASS`。

`RuleEntry` 逐字段：

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `rule_index` | `u32` | 1-based 规则身份，落 `AggKey.rule_id`；0 = 空槽 |
| 4 | `priority` | `u32` | 1..=1000，仅诊断；匹配顺序是数组顺序（表按 priority 升序装载） |
| 8 | `dst_port_count` | `u8` | `dst_ports` 有效个数 0..=8 |
| 9 | `src_prefix_len` | `u8` | 0..=32/128；仅 `has_src_prefix=1` 时有效 |
| 10 | `src_family` | `u8` | 前缀地址族 4/6，与 `family` 无关 |
| 11 | `dst_family` | `u8` | 目的地址族 4/6；仅 `has_dst=1` 时有效 |
| 12 | `action` | `u8` | `ACTION_PASS=0` / `ACTION_BLOCK=1` |
| 13 | `has_src_prefix` | `u8` | 0 = 不限源，1 = 匹配 `src_prefix` |
| 14 | `has_dst` | `u8` | 0 = 不限目的地址，1 = 匹配 `dst_addr` |
| 15 | `state_mask` | `u8` | E6-a 恒 0 且不参与匹配；状态检测预留 |
| 16 | `src_prefix` | `[u8;16]` | 已掩码网络序字节；IPv4 左对齐补 0 |
| 32 | `dst_addr` | `[u8;16]` | 网络序原始字节；IPv4 左对齐补 0 |
| 48 | `dst_ports` | `[u16;8]` | 网络序；`[dst_port_count..]` 恒 0 |
| 64 | `family` | `u8` | 包地址族谓词：0 = 任意，4/6 精确匹配 |
| 65 | `protocol` | `u8` | IANA 协议号谓词：0 = 任意，否则精确匹配 |
| 66 | `pad` | `[u8;6]` | 恒 0 |

`size_of == 72`、`align_of == 4`。

`RuleTable` 是 `RULES[2]` 双缓冲的 map value：

| offset | 字段 | 类型 | 说明 |
|---:|---|---|---|
| 0 | `generation` | `u32` | 须与 `ProbeConfig.config_generation` 精确相等才可用 |
| 4 | `count` | `u32` | 有效规则数 0..=20；数据面夹取到 `RULE_CAP = 32` |
| 8 | `rules` | `[RuleEntry; 32]` | 按 priority 升序；空槽全 0（`rule_index = 0`） |

`size_of == 2312`、`align_of == 4`。L0 用例 `U-ABI-07/08`、`U-RULE-01..11` 钉死上述偏移与
`evaluate()` 语义。配置 v2 使用 4..8 存放 `config_generation`，v3 再使用 27..32 存放分片配置。

### 兼容政策（本阶段硬性约定）

- **没有事件版本号，也不承诺跨构建兼容**。eBPF 对象在编译期通过
  `include_bytes_aligned!` 嵌进 `probe` 二进制，对象与 loader 永远来自同一次构建；
  任何布局改动都是破坏性改动，**必须整仓重新编译**。
- 不要用新 `probe` 配旧对象，也不要用旧 `probe` 读新对象。
- 只有将来 eBPF 对象需要**脱离 loader 独立分发**时，才重新引入版本字段，并从 0 开始
  计数。
- 用户态仍然保留防御：ringbuf 记录长度必须**恰好** `size_of::<SampleEvent>() == 64`
  （更短或更长都判为 `malformed`，绝不按错误布局解析）；`family` 必须是 4 或 6；
  样本的窗口归属用**写入 CONFIG 的同一个 `window_ns`** 复核。

## 解析与 L4 端口

```
Ethernet(14B) → [802.1Q/802.1ad ×2，各 4B] → ethertype ┬ 0x0800 → IPv4 ─┐
                                                       └ 0x86DD → IPv6 ─┤
                                          其它 / 截断 / 非 IP → XDP_PASS │
                                                                        ▼
                                            frag_resolve → evaluate → apply_policy_stage
                                                        → AggKey + 首包 SampleEvent → verdict
```

- **VLAN**：最多两层，按**内层** ethertype 判定 IP 版本；`0x8100 → 0x86DD`（IPv6
  over VLAN）同样支持。
- **IPv4**：校验 `version == 4`、`ihl >= 5`，并用 `data_end` 检查 `l3_offset + ihl*4`
  在包内（IPv4 options 不会越界）。地址按 4 个原始字节左对齐拷贝到 16 B 字段。
- **IPv6**：最多扫描 8 个 Hop-by-Hop、Routing、Destination Options、Fragment 或 AH 头，
  遇到 ESP 停止。没有 Fragment Header 的报文继续使用 base Next Header。有效首片及缓存
  命中的非首片使用解析出的内层协议。
- **分片**：offset 为 0 且 more-fragments 置位的 TCP/UDP 首片，只有其网络序端口落在声明
  的 IP 长度和实际帧内时才学习。命中的非首片用相同的端口和协议进入现有聚合键。
  未命中或过期的非首片以零端口聚合，默认判决 `block`（`rule_id=0`），同时递增
  `frag_drop_unresolved`。明确配置 pass 时跳过端口谓词，其他规则继续执行。
- 所有地址都是**网线上的原始字节**（网络序）：不做字节序转换，不使用 IPv4-mapped
  IPv6；用户态用 `Ipv4Addr::new` / `Ipv6Addr::from` 解码，端口用 `from_be` 还原。

## 聚合窗口与样本语义

- **窗口**：`window_id = ts_ns / window_ns`，窗口 `w` 覆盖
  `[w * window_ns, (w + 1) * window_ns)`。用户态把单调时钟换算成 wall-clock 毫秒后
  写出 `window_start_ms` / `window_end_ms`（`end` 为开区间）。
- **窗口相位由 `bpf_ktime_get_ns()` 决定**：`window_id` 是对内核单调时钟（开机的
  ktime）做整除，所以窗口边界**不是** wall-clock 的整秒/整十分边界，边界通常落在任意
  毫秒；wall-clock 只用于展示，不参与窗口划分。按时间断言的脚本应基于 ktime/相对
  关系（或先对齐到固定相位），不要假设 `window_start_ms % 1000 == 0`。
- **首个窗口可能开始于进程启动之前**：第一个包所属窗口在 probe 启动前就已开始是正常
  现象。`Clock` 会保留启动时刻与包时间戳之间的**负向偏移**，因此
  `window_start_ms` 可以早于进程启动时间，而 `window_end_ms - window_start_ms`
  **恒等于 `--window-ms`**（两者都按同一偏移换算）；只有早于 Unix epoch 的极端值才会
  clamp 到 0。
- **关闭**：窗口 `w` 在 `(w + 1) * window_ns + grace_ns <= now` 时关闭。扫描每
  `--scan-ms` 进行一次，只处理已关闭窗口；`AggTable` 维护已上报水位线，即使某个空
  窗口没有流量也会推进水位线，避免旧窗口被“重新发现”后重复上报。
- **合并**：同一 `(window_id, AggKey)` 在多个 CPU 上各有一个槽位；`count` 求和，
  `first_seen` 取最小、`last_seen` 取最大，`sample_dropped`/`degraded` 取逻辑或。
  **只有 `count > 0` 的槽位参与时间戳计算**：值为全零的槽位（计数竞争落败）不会被
  当成“1970 年”污染 `first_seen`。
- **先收集后删除**：扫描先把槽位读入内存并合并，再对读过的 key 执行 `delete`；
  删除发生在上报之后，尽量缩小“已读未删”窗口。
- **样本去重**：首包样本在每 CPU 上各写一次，且两个源地址可能落在同一个掩码前缀键
  上，所以样本行可能重复。用户态按 `(window_id, AggKey)` 去重，**保留 `ts_ns` 最小
  的那条**；聚合键用同一个回读的 `ProbeConfig` 前缀长度重建
  （`AggKey::from_sample`），保证与内核键逐字节一致。
- **迟到数据**：`window_id` 已低于等于水位线的槽位/样本不再打开旧窗口，计入
  `late_dropped`，同时保证同一窗口不会写出第二行。
- **退出**：收到 SIGINT/SIGTERM 后：最后一次样本 drain → 扫描 `AGG` 全部剩余键 →
  **所有未上报窗口**（含已过 `end + grace` 但还没来得及被扫描上报的窗口）按
  `window_complete = 0` 写出 partial 行 → 写出剩余待写样本 → flush 两份 CSV → 读
  `STATS` → detach XDP → 打印统计。**SIGKILL 可能丢失尚未 flush 的 partial 数据**。
- **周期指标**：运行期间每 5 s 用 `info!` 打印一次 `metrics:` 行（累计
  `packets_total`、当前 `agg_keys`、`agg_overflow`、`sample_failed`、
  `late_dropped`，以及上次扫描耗时 `scan_ms` 与配置的 `scan_interval_ms`），
  便于在线观察；数据面本身不产生日志。

## CLI 参数

| 参数 | 默认值 | 说明 |
|---|---|---|
| `--iface <dev>` | `lo` | attach XDP 的网卡；一个进程只 attach 一个接口 |
| `--flow-tracking` | 关闭 | 观测通过规则的 TCP/UDP ingress 流，见[流观测契约](docs/design/E7-ingress-flow-observation.md) |
| `--out <path>` | `/workspace/packets.csv` | 样本 CSV；父目录自动创建 |
| `--agg-out <path>` | `/workspace/aggregates.csv` | 聚合 CSV；父目录自动创建 |
| `--sink <csv>` | `csv` | 存储后端；`csv` 是当前唯一实现 |
| `--flush-ms <n>` | `500` | ringbuf 轮询 / 批量 flush 周期，必须 > 0 |
| `--append` | 关闭 | 追加而不是截断；两个 CSV 都只在一个进程启动时处理一次 |
| `--window-ms <n>` | `10000` | 聚合窗口宽度（毫秒）；下发 CONFIG 时换算为 ns |
| `--grace-ms <n>` | `2000` | 窗口结束后的宽限期（毫秒） |
| `--scan-ms <n>` | `1000` | 用户态扫描 `AGG` 的周期（毫秒） |
| `--src-prefix-v4 <n>` | `24` | IPv4 源前缀长度（0..=32） |
| `--src-prefix-v6 <n>` | `64` | IPv6 源前缀长度（0..=128） |

启动顺序是 **加载 eBPF 对象 → 写 `CONFIG` → 回读校验 → load/attach XDP**。回读值
（`window_ns`、两个前缀长度）是用户态后续扫描、窗口边界和 CSV 渲染的**唯一**来源，
不会使用第二份本地常量；`--window-ms`/`--grace-ms`/前缀参数只在下发 CONFIG 时使用一次。
回读不一致（写失败或值不符）时启动直接失败，**不会在 CONFIG 未生效的情况下 attach**。

不指定 `--append` 时，启动会截断两个 CSV 并重写表头；指定 `--append` 时保留旧内容，
仅当文件长度为 0 时写表头。两个后端都用 `O_APPEND` 打开文件，因此 veth 两端各起一个
probe 写同一份 CSV 时行不会互相覆盖；跨进程的行序不确定。

## CSV 格式与示例

### 样本 CSV（7 列，固定顺序）

```
ts_unix_ms,iface,src_ip,dst_ip,src_port,dst_port,protocol
```

- `ts_unix_ms`：用户态启动时采样一次 `SystemTime` 与 `CLOCK_MONOTONIC` 的偏移，把
  内核 `bpf_ktime_get_ns()` 换算成 Unix 毫秒；不是每包 syscall。
- `src_ip` / `dst_ip`：IPv4 点分十进制；IPv6 为 RFC 5952 压缩格式。
- `src_port` / `dst_port`：**始终是整数**，ICMP/ICMPv6 为 `0`（不是空字段、不是空
  字符串；解析器可以无条件按整数读取第 5/6 列）。
- `protocol`：IPv4 协议号（1 = ICMP，6 = TCP，17 = UDP）或 IPv6 base header 的
  Next Header（58 = ICMPv6）。

示例（数值仅示意）：

```csv
ts_unix_ms,iface,src_ip,dst_ip,src_port,dst_port,protocol
1793452928885,veth0,10.99.0.2,10.99.0.1,0,0,1
1793452928885,veth0,fd00:99::2,fd00:99::1,0,0,58
1793452929000,veth0,10.99.0.2,10.99.0.1,44321,8080,6
```

### 聚合 CSV（16 列，固定顺序）

```
window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete
```

- `window_start_ms` / `window_end_ms`：窗口的 wall-clock 毫秒边界（`end` 开区间）。
- `direction`：本阶段恒为文本 `ingress`（未知方向会渲染成 `unknown`，便于暴露 bug）。
- `src_prefix`：CIDR 文本，例如 `10.99.0.0/24`、`fd00:99::/64`；前缀长度来自回读的
  `ProbeConfig`。
- `dst_addr`：目的地址（IPv4 点分十进制 / IPv6 压缩格式）。
- `action`：文本 `pass` / `block`；命中 BLOCK 规则的行为 `block`（包被 `XDP_DROP`，但仍聚合/采样），其余为 `pass`。
- `rule_id`：命中规则的 1-based 下标（`0` = 未命中或 `config_generation = 0`）。
- `count`：该窗口内该键的包数，跨 CPU 求和。
- `first_seen_ms` / `last_seen_ms`：窗口内最早/最晚包的时间，跨 CPU 取 min/max。
- `sample_dropped`：该键是否发生过样本预留失败（0/1，跨 CPU 取或）。
- `degraded`：预留标志，本阶段恒 `0`。
- `window_complete`：正常关闭写 `1`；进程退出时对未关闭窗口写 partial 行 `0`。

示例（数值仅示意）：

```csv
window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete
1793452920000,1793452930000,veth0,ingress,10.99.0.0/24,10.99.0.1,0,1,pass,0,3,1793452928885,1793452929285,0,0,1
1793452920000,1793452930000,veth0,ingress,10.99.0.0/24,10.99.0.1,8080,6,pass,0,1500,1793452921000,1793452929900,0,0,1
```

## 退出统计

Ctrl-C（SIGINT）或 SIGTERM 会触发：最后一次 ringbuf drain → 扫描全部剩余 `AGG` 键 →
把**所有未上报窗口**写为 `window_complete = 0` 的 partial 行 → 写出剩余样本 →
flush 两份 CSV → 读 `STATS` → detach XDP。随后 stdout 打印**固定 token** 的统计行
（不经过 `log`，不受 `RUST_LOG` 影响）：

```
stats: packets_total=N sample_rows=K events_received=R rows_written=W agg_records=M kernel_dropped=D sample_failed=F agg_overflow=O malformed=X late_dropped=L samples_deduped=Y
```

| token | 含义 |
|---|---|
| `packets_total` | `STATS[STATS_PACKETS_TOTAL]` 跨 CPU 求和：成功解析的包数 |
| `sample_rows` | 写入样本 CSV 的数据行数 |
| `events_received` | 从 ringbuf 收到的样本记录数（去重前） |
| `rows_written` | 写入样本 CSV 的行数，**恒等于 `sample_rows`**（兼容旧脚本 token） |
| `agg_records` | 写入聚合 CSV 的数据行数（含 partial 行） |
| `kernel_dropped` | `Σ STATS[STATS_SAMPLE_FAILED]`：内核侧样本丢弃数（沿用旧字段名） |
| `sample_failed` | 同上，语义更明确的新名字 |
| `agg_overflow` | `Σ STATS[STATS_AGG_OVERFLOW]`：`AGG` 插入失败次数 |
| `malformed` | 无法解码的 ringbuf 记录数（长度 ≠ 64 或 family 非 4/6） |
| `late_dropped` | 迟到数据数：`AggTable` 与 `SampleDedup` 两处迟到丢弃之和 |
| `samples_deduped` | 被 `(window_id, key)` 去重吸收的重复样本数 |

示例（数值仅示意）：

```
stats: packets_total=1503 sample_rows=4 events_received=6 rows_written=4 agg_records=3 kernel_dropped=0 sample_failed=0 agg_overflow=0 malformed=0 late_dropped=0 samples_deduped=2
```

`RUST_LOG=info` 可看到 attach、CONFIG 回读、周期指标等控制面日志；数据面完全不依赖
`env_logger`。

## 构建与运行

```bash
cargo build --release                          # 嵌套构建 probe-ebpf 并把对象嵌入二进制
sudo -E ./target/release/probe --iface veth0   # 默认写 /workspace/{packets,aggregates}.csv
```

其余参数（`--append`、窗口/宽限/扫描周期、前缀长度）见上表「CLI 参数」。容器内构建、
`/workspace` 路径约定与 rust-analyzer 的 E0152 见 `CONTRIBUTING.md#2-构建与运行`。

## 验证方式

```bash
cargo xtask test   # L0 纯逻辑/ABI → L1 CLI 契约 → L2 进程内管线 → agent（无需特权）
cargo xtask e2e    # L3 真机 E-01…E-12（需特权容器，默认 --jobs 4）
```

L0 是 `aggregate`/`sink`/`ports` 的纯逻辑与 ABI 布局，L1 是 `probe/tests/csv_schema.rs`
的 CLI 与列序契约，L2 是进程内管线 P-01…P-18（假 AGG map、可脚本化 ringbuf、注入时钟）。
L3 是 Rust 驱动的真机层，用例清单、分层细节与证据见 `CONTRIBUTING.md#3-测试与门禁`、
`verification/REPORT-e2e.md`；性能对比用 `cargo xtask e2e --legacy`（`verification/run_perf.sh`），
聚合基线见 `verification/REPORT-aggregation.md`。规则执行、热更新与哈希复算见 [E6-a 验收报告](verification/REPORT-e6.md)。

快速手工验证：

```bash
cd /workspace/probe
cargo build --release

ip netns add aya-ns
ip link add veth0 type veth peer name veth1
ip link set veth1 netns aya-ns
ip addr add 10.99.0.1/24 dev veth0 && ip link set veth0 up
ip netns exec aya-ns ip link set lo up
ip netns exec aya-ns ip addr add 10.99.0.2/24 dev veth1
ip netns exec aya-ns ip link set veth1 up

sudo -E ./target/release/probe --iface veth0 --window-ms 4000 --grace-ms 500 --scan-ms 200 &
ip netns exec aya-ns ping -c 3 10.99.0.1
sleep 5
kill -INT %1

cat /workspace/packets.csv      # 每个 (窗口, 键) 一条样本
cat /workspace/aggregates.csv   # count=3 的聚合行，window_complete=1
bpftool net list

ip link del veth0
ip netns del aya-ns
```

## 控制面通信（Train 0）

**边界一句话**：agent 通过 gRPC + mTLS 连控制面，配置是一串**原始字节**外加版本号与
sha256，agent 自己校验、应用、回 ack；窗口聚合与样本（E8）经 `ReportWindows` 上报，启动或
对账时用 `GetCursor` 取权威游标。契约见仓库内 `docs/Control-Agent-API-v2.md`，proto 在
`agent/proto/control.proto`；`control-mock` 是本地联调用的**进程内假控制面**，Spring 侧真
控制面在 `control-center/`。

### 手工跑一遍

```bash
cd /workspace/probe

# 终端 1：假控制面（dev-only）。零配置时它把契约 §6.4 的文档 B 作为 version 1 发布，
# 自签 CA 与客户端证书写到 --certs 目录，HTTP admin 在 127.0.0.1:9091。
cargo run -p agent --features mock --bin control-mock -- \
  --listen 127.0.0.1:9090 --certs .tmp/certs --admin-listen 127.0.0.1:9091

# 终端 2：真 agent，XDP 挂到 lo（需要 root）。证书用 mock 写出来的那几个文件。
sudo cargo run -p agent --bin probe-agent -- --iface lo \
  --control-endpoint https://127.0.0.1:9090 \
  --ca .tmp/certs/ca.pem \
  --cert .tmp/certs/client-cert.pem \
  --key .tmp/certs/client-key.pem \
  --state-dir .tmp/agent-state --window-ms 1000 --grace-ms 200
```

第二条命令启动约一秒后打印出 ack 行：

```
INFO  agent::agent_loop] applied config version 1 (1 rules, generation 1)
INFO  agent::agent_loop] acked config version 1 as Applied (recorded: true)
```

`generation 1` 表示规则已写入内核双缓冲规则表并被执行（agent 声明 `rules_execution=true`，不再降级）。要发新版本，用 admin 端口（下面这条把
`grace_ms` 从 2000 改成 2001，所以字节和 sha256 都变了，agent 必须真的下载并应用）：

```bash
curl -X POST http://127.0.0.1:9091/publish \
  -d '{"version":2,"document_hex":"080110904e18d10f201828403a3108011206722d38303830180a20012a1f080410061a0b31302e302e312e302f3234220831302e302e322e352a02903f3001"}'
curl http://127.0.0.1:9091/acks    # 服务端记下的 ack：applied_at_ms、content_sha256、watch_used
curl http://127.0.0.1:9091/state   # 游标、各 RPC 计数、上报的窗口号
```

注意文档里没有 version 字段：**同一份字节换个版本号不会再 apply**，agent 走 §6.3 的同内容
快捷路径直接 ack。要测真实生效，每轮必须发布不同字节（`run_control_demo.sh` 就是逐轮改
`grace_ms` 那两个字节）。

#### 样本上报场景（E8）

样本上报默认开启：窗口先写 `--state-dir` 下的 spool，再由独立任务分批 `ReportWindows`
（开关、配额与溢出策略见下文「样本上报（E8）」）。上面终端 2 那条命令已经带了
`--state-dir .tmp/agent-state`，等价显式写法是再加 `--report-samples on --spool disk`：

```bash
sudo cargo run -p agent --bin probe-agent -- --iface lo \
  --control-endpoint https://127.0.0.1:9090 \
  --ca .tmp/certs/ca.pem --cert .tmp/certs/client-cert.pem --key .tmp/certs/client-key.pem \
  --state-dir .tmp/agent-state --report-samples on --spool disk

curl http://127.0.0.1:9091/state   # 控制面已收的游标与窗口号
ls .tmp/agent-state                # applied.json、epoch.json、spool/
```

首次启动会在打开 spool 前原子写好 `epoch.json`（窗口号因此跨重启不回零），并在
`Ctrl-C`（SIGINT/SIGTERM）时先 flush 未完成窗口、再做一次 2 s final report 并 fsync。
**重启续传**：沿用 `epoch.json`，spool 里未上报的窗口继续投递，是否从 `cursor + 1` 接着报
由控制面的 `GetCursor` 决定；离线且无 state、spool 为空时 agent 直接拒绝启动（fail-closed）。

### 配置文档

契约 §6.4 的**文档 B**（63 字节，含 1 条 `r-8080` 规则）：

```
schema_version: 1
window_ms: 10000
grace_ms: 2000
src_prefix_v4: 24
src_prefix_v6: 64
default_action: DEFAULT_ACTION_PASS
rules {
  rule_index: 1
  rule_id: "r-8080"
  priority: 10
  enabled: true
  match {
    family: FAMILY_IPV4
    protocol: L4_PROTOCOL_TCP
    src_prefix: "10.0.1.0/24"
    dst_addr: "10.0.2.5"
    dst_ports: 8080
  }
  action: ACTION_BLOCK
}
```

text-format 编码后 63 字节，`content_sha256 = c3e4eea7f545643b966956fbea32fbbc3fb44acc019999dd5ed9552940b3d30f`。
agent 只对**收到的字节**求哈希，**不重新序列化**：字节由控制面编码一次并原样落库
（`config_version.document` 将来是 `bytea`），两端不需要跑同一个规范化器，也就不会出现
「各自规范化、hash 对不上、所有 agent 都拒绝」的失败模式。

### 七个 RPC

| RPC | 干什么 | Train 0 状态 |
| --- | --- | --- |
| `Register` | 报到：agent 版本、机器标识、组、能力 | 实现（mock 与 agent） |
| `Heartbeat` | 保活，响应里带 `desired_version` 与心跳间隔 | 实现 |
| `GetConfig` | 取 `ConfigEnvelope`：version + 原始字节 + sha256 + published_at | 实现 |
| `AckConfig` | 回执：APPLIED/REJECTED + applied_at + apply_ms + degraded_features | 实现 |
| `ReportWindows` | 上报窗口聚合与样本批次（含 `key_hash`） | 实现（E8 起含样本） |
| `GetCursor` | 启动/重连问「上次提交到哪个窗口」，并用于对账 | 实现 |
| `Watch` | 服务端流：有新版本就推，省掉一次心跳延迟 | agent 实现；真控制面 `UNIMPLEMENTED` |

真控制面（Spring）已实现上表六个方法（`Register`/`Heartbeat`/`GetConfig`/`AckConfig`/
`ReportWindows`/`GetCursor`），`Watch` 仍返回 `UNIMPLEMENTED`；k3d 侧通道由 E8 接线、
E10 的特权 `probe-agent` Pod 实跑验收（`control-center/scripts/k3d-agent-check.sh` 与
`chain-check.sh`）。`control-mock` 仍是本地联调与 L4 用例的默认对端——它是给人和脚本手工戳
agent 用的，不是生产控制面。

### 样本上报（E8）

E8 在既有窗口聚合上报之上补上**样本**，并把发送侧做完整：关闭的窗口（聚合 + 样本）先落
spool，再由独立上报任务分批走 `ReportWindows`；重启与对账由 `epoch.json` + `GetCursor` 兜住。
开关与默认值（`probe-agent --help` 实测）：

| 开关 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--report-samples` | `PROBE_AGENT_REPORT_SAMPLES` | `on` | `off` 只报聚合，样本连转换都不做 |
| `--max-samples-per-window` | `PROBE_AGENT_MAX_SAMPLES_PER_WINDOW` | `1000` | 每窗样本上限；每 `(window_id, key_hash)` 至多 1 条，block 优先、同组 `key_hash` 升序 |
| `--report-max-window-bytes` | `PROBE_AGENT_REPORT_MAX_WINDOW_BYTES` | `3500000` | 单窗 wire bytes 上限；先保聚合再配样本 |
| `--spool` | `PROBE_AGENT_SPOOL` | `disk` | `disk` 重启可续传；`memory` 只用于测试/演示 |
| `--spool-dir` | `PROBE_AGENT_SPOOL_DIR` | `<state-dir>/spool` | spool 目录 |
| `--spool-max-bytes` | `PROBE_AGENT_SPOOL_MAX_BYTES` | `268435456` | spool 总大小上限（256 MiB） |
| `--spool-max-windows` | `PROBE_AGENT_SPOOL_MAX_WINDOWS` | `8640` | 缓存窗口数上限 |
| `--spool-reserve-bytes` | `PROBE_AGENT_SPOOL_RESERVE_BYTES` | `67108864` | 为墓碑预留的空间（64 MiB） |
| `--spool-overflow` | `PROBE_AGENT_SPOOL_OVERFLOW` | `drop-newest` | 满时把新窗口降级为墓碑；`drop-oldest` 需显式开启 |
| `--spool-legacy` | `PROBE_AGENT_SPOOL_LEGACY` | `claim` | E8-4 前无 epoch 的旧窗口：`claim` 原样投递，`quarantine` 移入 `<spool-dir>/quarantine/` |
| `--state-dir` | `PROBE_AGENT_STATE_DIR` | `/var/lib/probe-agent` | `applied.json`、`epoch.json` 与默认 spool 的根 |

`--state-dir` 里有什么：

- `applied.json`：上次**优雅退出**时应用的配置版本与内容 sha256（原子替换；崩溃或拒绝的配置
  不写）。权威游标不存本地，启动/对账时问控制面的 `GetCursor`；
- `epoch.json`：boot epoch，在打开 spool 前原子落盘；`window_id` 高 24 位是 epoch、低位是
  单调窗口号（契约 `docs/Control-Agent-API-v2.md` §5.5.1）。无 state、spool 为空且控制面
  不可达时 **fail-closed 不启动**，不猜 epoch；
- `spool/`：每窗一个 `.agg`（元数据+聚合+flag）与一个 `.smp`（样本），先 `.smp` 后 `.agg`，
  tmp→fsync→rename 落盘；另有 `quarantine/` 与 deadletter 文件。

**溢出与保留**：空间不足时先淘汰样本（新→旧，实现**不区分** pass/block，与设计 §6.3 的
“新→旧、pass→block”不同），再把新窗口降级为墓碑（`truncated=true`、聚合与样本皆空），最后
整窗丢弃并计数；默认 `drop-newest` 绝不删最旧未上报窗口。上报只有
`accepted + duplicates + rejected == n` 才按响应删窗；不一致（`response_mismatch`）不删窗并
重新 `GetCursor` 对账；`batch_too_large` 先拆窗再拆字节预算；INTERNAL 有限重试后**留在
spool**（不进 deadletter），UNKNOWN 3 次才 deadletter。`truncated` 覆盖聚合或样本任一被省略，
`sample_dropped` 覆盖样本缺失的任意原因。

**report_sample 的保留/清理未实现**（设计 §10 D7）：样本目前没有独立 TTL/清理，生产默认开
样本（D8）前需先落保留策略并做容量评估；建议口径（按天 TTL/分区 drop、样本先删、容量监控与
告警、D8 放行 checklist）见 [`docs/design/E8-sample-reporting-plan.md`](docs/design/E8-sample-reporting-plan.md) §10.1。E8 的已知限制：设计 §6.3 的 pass/block 淘汰次序未
实现；`--spool memory` 重启即丢；跨 boot 的窗口不合并、已上报历史不回改。完整状态与实跑
证据见 [`docs/design/E8-sample-reporting-plan.md`](docs/design/E8-sample-reporting-plan.md) §9
与 [`verification/REPORT-e8.md`](verification/REPORT-e8.md)。

### 已知限制

与契约 §10 同一口径（验收材料照抄）：

| # | 限制 | 影响 |
| --- | --- | --- |
| L1 | 通用默认动作仅支持 `PASS`，未解析的非首片默认拦截（E6-c） | 命中 `BLOCK` 或触发分片 drop 策略时返回 `XDP_DROP` |
| L2 | 首片学习覆盖 TCP/UDP；乱序或过期的非首片走分片策略 | 同 ID 的首片可覆盖缓存，包括具有可读端口的伪造首片。聚合与样本仍记录判决 |
| L3 | `window_id` 高 24 位是 boot epoch、低位是单调窗口号（E8-4） | 宿主重启回零已由 boot epoch 解决；跨 boot 的窗口不合并、已上报历史不回改；`epoch.json` 丢失且离线时 fail-closed 不启动 |
| L4 | 真控制面的 `Watch` 返回 `UNIMPLEMENTED` | 配置生效延迟退化为心跳间隔（落后 1s / 追平 5s）；推送路径只在 stub 上被测过 |
| L5 | 单一 CA、无吊销列表 | 吊销只靠 `control.agent.status`，不校验 CRL/OCSP；证书轮换不做 |
| L6 | 无发布 API 的端到端链路 | G1 只能以 stub 为基准测「推送/心跳 → 拉取 → 校验 → ack」，不是计划 :30 的「发布 API 200 → ack」 |

`rules` 的形状在 proto 里已经冻结（契约 §4），E6-a PR2 起 agent 真实下发规则并在 Register 里声明
`rules_execution=true`：文档里的 `rules` 写进内核双缓冲规则表并执行，命中 BLOCK 的包走
`XDP_DROP`，仍照常聚合/采样（聚合 CSV 落 `action=block`）；`generation=0`（bootstrap）
与旧行为逐字节一致。

### 与数据面老功能的关系

- 默认判决仍是 `XDP_PASS`：`probe-agent` 与 `probe` 在无规则/`generation=0` 时不丢包；E6-a 起
  命中 `BLOCK` 规则的包被 `XDP_DROP`（L1/L2）。
- `--out` / `--agg-out` 那两份 CSV 仍然只有 `probe` 二进制写。`probe-agent` 默认不写 CSV，
  给了 `--csv-dir DIR` 才写 `DIR/packets.csv` 与 `DIR/aggregates.csv`（同样的 7/16 列、
  追加模式）；**CSV 与上报可同时启用**（E8-1 起 `TeeAggSink` 把同一窗口同时喂给 CSV 与上报）。
- `probe-agent` 复用 `probe/src/driver.rs` 的门面 attach XDP：先按 `--window-ms` 等
  bootstrap 参数跑，第一个 `GetConfig` 到达后换成控制面文档。

## 开发期造流器 `traffic`

`traffic` 是独立 crate，定位为**开发/验收期**的本地造流与对账工具（E11，ADR-0018），
不进入产品镜像，不替代 `xtask send` 与 E10 门禁包源，也不修改 probe 的 ABI、CSV 列序、
`probe-ebpf`、agent 或控制面。它覆盖回环 UDP 造流、AF_PACKET 原始帧发送、classic pcap
回放、逐秒 NDJSON 状态、聚合 CSV 离线对账，以及只读的本机观测台。pcapng、多机流量、
TCP 状态机/TLS 仿真与对外监听都不在范围内。

权限与边界：

- `send`（默认回环 UDP）、`send --dry-run`、`replay --dry-run`、`verify`、`watch` 以普通用户运行；
- `send --raw` 与 `replay` 的实际发包使用 `AF_PACKET`/`SOCK_RAW`，需要 `CAP_NET_RAW`（特权容器或等价宿主）；
- `traffic watch` 只绑定 IPv4 回环 `127.0.0.1`，拒绝 `0.0.0.0` 等非回环地址；页面只读、不提供写端点；
  viewer/operator token 只从命令行或环境变量/文件读取，不写日志、不放 URL。

最小示例（命令在 `aya-dev` 容器、仓库根目录执行；构建与测试命令见 [CONTRIBUTING.md](CONTRIBUTING.md)）：

```bash
cargo build --release -p traffic
bin=${CARGO_TARGET_DIR:-target}/release/traffic
"$bin" send --scenario traffic/examples/local.toml --dry-run
"$bin" send --scenario traffic/examples/local.toml --pps 1000 --secs 1 --stats ndjson
"$bin" replay <fixture.pcap> --speed 1 --iface <iface> --secs 5
"$bin" watch --state out/traffic.ndjson --listen 127.0.0.1:0 --token "$TRAFFIC_WATCH_TOKEN"
```

场景格式、时间语义与对账规则见 [traffic/README.md](traffic/README.md)；设计见
[造流器设计草案](docs/design/traffic-generator-plan.md) 与 [E11 实现计划](docs/design/E11-implementation-plan.md)；
实测与验收证据（含 veth 与真机标记）见 [REPORT-e11](verification/REPORT-e11.md)。

## 已知限制

- **规则已执行（E6-a）**：数据面按 `ProbeConfig.config_generation` 选 `RULES[2]` 双缓冲表执行规则——
  命中 `BLOCK` 规则时包被 `XDP_DROP`，但仍聚合/采样，聚合 CSV 出现 `action=block, rule_id=1-based`；
  未命中时默认放行，`rule_id=0`。只有 bootstrap（`config_generation=0`）跳过规则表查找。
  已发布的空规则表仍有代号。配置切换会刷新旧窗口。上报的 `key_hash` 直接使用目的端口的网络序字节，历史窗口重试应沿用原哈希，见 [复算结果](verification/REPORT-e6.md)。
  E6-c 已接通分片端口缓存与独立的未解析分片策略。通用默认拒绝策略仍归 E6-b。E8 已完成：`probe-agent` 能连控制面拉配置、回 ack，并把
  聚合与样本上报（见上节），`control-center/` 的 `AgentControl` 六个方法已就绪（`Watch` 未实现）；
  E10 的特权 agent Pod 已在本地 k3d 实跑，E8-5 验收输出 `report_sample=33`；CI 的 L3 档在
  main 上亦已实跑 PASS（2026-12-09 核对，证据：`verification/REPORT-e8.md` §2.5）。`probe` 二进制本身仍然只写本地 CSV、不上报。
- **IPv6 扩展头的报表口径**：没有 Fragment Header 的扩展链按 base Next Header 报告，
  例如 MLDv2 显示 `0`，端口也为 0。
- **仅 ingress**：一个进程只 attach 一个 `--iface`；要观察 veth 两端就运行两个进程，
  可用 `--append` 写同一文件；两进程都以 `O_APPEND` 写，行不会互相覆盖，但跨进程行序
  不确定。
- **仅 IP 帧**：ARP、非 IP 帧、截断/畸形包直接 `XDP_PASS`，不产生聚合或样本。
- **分片缓存边界**：缓存只保存 L4 元数据。乱序 miss 立即执行策略，TTL 从最近一次合格首片计时。
- **AGG 内存随 CPU 数放大**：per-CPU 哈希的值区是 `32 B × CPU 数`，20 vCPU 全量
  131072 键的估算在 95 MiB 量级；容器 CPU 数变化会显著改变内存占用。
- **ringbuf 满只丢样本、不丢 count**：`SAMPLES` 固定 256 KiB；用户态按 `--flush-ms`
  轮询。极高速突发可能填满 ringbuf，此时只丢首包样本（`kernel_dropped`/
  `sample_failed` 增长、对应聚合行 `sample_dropped=1`），**包数仍完整**。只有
  **每窗口新键基数很大**（首包样本多）时才会出现 `sample_failed > 0`；单键持续流量
  通常为 0（20 vCPU 实测：100k pps × 5 s 单键 `sample_failed=0`；多 key 压测 50k
  dst_port 时 `sample_failed=86,996`、A5 验收的 100k 键场景 `sample_failed=103,414`，
  两场景 `Σcount` 均精确）。
- **SIGKILL 可能丢 partial**：只有 SIGINT/SIGTERM 会走完整退出流程；进程被强杀时
  尚未 flush 的 partial 窗口数据和 ringbuf 内容会丢失。
- **单点时间基**：窗口边界与时间戳都来自 `CLOCK_MONOTONIC` 换算；用户态启动时采样
  一次 wall-clock 偏移，不逐包或逐窗口校时。

环境相关的限制只对开发容器成立，见 `CONTRIBUTING.md#5-本机环境相关的注意事项`：
`/workspace` 是 bind mount（Windows 9p/drvfs，只到 `flush(2)`）、WSL2 下 attach 用
`XdpMode::default()`（veth 走 driver、`lo` 走 generic，native XDP 未验证）。

## 许可

与模板一致：用户态 MIT OR Apache-2.0，eBPF 代码 GPL-2.0 OR MIT。详见
`LICENSE-APACHE`、`LICENSE-MIT`、`LICENSE-GPL2`。
