# probe 功能测试工程化方案（Train 0 → 可持续）

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 日期：2026-11-10
- 范围：`probe/`（workspace：`probe`、`probe-common`、`probe-ebpf`）+ `verification/` 现有验收资产
- 结论摘要：现有功能测试**能证明一次验收，不能防止回归**。方案核心是**把 90% 的功能断言从内核搬到进程内**（L2 层），真机范围见 §5.4；bash 从"驱动 + 断言"退化为"环境搭建"；断言、报告、覆盖率全部机器化。

---

## 0. 一页纸

| 维度 | 现状 | 目标 | 关键手段 |
|---|---|---|---|
| 用例规模 | 27 个单测（全部纯逻辑）+ 4 个手工 bash | L0–L4 约 70 条，全部有稳定 test id（S3 时 L0–L2 已 68 条） | 分层 + 表驱动 |
| 未覆盖代码 | 1,210 行（`main.rs` 747 + `probe-ebpf/src/main.rs` 463，占 3,011 行 Rust 的 40%）零单测 | 用户态 ≥ 90% 行覆盖（排除 `main.rs`/`app.rs` 壳与接线），解析器 ≥ 95% | 端口化 + 解析器下沉 |
| 反馈时间 | 全套手工 ≈ 3–4 min（实测 agg 63 s、ipv6 29 s、另加构建），但要 root + 手工触发 + 人工读日志 | PR gate < 2 min（L0–L2），e2e < 6 min | 无 root 的进程内管线 |
| 失败信息 | 只有 `CHECK FAIL: <描述>` | `assert_eq` 级 diff（行级 CSV 差异） | Rust driver + golden CSV |
| 并行 | 不能（固定 IP `10.99.0.0/24`、固定 netns 名） | 每条用例独立 netns/veth/子网，可 `-j` 分片 | 用例内自建环境 |
| 确定性 | 依赖 ping 回显 + 窗口相位校准 + 20 s 超时轮询 | 虚拟时钟 + 定帧发包，零固定 sleep | 注入时钟 + AF_PACKET 定帧 |
| CI | 无 | 三档 gate（PR / main / nightly） | GitHub Actions + 特权容器 |
| 证据 | 手抄进 `REPORT-aggregation.md` §6 | JUnit XML → 自动生成报告 | `cargo xtask report` |

工作量估算：改造 8–10 人日 + 用例编写 5–6 人日 ≈ **14–15 人日**（单人 3 周 / 双人 2 周），可拆成 5 个可独立交付的 Sprint。

---

## 1. 现状判据：粗糙在哪

| # | 判据 | 证据 | 后果 |
|---|---|---|---|
| G1 | 无 CI、无统一入口，测试靠人记命令 | 仓库无 `.github/`、无 `Makefile`/`xtask`；`verification/*.sh` 只能手工 `bash` | 回归不可阻断，PR 无法验证，新人无法复现 |
| G2 | 测试资产不在版本控制 | 根目录无 `.git`（只有 `probe/.git`、`eBPF/.git`），`verification/`、`docx/` 完全 untracked | 测试脚本无 review、无历史、一次误删即永久丢失 |
| G3 | 断言只有"计数 + 子串" | `verification/run_aggregation.sh:70-79` 的 `check()` 把被测命令输出重定向进日志，失败只剩一行描述 | 失败不可诊断：`test 5 -eq 3` 不打印实际值，无行级 diff，无法定位是哪一列错 |
| G4 | 用例共享全局状态、无隔离 | `run_aggregation.sh:27-31` 注释明说必须与 `run_e2e.sh` 错开跑（都用 `10.99.0.0/24`）；phase A2–A7 顺序执行于同一 netns | 不能并行、不能单跑、一条挂后续级联 |
| G5 | 依赖真实流量与时序技巧 | 用 `ping`/`ping -f`/`traffic_gen`；`:118-160` 先"校准窗口相位"再等边界，20 s 超时用 `sleep 0.05` 轮询 | 每个 phase 数秒~十几秒，且结果随机器负载漂移；CI 上必然 flaky |
| G6 | 数据面解析零单测 | `probe-ebpf/src/main.rs` 463 行，`#[test]` 0 个；双层 VLAN、非首分片、`ihl>5`、截断包只在 e2e 覆盖 | 解析边界无回归保护，而这些正是最容易写错的代码 |
| G7 | 用户态主循环零单测 | `probe/src/main.rs:134` 的 `main()` 从 `Opt::parse` 一路到 `attach_xdp` 全耦合；`report_closed()` 在 `:459` 直接吃 `&mut AggMap` 并在 `:470` 内部调 `mono_now_ns()` | `drain_ring`/`scan_agg`/`report_closed` 无法在无 root 环境测；所有错误分支不可达 |
| G8 | 错误路径不可注入 | `agg_overflow`/`sample_failed`/`malformed`/`CONFIG` 缺失只能靠压测偶发（A5 的 103,414 次 `sample_failed` 是"观察到的"，不是"断言的"） | 最关键的降级语义（配置坏了也不丢包、样本失败不影响 count）没有确定性验证 |
| G9 | 证据手工誊抄 | `REPORT-aggregation.md` §6 的 PASS 与数字是人写的 | 文档与代码必然漂移，且无法作为 gate |
| G10 | 平台耦合 | `.cargo/config.toml` 全局 `runner = "sudo -E"`；脚本硬编码 `/workspace/...` | 任何人 `cargo test` 都要 sudo；路径不可移植 |
| G11 | 退出码截断（潜在假绿） | `run_aggregation.sh:831` `exit "$FAIL"`：`FAIL=256` 时 shell 取模 256 → **exit 0，失败跑成绿** | 用例数增长后这是必然踩到的坑 |

被判"粗糙"的不是脚本长，而是：**断言粒度太粗、依赖真实内核时序、失败信息无价值、无隔离、无 gate**。四条各自独立可修。

---

## 2. 设计原则

1. **确定性优先**：虚拟时钟 > 相位校准；定帧发包 > 随机 ping；表驱动 fixture > 现场造流量。
2. **单一真源**：解析规则只有一份代码（`probe-common`），L0 单测（`parse.rs` 的 fixture 回放）与 L3 真机共用同一批帧 fixture 与同一批期望值。
3. **能下沉就下沉**：能在 L0/L1 断言的绝不下沉到 L3。真机只证明"能 attach、字节真的进了 ringbuf"。
4. **失败必须自解释**：断言失败要打印 expected/actual 与行号；禁止 `test`/`grep -q` 这种二值断言作为最终判据。
5. **证据自动生成**：JUnit XML + 归一化 CSV 是唯一事实来源，`REPORT.md` 由脚本生成而非手写。
6. **快**：PR 反馈 < 2 min，否则开发者会绕过。

---

## 3. 分层架构

| 层 | 名称 | 被测对象 | 依赖 | 用例目标 | 耗时 | 何时跑 |
|---|---|---|---|---|---|---|
| **L0** | 纯逻辑单测 | `aggregate.rs`、`sink.rs`、`probe-common`（含新 `parse.rs`） | 无（纯 `cargo test`） | 46（S3 实测：`probe` 27 + `probe-common` 19） | < 3 s | 每次保存 / PR |
| **L1** | 契约测试 | CLI 参数校验、CSV schema、`stats:` token、README 与 CLI 一致性 | 无（手写严格 CSV 解析器，未引 `assert_cmd`/`insta`） | 14 计划，S3 已落地 3（`C-SCHEMA-01..03`） | < 5 s | PR |
| **L2** | 进程内管线 | `drain_ring`/`scan_agg`/`report_closed`/sink 全链路，用**假内核**（内存 map + 脚本化样本源 + 虚拟时钟） | 无 root、无网卡 | 19（P-01..P-16 + 3 条守卫） | < 2 s | PR |
| **L3** | 真机 e2e | attach/XDP 路径、真实 ringbuf、真实 per-CPU 合并、真实解析 | root + veth/netns（容器内） | 7 | < 6 min | main 合并 / 夜间 |
| **L4** | 长稳 / 性能 / 故障 | 吞吐、`Σcount` 守恒、溢出、SIGKILL、抖动率 | 同 L3 | 5 | 30 min | nightly |

**关键判断：现有 A2/A3/A4/A6/A7 的大部分断言其实考的是用户态聚合语义，不需要内核。** 把它们搬进 L2 后，这 5 个验收项从"几十秒 + 真实流量 + 时序技巧"变成"毫秒级 + 完全确定"，且可以在 Windows/macOS 上跑。

---

## 4. 关键改造（按依赖顺序）

### E1 主循环端口化：让"内核"可替换（1.5 人日）

现状 `report_closed(agg: &mut AggMap, ...)` 与 `mono_now_ns()` 把内核句柄与时钟焊死在管线里。抽出三个端口：

```rust
// probe/src/ports.rs
pub trait AggStore {
    /// 遍历 AGG 的全部 per-CPU 槽位（未合并的原始槽位）。
    fn for_each_slot(&self, f: &mut dyn FnMut(&AggKey, &AggValue));
    fn delete(&mut self, key: &AggKey);
    fn len(&self) -> usize;
}

pub trait SampleSource {
    /// 下一条 ringbuf 记录的原始字节；None = 已空。
    fn next_record(&mut self) -> Option<&[u8]>;
}

pub trait TimeSource { fn mono_ns(&self) -> u64; }
```

- `AggMap`/`SampleRing` 各实现一次（约 60 行，`unsafe` 不变）。
- `report_closed(agg: &mut dyn AggStore, ..., now_ns: u64)`；`scan_agg` 同理。
- `main()` 变为 `main() -> ExitCode { validate → run(opt) → 打印 stats }`，`run()` 返回 `Summary`，**纯函数边界**。

收益：L2 全套用例（含 `agg_overflow`/`malformed`/磁盘失败）不需要 root；可测逻辑从 `main.rs` 移到 `pipeline.rs`，`main.rs` 退化为壳（覆盖率口径随之修订，见 §8）。

**口径修订（2026-11-12，S2 落地时确认）**：拆分后 `main.rs` 只剩 8 行 `probe::app::main()`，`app.rs` 是 aya/tokio 接线，两者在 host 上都执行不到。本计划原先的「`main.rs` 覆盖率 ≥60%」**不再适用**，改判「承接这些逻辑的 `pipeline.rs` 行覆盖 ≥85%」，`main.rs`/`app.rs` 按文件名排除（与 `scripts/ci/coverage.sh` 的 `--ignore-filename-regex '(^|/)(main|app)\.rs$'` 一致）。这是口径调整而不是达标：被排除的两处代码仍然只在真机路径上被验证。
风险：低。`Sink`/`AggSink` 已经是 `&mut dyn`，风格一致。

### E2 解析器下沉到 `probe-common`（2 人日，唯一有技术风险项）

现在 `try_probe` 把"边界检查 + 解析 + 聚合"揉在一起，只能整体上真机。抽出纯解析：

```rust
// probe-common/src/parse.rs —— no_std，内核与用户态共用同一份（S3 已落地）
pub trait Pkt {
    /// 取 [off, off+len) 的字节；越界返回 None（eBPF 侧即 data/data_end 检查）。
    fn bytes(&self, off: usize, len: usize) -> Option<&[u8]>;
}

pub fn parse_ip(p: &(impl Pkt + ?Sized)) -> Result<L3Info, ParseError> {
    /* eth → vlan×2 → v4/v6 → l4 ports */
}
```

`L3Info` 带 `family`/`src`/`dst`（`[u8;16]`，IPv4 左对齐）/`src_port`/`dst_port`/`protocol`；
`ParseError` 是封闭枚举（`ShortEthernet`、`ShortVlan`、`UnsupportedEtherType`、
`ShortIpHeader`、`UnsupportedIpVersion`、`BadIpv4Ihl`、`ShortIpv4Options`），
比原计划的 `Option` 多一层失败原因，便于测试精确断言，数据面成本不变。

- 内核侧 `struct XdpPkt { data: usize, data_end: usize }` 实现 `Pkt`，函数体就是现有 `ptr_at` 的检查（`checked_add` + `to > data_end`），`#[inline(always)]` + 单态化，**零动态派发**。
- 主机侧 `impl Pkt for [u8]`，于是同一批 fixture 在 L0 跑单测、在 L3 真机重放。
- 风险已实测落地：**不**通过 trait 方法做变长切片读，改用 `take::<N>` 把固定 N 字节拷到栈上再解析；`cargo xtask bpf` 与 e2e attach 均通过，因此计划中的"先拷前 128 B"备选没有启用。

### E3 确定性发包：用帧表替换 ping（1.5 人日）

`ping` 有三个不可控：内核回显导致双向计数、ICMP 限速、回显依赖对端协议栈。改为 AF_PACKET 直发定帧：

```
probe/tests/fixtures/frames/          # S3 已落地：16 帧，raw Ethernet 字节，无 pcap 头
  ipv4_tcp.bin  ipv4_udp.bin  vlan_ipv4_udp.bin  qinq_ipv6_udp.bin
  ipv6_tcp.bin  ipv4_frag_first.bin  ipv4_frag_nonfirst.bin
  ipv4_truncated_l4.bin  ipv6_ext_hopopts.bin  ipv4_options_truncated.bin
  truncated_eth.bin  truncated_vlan.bin  truncated_ipv4.bin  truncated_ipv6.bin
  arp.bin  ipv4_bad_ihl.bin
  index.tsv     # file  family src dst sport dport proto accept
```

`index.tsv` 一份，L0 读它断言 `parse_ip()`（已实现：`u_parse_fixture_table_matches_the_index`），
L3 读它发帧后断言 CSV 行 —— 这就是原则 2 的落地。发包器为 `xtask send --frames ... --count N`，
**发送前 arm、发送后 close，返回精确 sent 数**，`count==N` 是硬断言而不是"大约"（发包器属 S4，S3 未实现）。

### E4 CSV 归一化 + golden 快照（1 人日）

- 归一化函数（测试专用）：`ts_unix_ms`/`first_seen_ms`/`last_seen_ms` → `now - base` 的相对毫秒；`window_start_ms` → `window_id`；`iface` 保留。归一化后 CSV 才是可比对的。
- 用 `insta` 存 `tests/snapshots/*.csv`，diff 直接显示哪一列变了。
- 归一化器本身要有单测（防止"归一化把真差异吃掉"）。

### E5 bash → Rust driver，bash 只搭环境（2 人日）

- 环境自建：`E2eEnv::new(case_id)` 创建 `pe2e<pid>_<case>` netns + 唯一 veth + `10.<128+shard>.<case>.0/24` 子网，`Drop` 里清理。**每用例独立 → 天然并行、可单跑、无级联**（解决 G4）。
- 断言在 Rust：`assert_eq!(rows, want!("..."))`，失败打印归一化 diff + 原始 CSV 路径。
- `verification/*.sh` 保留为 `xtask e2e --legacy` 的历史对照，一个 Sprint 后删除。
- 顺带修 G11：`exit "$FAIL"` → `[ "$FAIL" -eq 0 ] || exit 1`。

### E6 单入口 `cargo xtask`（0.5 人日）

```
cargo xtask test [--layer l0|l1|l2|all]   # 默认 all，无 root
cargo xtask e2e  [--case e2e-03]          # 需 root/特权容器
cargo xtask soak --minutes 30
cargo xtask report                        # JUnit + 归一化 CSV → REPORT.md
cargo xtask bpf                           # 只编译 eBPF 目标（1 min 快速门）
```

同时删掉 `.cargo/config.toml` 的全局 `runner = "sudo -E"`（G10）——特权只属于 e2e 入口。

---

## 5. 用例清单

约定：`U-` L0、`C-` L1、`P-` L2、`E-` L3、`S-` L4；"覆盖"列写对应验收项（现有 A1–A11 或新增 A12–A15）。

### 5.1 L0 纯逻辑（S3 实测 46 条：`probe` 27 + `probe-common` 19）

| id | 场景 | 断言 | 覆盖 |
|---|---|---|---|
| U-ABI-01..06 | 现有布局单测 | `size_of`/`offset_of` 钉死 64/56/32 B | A1 A10 |
| U-ABI-07 | E6-a 冻结布局 | `ProbeConfig` 32 B 且 `config_generation@4`；`RuleEntry` 72 B 逐字段偏移（含 `state_mask@15`、`family@64`、`protocol@65`）；`RuleTable` 2312 B；空槽全 0 等价 `rule_index=0` | A1 A10 |
| U-ABI-08 | E6-a/E6-c 常量契约 | `CONFIG_VERSION==3`、`RULE_CAP==32`、`MAX_RULE_PORTS==8`、`STATS_LEN==14` 和 E7 索引、`REASON_*` 字面值 | A1 A10 |
| U-RULE-01 | 空表（n=0） | → `default_action`、`rule_id=0`、`reason=0` | A10 |
| U-RULE-02 | `family` ANY/4/6 | v6 包不被 v4 规则命中，反之亦然 | A10 |
| U-RULE-03 | `protocol` ANY/精确；ICMP/ICMPv6 无端口 | ICMP/ICMPv6（`dst_port=0`）不被任何端口规则命中 | A10 |
| U-RULE-04 | `src_prefix` /0 /8 /24 /32 边界 | 兄弟前缀（10.0.1.5 vs 10.0.2.0/24）不命中 | A10 |
| U-RULE-05 | `family=ANY` + IPv4 前缀 | 不命中首字节相同的 IPv6 地址（地址族闸门） | A10 |
| U-RULE-06 | `dst_addr` 单地址 | IPv4 零填充地址不与低 12 字节为 0 的 IPv6 地址混淆 | A10 |
| U-RULE-07 | `dst_ports` 命中/不命中/多端口 | `dst_port_count=0` 表示任意；非法 count 夹取不 panic | A10 |
| U-RULE-08 | 全序语义 | 两条都匹配取数组顺序靠前者（= priority 更小）；首命中即返回 | A10 |
| U-RULE-09 | `enabled=false` 规范化 | 不装载后其后规则仍按 priority 顺序生效（规范化函数单测） | A10 |
| U-RULE-10 | 结果三元组 | 命中 BLOCK → `(1, idx, 1)`；命中 PASS → `(0, idx, 1)`；未命中 → `(default, 0, 0)` | A10 |
| U-RULE-11 | `state_mask` 写非 0 | 匹配结果不变（E6-a 忽略该字节）；agent 规范化恒写 0 | A10 |
| U-PARSE-01..11 | 解析器单测（S3 新增，随 E2 落地）：单/双层 VLAN、第三层 tag、首/非首分片、截断（eth/vlan/ipv4/ipv6/L4）、坏版本与 `ihl`、未知 ethertype、IPv6 扩展头、fixture 表回放 | family/src/dst/ports/proto 与 `ParseError` 变体 | A12 |
| U-FRAG-01 | `fragment::tests::u_frag_ipv4_key_flags_hit_miss_ttl_and_id_reuse` | IPv4 ID/地址/协议键、乱序 miss、命中端口、TTL 等于边界命中及超界 miss、同 ID 覆盖、flags、非分片缓存门控、40/16 B 布局 | E6-c |
| U-FRAG-02 | `fragment::tests::u_frag_ipv6_key_uses_fragment_protocol_and_id` 和 IPv6 parse 用例 | Fragment 首/非首片、32 位 ID、8 层上限、AH 长度与 ESP 停止、无 Fragment 的协议口径 | E6-c |
| U-FRAG-03 | `fragment::tests::u_frag_unresolved_skips_only_port_predicates` | 未解析 drop/pass、端口 0 也无法命中端口谓词、无端口规则仍可命中 | E6-c |
| U-PREFIX-01 | `mask_src_prefix` 幂等（S3 用固定种子 LCG：512 地址 × 前缀 0..=128，未引 proptest） | `f(f(x)) == f(x)`，前缀内比特不变 | A12 |
| U-PREFIX-02 | 边界：`/0` 全零、`/32` 原值、`/128` 原值、IPv4 只动前 4 B、`>128` 夹取 | 逐字节相等 | A12 |
| U-KEY-01 | `sort_records` 是全序且结果与输入排列无关（S3 用 256 条 LCG 记录 × 4 种旋转；位于 `probe/src/aggregate.rs`） | 非递减 + 4 种旋转排序投影一致 + `count` 多重集不变 | A3 |
| U-KEY-02 | [契约 §7.3](../docs/Control-Agent-API-v2.md#73-测试向量) | 保留 A/B/C 固定键，另用 TCP 帧经 parse_ip、evaluate、SampleEvent、AggKey::from_sample 复算 A/B（`probe/src/keyhash.rs`） | A10 |
| U-WIN-01 | `window_start/end` 在 `u64::MAX`、`window_ns` 不整除时无溢出 panic | 关系式成立 | A6 |
| U-WM-01 | `closed_window_watermark(now<grace)` 返回 `None` | 边界三态 | A6 A7 |
| U-FMT-01 | IPv6 RFC 5952：`::`、`::1`、末尾零压缩、嵌入 IPv4 不压缩 | 字符串精确 | A8 |
| U-FMT-02 | 未知 action/direction → `unknown`；未命中时 `rule_id=0` 的渲染 | 字符串精确 | A3 |
| U-PORT-01 | 端口 0/65535/网络序 `from_be` 往返 | 整数相等 | A8 |
| U-CLOCK-01 | 负单调偏移、跨 epoch、毫秒舍入、`window_end-window_start == window_ms` | 关系式 | A6 |

表中 `U-WIN-01`、`U-WM-01`、`U-FMT-01/02`、`U-PORT-01`、`U-CLOCK-01` 仍是计划项，
尚无同名测试（窗口与渲染语义目前由 L2 的 P-01..P-16 及守卫覆盖）；其余行已落地。

### 5.2 L1 契约（计划 14 条；S3 已落地 3 条 `C-SCHEMA-01..03`，E6-a PR2 新增 4 条 `C-RULE-01..04`，`csv_schema.rs` 已建，`cli.rs` 随 S4 的 driver）

| id | 场景 | 断言 | 覆盖 |
|---|---|---|---|
| C-CLI-01 | `--flush-ms 0` / `--window-ms 0` / `--scan-ms 0` | exit 1，stderr 含参数名 | A14 |
| C-CLI-02 | `--src-prefix-v4 33` / `--src-prefix-v6 129` | exit 1 | A14 |
| C-CLI-03 | `--window-ms u64::MAX` | exit 1，不 panic、不写出空 CSV | A14 |
| C-CLI-04 | 未知 `--sink`、未知 flag | exit 2（clap），stderr 快照 | A14 |
| C-CLI-05 | `--help` 全文快照（insta） | 与基线逐字一致 | A14 |
| C-SCHEMA-01 | 样本 CSV：7 列、类型、端口必为整数（含 0）、header 仅一次、`--append` 保留旧行 | 手写严格解析（只认 LF/逗号/无引号/固定列数，比 `csv` crate 更窄） | A8 |
| C-SCHEMA-02 | 聚合 CSV：16 列、`src_prefix` 是合法 CIDR、`(action,rule_id)` 分别为 `(block,1)` 与 `(pass,0)`、`window_complete∈{0,1}` | 严格解析（IPv4 `/24` + IPv6 `/64` 各一） | A6 |
| C-SCHEMA-03 | `--append` 时 header 不重复、并发写不互相覆盖（S3：8 线程 × 50 行从 barrier 同时 `create`，靠 sink 内 `flock`） | 1 行 header + 400 行全部可解析；跨进程由 L2 p12 与 `run_e2e.sh` 覆盖 | A8 |
| C-STATS-01 | `stats:` 行 token 集合与顺序固定、值全为十进制非负 | 逐 token 正则 | A2 |
| C-STATS-02 | `rows_written == sample_rows` | 等式 | A2 |
| C-STATS-03 | 11 个 token 全部存在（缺任何一个即失败） | 集合相等 | A2 |
| C-DOC-01 | README 的 CLI 参数表 ⊆ `Opt` 且默认值一致 | 表解析 + 逐项比对 | A11 |
| C-DOC-02 | README 的 CSV 列名与 `sink.rs` 常量一致 | 字符串相等 | A11 |
| C-EXIT-01 | 正常 SIGINT 退出码 0；写盘失败退出码非 0 | exit code | A15 |
| C-RULE-01 | agent 规则契约：`dst_ports` 9 个（超 `MAX_RULE_PORTS`） | 配置被拒：ack `REJECTED` + `config.invalid_document`，不 apply | A10 |
| C-RULE-02 | 20 条规则正常下发（`agent/tests/rules.rs`） | ack `APPLIED`、`degraded_features` 为空、capability `rules_execution=true` | A10 |
| C-RULE-03 | `enabled=false` 留洞 + priority 顺序 | 禁用规则占下标但不执行，其余按 priority 升序生效（`rule_index` 与下标一致） | A10 |
| C-RULE-04 | 连续多次 apply | mock 收到 1、2、3 三代配置，含空规则表，真机切换见 E-09 | A10 |

`C-SCHEMA-01..03` 直接驱动 `CsvSink`/`AggCsvSink`（真实写盘）而不启动 `probe` 进程：
启动进程需要 eBPF 与 root，违反"新测试在无 root、无内核 host 上可跑"。CLI 进程级契约
（`C-CLI-*`、`C-STATS-*`、`C-DOC-*`、`C-EXIT-01`）等 S4 的无 BPF driver 落地后再补。

`C-RULE-01..04` 位于 `agent/tests/rules.rs`，按语义归 L1，由 `--layer agent` 调度（`ConfigDocument` → apply → ack），
同样无 root、无内核，随 `cargo xtask test --layer all` 执行。

### 5.3 L2 进程内管线（26 条）

驱动方式：

```rust
let mut h = Harness::new(config);          // 假 AGG/假 ringbuf/假时钟
h.at_ns(1_000_000).sample(ev_a).agg(key_a, AV { count: 1, .. });
h.at_ns(2_000_000).tick();                 // drain + scan + report
h.sigint();
let (samples, aggs, stats) = h.finish();   // 归一化后可做 insta 快照
```

| id | 场景 | 断言 | 覆盖 / 迁移自 |
|---|---|---|---|
| P-01 | 单窗口同键 3 包 | 1 行 `count=3`、first/last=min/max、`window_complete=1`、样本 1 行 | A2 |
| P-02 | 同一 key 两个 CPU 槽位 | 求和 / min / max / 标志取或 | A3 |
| P-03 | 两个源地址同属 /24 | 1 行 `src_prefix=10.99.0.0/24`、`count=6` | A3 |
| P-04 | 相邻两窗口 | 2 行、边界相接、无重复窗口、`Σcount` 守恒 | A6 |
| P-05 | 空窗口 | 水位线推进，不产出空行 | A6 |
| P-06 | 迟到样本 + 迟到 key | `late_dropped` 精确计数、旧窗口不被重开 | A2 |
| P-07 | SIGINT 时窗口未关闭 | partial 行 `window_complete=0` + stats 全 token | A7 |
| P-08 | ringbuf 满（`SampleSource` 返回 Err/None） | `sample_failed` 计数、`sample_dropped=1`、**count 不变** | A13 新增 |
| P-09 | AGG 插入失败 | `agg_overflow` 计数、该包不产样本、不 panic | A13 新增 |
| P-10 | malformed：长度 48/63/65、`family=5`、`family=0` | `malformed` 计数、**不写任何 CSV 行**、不崩 | A13 新增 |
| P-11 | 记录长度随机（proptest，1..=256 B）→ **已改为确定性扫描**：长度 1..=256 × family 0..=255 全组合，不引入 proptest | 只有 64 且 family∈{4,6} 才进管线 | A13 新增 |
| P-12 | 两进程 `--append` 同一文件（线程模拟） | 行数守恒、无错位/覆盖 | A8 |
| P-13 | sink 写失败（只读目录 / ENOSPC 模拟） | 进程返回非 0、错误信息含路径、不吞异常 | A15 新增 |
| P-14 | 时钟：负偏移（启动晚于窗口起点） | `window_start_ms` 可早于启动时间，跨度恒等 | A6 |
| P-15 | 极端时长：`window_ms=1`、`grace_ms=0` | 无除零、无同窗口重复上报 | A6 |
| P-16 | `Σcount == 注入包数` 的不变式（脚本化序列；S2 用确定性序列，未引 proptest） | 守恒 | A4 A5 |
| P-17 | `p17_blocked_rows_carry_action_and_rule_id`：同五元组一条 pass、一条 block（E6-a PR2） | 聚合 CSV 两行；命中行文本 `action=block,rule_id=1`、未命中 `action=pass,rule_id=0`；16 列表头/列数不变 | A10 |
| P-18 | `p18_apply_flushes_before_generation_swap`：注入时钟 + 假 `AggStore`（E6-a PR2） | 旧窗口按**旧** `window_ns` 先 flush 落盘，随后 `set_config` 才切到新宽度（design §5.2 步骤 5→6；真机 apply 的可见效果由 E-09 覆盖） | A10 |

L2 共 26 条，含 P-01..P-18、3 条渲染与 schema 守卫、2 条配置与 flush 测试及 3 条 E8 样本测试。

### 5.4 L3 真机 e2e（12 条，全 Rust，默认覆盖 E-01..E-12）

| id | 场景 | 断言 | 覆盖 |
|---|---|---|---|
| E-01 | attach 生命周期 | `bpftool net` 有 attach → 退出后为空；无 probe 进程残留；`run_cnt` 增长 | A8 A11 |
| E-02 | IPv4 定帧 100 包（AF_PACKET，单窗口 200 ms） | `Σcount=100`、`packets_total=100`、无 late/malformed | A2 A4 |
| E-03 | 帧矩阵端到端（`index.tsv` 全量） | 每帧对应 CSV 行的 family/地址/端口/proto 与 fixture 期望一致 | A12 新增 |
| E-04 | SIGTERM 未关闭窗口 | partial 行 + stats 完整 + flush 成功 | A7 |
| E-05 | `CONFIG` 版本被改成不可识别值后发包 | `STATS_CONFIG_MISSING` 累加，普通非分片流仍 pass，计数正常；v3 的分片字段回退为 drop/2000 ms | A13 新增 |
| E-06 | `small-maps` 特性构建（AGG=1024）+ 1100 个不同 key | `agg_overflow>0`、已接受 key 的 count 守恒、无丢包 | A13 新增 |
| E-07 | 双端并发 `--append`（veth 两端各一 probe） | 一份 CSV 两种 iface、行数守恒、无交错损坏 | A8 |
| E-08 | 规则拦截（E6-a PR2）：bootstrap `generation=0` attach 后 `apply_config(gen=1, 1 条 priority=1/ACTION_BLOCK/dst_ports=[8080])`；`case_e08_rule_block`（`probe/tests/e2e.rs`），`cargo xtask e2e --case e08` | (a) 发往 8080 的帧在接收端 0 包；(b) 聚合 CSV 出现 `action=block, rule_id=1, count=N` 行；(c) 未命中流量仍 `action=pass, rule_id=0`；(d) `STATS[CONFIG_MISSING]` 不增长 | A10 |
| E-09 | `case_e09_rule_hot_update`，独立 veth 同一 UDP 流，持续发包并调用 `apply_config` 做 generation 1→2→3；包含 generation 1 的幂等重试与 generation 1→3 同槽冲突 | 失败重试先回读 `CONFIG` 再确认实际代号；同槽更新不写 `RULES`；两次切换各自 flush 旧行/样本，三代聚合为 block/1→pass/0→block/1，`packets_total`、样本数、配置异常与迟到计数对账，无重复 | A10 |
| E-10 | `e2e_fragment::case_e10_fragment_cache` | generation 0 与有规则时的 IPv4 首/非首片，端口规则与聚合归并，IPv6 Fragment→DestOpts→UDP，乱序、TTL 过期、同 ID 覆盖，map 和统计对账 | E6-c |
| E-11 | `e2e_fragment::case_e11_fragment_policy` | 仅非首片默认 drop，声明长度外的伪造端口不学习，IPv6 原子分片不学习，可读伪造首片的 last-write-wins 边界，显式 pass 跳过端口谓词但继续其他规则 | E6-c |
| E-12 | 单接口 ingress 观测，两颗 CPU 发送同流，覆盖 TCP/UDP 的空闲 TTL、容量压力与规则热更新 | 同流仅创建一次，跨窗和规则代保持连续。BLOCK 不创建或刷新，分片/不完整头计入 UNKNOWN。压力回收后重见为 FIRST，统计、聚合与样本列序对账 | [流观测契约](../docs/design/E7-ingress-flow-observation.md) |

### 5.5 L4 长稳 / 性能 / 抖动（5 条，nightly）

E6-c 增加 `traffic replay` pcap 对照，普通 IPv4 UDP 与首片/非首片负载各以 100k pps、
500k 帧对基线/当前版交替三轮。核对发送 NDJSON、XDP 调用、分片统计与按端口聚合计数，
记录 BPF ns/帧。负载、真实退出码与结果见 [E6 报告 §8.3](REPORT-e6.md#83-traffic-replay-性能补测)。

| id | 场景 | 判据 |
|---|---|---|
| S-01 | 30 min 100k pps | `Σcount` 误差 ≤0.1%、`agg_overflow=0`、RSS 增长 <5% |
| S-02 | 性能回归 | `pps`/用户态 CPU/`sample_rows/s` 与基线 JSON 比值在 ±5% 内 |
| S-03 | 抖动探测：e2e 连跑 5 次 | 5/5 绿，flake 率 0 才允许上 gate |
| S-04 | SIGKILL（不可 flush） | 文档化的"允许丢 partial"，但 CSV 不损坏、可解析 |
| S-05 | `cargo mutants`（`aggregate.rs`） | mutation score ≥ 70% |

### 5.6 E10 控制面真机链路（4 条，跨 Rust/Spring/k3d）

约定同 §5：`E10-` 前缀；“层级”指 ADR-0015 的 CI 档位，`本地` 指开发者机器（`env-up.sh` 起的
栈）；命令细节只在 `CONTRIBUTING.md` §6.1，本表只写用例口径。

| id | 层级 | 前置 | 场景 | 期望 |
|---|---|---|---|---|
| E10-1 | 本地 / L2 | Docker + Compose v2；无遗留 `cc-*` 容器 | 一键起环境：`env-up.sh --profile dev` → `env-check.sh --profile dev` → 再执行一次 `env-up.sh` → `env-down.sh` | dev 就绪 ≤3 min、`env-check` 全绿、第二次 `up` 幂等无副作用、`down` 后 `docker ps` 无 `cc-*` 且 `k3d cluster list` 无 `cc-train0` |
| E10-2 | 本地 / L3 | 宿主 Linux + k3d v5.9.0（特权 Pod）；E8 的 `cc-agents` 命名空间/TLS secret/netpol 已就绪 | agent 上报：`env-up.sh --profile train0 --agent` 后等 `kubectl -n cc-agents get pod probe-agent` Ready、agent 日志连上 9090；重启 Pod 两次再看 `control.agent` | Pod Ready 且 XDP 挂在 `veth1a`；`machine_id='probe-agent'` 的行数保持 1（不随 Pod 名漂移膨胀）；`env-up --agent` 自动写入准入行（`agent_id=agent-m1`、`status=active`）；日志无 `--window-ms must be between` 类拒绝 |
| E10-3 | 本地 / L3 | E10-2 成功；E8-1 的 `report_sample` 已合并落库 | 造流入库：`chain-check.sh`（`kubectl exec -c load -- xtask send --iface veth1b --count 100 --only accept` → 30s 轮询三表 → 引用完整性 SQL → 二次发送） | `report_window ≥1`、`report ≥1`、`report_sample ≥1`，`report_sample(window_id,key_hash)` ⊆ `report` 0 行违规，窗口数继续递增；失败落 `out/ci/chain/<ts>/` 并非 0 退出 |
| E10-4 | L2 / L3 | `.github/workflows/chain.yml` 已合入；PR 命中 `control-center/**`、`probe/**`、workflow 自身；L3 需 nightly 或 `workflow_dispatch` | CI 档位：PR 跑 L2；手动/定时跑 L3；故意改坏 `smoke.sh` 的断言看 L2 变红 | L2 在 PR 上绿且阻断（红则不能合并）、`gate` 把 skipped 聚合成绿；L3 成败都不影响 PR 合并，且每次运行都有 `chain-evidence-*` artifact（含 `out/ci/chain/`） |

### 5.7 E8 样本上报（6 条，跨 Rust agent/Spring/k3d）

约定同 §5 与 §5.6：`E8-` 前缀；“层级”指 TEST-PLAN §3 的分层与 ADR-0015 的 CI 档位，`本地` 指开发者机器。
用例口径与实现状态见 [`REPORT-e8.md`](REPORT-e8.md)，设计与验收口径见
[`../docs/design/E8-sample-reporting-plan.md`](../docs/design/E8-sample-reporting-plan.md) §9；本表只写用例，不复制状态。

| id | 层级 | 前置 | 场景 | 期望 |
|---|---|---|---|---|
| E8-1 | 本地 / L0+L2 | 无 | 窗口组装：`ReportWindows` 按窗口/grace 边界切窗，Tee 同时写 CSV 与上报端口；`agent/tests/happy.rs` 与 `cargo xtask test --layer all` | 窗口号/起止时间/partial 标志正确；给了 `--csv-dir` 仍上报（两个端口各自收数据）；CSV 行数与窗口聚合一致 |
| E8-2 | 本地 / L0 | E8-1 | 样本生成与上限：同一 `(window_id,key_hash)` 多次出现、单窗超 1000 条样本或超 3 500 000 字节；`agent/tests/batching.rs`、`happy.rs`，单测 `agent/src/report.rs` | 每 `(window_id,key_hash)` 至多 1 条样本；单窗 ≤1000 条且编码 ≤3.5 MB；排序 block 优先、同组 key_hash 升序；先保聚合再配样本，`truncated` 覆盖聚合或样本任一被略 |
| E8-3 | 本地 / L2 | E8-2 | 磁盘 spool 与空间不足：小窗数/小字节配额、进程重启、`--spool-overflow=drop-newest\|drop-oldest`；`agent/tests/disk_full.rs`、`restart.rs`，单测 `agent/src/spool.rs` | `.smp` 先于 `.agg`、tmp→fsync→rename→fsync(dir)；先淘汰样本→墓碑窗口（`truncated=true`、聚合/样本为空）→整窗丢弃并计数；`drop-newest` 绝不删最旧未上报窗口 |
| E8-4 | 本地 / L0+L2 | E8-3 | boot epoch 与错误矩阵：假定重启/换 boot、`classify` 七类响应、响应不一致、关闭顺序；`agent/tests/{boot_epoch,retry,reconcile,shutdown,cli,offline}.rs`，单测 `epoch.rs`/`client/classify.rs`/`reconcile.rs` | epoch 持久化在 `--state-dir`（非 spool）且原子写、每 boot 只增一次；仅 `sum(accepted+duplicates+rejected)==n` 才按响应删窗；INTERNAL 有限次后留 spool、UNKNOWN 3 次 deadletter；关闭顺序 flush→shutdown→final report→fsync |
| E8-5 | 本地 / L3（k3d） | E8-4；控制面迁移到 `control-011`；`cc-agents` 命名空间/TLS secret/netpol 就绪 | 控制面接收与 truncated 端到端：`ReportSamplesTest`（`samplesAreStoredFieldByField`、`replayOfIdenticalSamplesIsAllDuplicates`、`truncatedWindowAndSampleDroppedAggregateRoundTrip`、`keyHashLengthIsEnforcedByTheSchema`、`windowNearLongMaxDoesNotOverflowTheRetentionCheck`）、真 PG IT、`bash control-center/scripts/k3d-agent-check.sh`（内部 `chain-check.sh` step1–6） | 样本字段级入库、相同重放全为 duplicates、truncated/sample_dropped 往返、`key_hash` 32 B CHECK、cursor 接近 `Long.MAX` 时保留不溢出；`PASS report_window≥1 report≥1 report_sample≥1 truncated=PASS` 且 0 orphan / 0 mismatched；Pod 不可用时 `truncated=SKIP` 不算通过（见 REPORT-e8 §5） |
| E8-6 | 文档 | E8-1…E8-5 已合并 | 文档收尾：本报告、本表、设计偏差回写、ADR-0016/0017、README 过时表述 | 文档数字与仓库/运行记录一致；未实现项（D7 保留、生产默认样本）如实标注；仅文档改动，Rust 全层门禁本次重跑（428 passed / 0 failed），control-center/k3d 引用既有记录 |

---

### 5.8 E11 开发期造流器

按[设计草案](../docs/design/traffic-generator-plan.md) §10 登记。W1–W3 的纯逻辑用例进 L0，
本地 UDP 与 veth 速率验收单独记录。GT-07/08 由 `traffic` 的 pcap/时间换算单测覆盖，GT-11/12 由
`traffic watch` 的接口级测试覆盖（注入请求，不打开真实监听端口）；W4/W7 的 veth 实测、W7 真机
未验证项与逐条证据见 [`REPORT-e11.md`](REPORT-e11.md)。登记不代表通过，实现状态以该报告为准。

| 编号 | 切片 | 输入 | 预期 |
|---|---|---|---|
| GT-01 | W2 | 单 profile 虚拟时钟调度 1 s | 每秒达到目标，余数结转 |
| GT-02 | W2 | 暂停、恢复、改速率 | 恢复按新速率，无突发补包 |
| GT-03 | W1 | 权重和、端口越界、标签冲突 | 报错定位到字段 |
| GT-04 | W1 | 同 seed 两次装载 | 五元组序列 hash 相同 |
| GT-05 | W1 | IPv4/IPv6 × TCP/UDP × VLAN/QinQ | 逐字节匹配 golden |
| GT-06 | W1 | UDP 的 VLAN、任意源地址 | 显式拒绝或警告 |
| GT-07 | W5 | pcap 四种 magic、截断、坏长度 | 按 §7.1 解析或拒绝 |
| GT-08 | W5 | speed/rate 时间换算 | 间隔表各点零误差 |
| GT-09 | W3 | CSV 一致、缺键、多键、尾部不完整窗 | 退出码与差异报告正确 |
| GT-10 | W3 | index.tsv 的 16 帧 | 接受、拒绝与键投影符合夹具 |
| GT-11 | W6 | SSE 首帧、增量、重连，接口级 | 事件顺序与 Last-Event-ID 正确 |
| GT-12 | W6 | token、Origin，接口级 | 401/403 正确，无写端点 |

E11 控制台回归补充了 A2 受管进程握手与控制、A3 HTTP 幂等/权限/SSE、B 批次边界和急停、C verify 五类结果及 pcap 有界上传。目标测试分别为 traffic/tests/console_process.rs、console_http.rs 和 console_evidence.rs。真实浏览器与 Windows 转发验收需要宿主端继续执行。

## 6. 确定性与抗抖动

| 风险源 | 现有做法 | 新做法 |
|---|---|---|
| 窗口边界相位 | 先跑一次校准测量 `WIN_PHASE`（`run_aggregation.sh:118-160`），再 `sleep 0.05` 轮询 | L2 用虚拟时钟精确置边界；L3 把窗口压到 200 ms，一帧表在 1 ms 内发完，**断言关系式**（`end-start==window_ms`、`first_seen≥start`、`last_seen<end`）而非绝对毫秒 |
| 流量数量不精确 | `ping -f -c 1000`，靠内核不丢 | AF_PACKET 定帧，sender 返回精确 `sent`，`count==sent` 硬断言 |
| 等待方式 | 固定 `sleep` + 20 s 超时 | `wait_until(predicate, timeout)` 轮询 CSV 行数/进程退出；**仓库内禁止固定 sleep**（lint 可加 `grep -n "sleep [0-9]"` 门禁） |
| 用例互相干扰 | 固定 IP/netns，注释要求错开跑 | 每用例自建 `pe2e<pid>_<case>` netns + 独立 /24，`Drop` 清理 |
| 重试掩盖问题 | 无重试（坏了就红） | 仅 L3 允许 `--retries 2`，且重试次数进 JUnit 属性，flake 率作为指标暴露而非隐藏 |

---

## 7. CI 流水线

三档 gate：

| 档 | 触发 | 内容 | 预算 |
|---|---|---|---|
| fast | 每个 PR | `fmt --check`、`clippy -D warnings`、`nextest l0+l1+l2`、`cargo deny`、覆盖率上传 | **< 2 min** |
| bpf | 每个 PR（并行） | `cargo +nightly build -p probe-ebpf --target bpfel-unknown-none -Z build-std=core`（等价 build.rs 的编译门） | < 2 min |
| e2e | push main / 打 tag / 手动 | 特权容器内 L3（`--privileged`，挂 `/sys/kernel/btf`），产物：JUnit + 归一化 CSV + `bpftool net` | < 6 min |
| nightly | 定时 | L4（S-01..S-05）+ e2e×5 抖动探测 | 45 min |

控制中心侧的 E10 档位不在本表：`.github/workflows/chain.yml` 的 L2（compose 四镜像 build +
`smoke.sh`/`audit-check.sh`，PR 阻断）与 L3（k3d 特权 agent + `chain-check.sh`，nightly/手动，
`continue-on-error` 非阻断）对应 §5.6 的 E10-4，职责划分见 `docs/adr/0015-ci-tiering.md`。


```yaml
name: ci
on: [push, pull_request]
jobs:
  fast:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v4
      - uses: Swatinem/rust-cache@v2
      - run: cargo fmt --all --check
      - run: cargo clippy --workspace --exclude probe-ebpf --all-targets -- -D warnings
      - uses: taiki-e/install-action@nextest
      - run: cargo nextest run --workspace --exclude probe-ebpf --profile ci
      - run: cargo llvm-cov --workspace --exclude probe-ebpf --ignore-filename-regex '(^|/)(main|app)\.rs$' --fail-under-lines 90
  bpf:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@v4
      - run: rustup toolchain install nightly --component rust-src
      - run: cargo +nightly build -p probe-ebpf --target bpfel-unknown-none -Z build-std=core
  e2e:
    needs: [fast, bpf]
    if: github.ref == 'refs/heads/main'
    runs-on: ubuntu-24.04
    container:
      image: ghcr.io/${{ github.repository }}/aya-dev:ubuntu24.04-llvm23
      options: --privileged
    steps:
      - uses: actions/checkout@v4
      - run: cargo xtask e2e --junit target/e2e.junit.xml
      - uses: actions/upload-artifact@v4
        if: always()
        with: { name: e2e, path: target/e2e-*.{junit.xml,csv,log} }
```

配套要点：
- **镜像预热**：`aya-dev:ubuntu24.04-llvm23` 有 3.49 GB 且首次构建 5–6 min，推到 GHCR 后每次只 pull 增量；`cargo` 缓存用 `Swatinem/rust-cache`（含 `target/` 与 `~/.cargo`）。
- **BTF 依赖**：容器内需 `/sys/kernel/btf/vmlinux`（宿主内核 ≥5.8 且开启 BTF）。GitHub 托管 runner 满足；若未来换自托管，把该路径作为前置检查并 FAIL 得明确。
- **不要**在 CI 上用 `sudo`（G10 的根源），特权由容器 `--privileged` 提供。

---

## 8. 覆盖率与质量门

| 门 | 阈值 | 说明 |
|---|---|---|
| `probe` 行覆盖 | ≥ 90%（排除 `main.rs`/`app.rs`） | `main.rs` 是 8 行壳、`app.rs` 是 aya/tokio 接线，host 上跑不到，按文件名排除；原 `main.rs` 的可测逻辑在 `pipeline.rs`，该文件单独 ≥ 85% |
| `probe-common` 行覆盖 | ≥ 90%；`parse.rs` ≥ 95% | 解析器是安全关键路径 |
| mutation score | `aggregate.rs` ≥ 70%（nightly） | 防止"覆盖率高但断言空" |
| clippy | `-D warnings` | 含 `unwrap_used` 只对非测试代码放开 |
| `cargo deny` | 无 RUSTSEC / 许可证白名单 | 供应链 |
| 文档一致性 | C-DOC-01/02 必须绿 | README 是契约，不是文案 |

覆盖率对 `probe-ebpf` 无意义（无宿主执行），**不设阈值**；它的正确性由 E2/E3 保证。

**S2 实测基线（2026-11-12，`scripts/ci/coverage.sh`）**：`probe-common` 99.3%（152/153）、
`aggregate.rs` 98.3%（470/478）、`sink.rs` 94.3%（383/406）、`pipeline.rs` 88.3%（158/179）、
`ports.rs` 0%（0/61，aya 适配层）、合计 91.1%（1163/1277）。`pipeline.rs` 已过 85% 门，
但 CI 目前只上传报告、不设 `--fail-under-lines`：`ports.rs` 的 0% 会把整体拉到阈值边缘，
等 S5 补齐长稳与真机覆盖后再把门打开（届时需决定 `ports.rs` 是排除还是补 host 侧桩）。

**S3 实测（2026-11-12，同一命令）**：`parse.rs` 99.1%（323/326）、`probe-common` 99.2%
（523/527 = `lib.rs` 200/201 + `parse.rs` 323/326）、`aggregate.rs` 98.5%（541/549）、
`sink.rs` 94.3%（383/406）、`pipeline.rs` 88.3%（158/179）、`ports.rs` 0%（0/61）、
合计 93.2%（1605/1722）。两条 `probe-common` 门（≥90%、`parse.rs` ≥95%）已满足；
整体仍不设 `--fail-under-lines`，原因同上（`ports.rs` 的 0%）。`parse.rs` 剩 3 行未覆盖：
`take` 的 `src.len() != N` 防御分支与 `checked_add` 溢出路径，均不可由合法 `Pkt` 实现触发。

---

## 9. 迁移路线

| Sprint | 内容 | 产出 | 依赖 | 人日 | 退出标准 |
|---|---|---|---|---|---|
| **S1 基建** | `verification/` 纳入 git（或独立仓库）；`cargo xtask` 骨架；nextest + llvm-cov + JUnit；删 `sudo -E` runner；修 G11；CI fast/bpf 两档；现有 4 个 bash 挂进 `xtask e2e --legacy` | 绿 PR gate | 无 | 1.5 | PR 上有 <2 min 的 L0 gate；`cargo test` 不再需要 sudo |
| **S2 管线化** | E1 端口化 + L2 Harness + P-01..P-16 | `probe/tests/pipeline.rs` + 16 条用例 | S1 | 3 | A2/A3/A6/A7 的断言在 2 s 内跑完；`pipeline.rs` 行覆盖 ≥85%（`main.rs` 已拆成 8 行壳，口径见 §8） |
| **S3 解析器** | E2 下沉 + fixture 帧表 + U-PREFIX/U-KEY + C-SCHEMA | `probe-common/src/parse.rs`、`probe/tests/fixtures/frames/`、`probe/tests/csv_schema.rs` | S2 | 3.5 | 双层 VLAN/非首分片/截断各有单测；eBPF 目标仍可 attach |
| **S4 真机** | E3 定帧发送器 + E5 Rust driver + E-01..E-07；删除 3 个 bash 断言脚本 | `probe/tests/e2e.rs`、`testkit/`、`xtask send` | S3 | 4 | e2e < 6 min 且可 `-j` 并行；无固定 sleep |
| **S5 长稳与报告** | L4 + `xtask report`（JUnit→REPORT.md）+ `small-maps` 特性 + flake 看板 | 自动生成的 `REPORT-*.md` | S4 | 2.5 | A1–A15 全部有 test id 且报告自动生成；抖动 5/5 |

依赖关系是严格的（E2 依赖 E1 的 fixture 复用；E3 依赖 E2 的 `index.tsv`），但 **S1 与 S2 可以并行开工**：S1 改基础设施，S2 只碰 `probe/src`。

**进度（2026-11-12）**：S1、S2 已落地，结果与偏差见 `REPORT-layered-tests.md`；
S3 已落地（分支 `test/test-plan-s3`），`parse.rs` 行覆盖 99.1%、`probe-common` 99.2%，
整体 93.2%，`run_e2e.sh` 在特权容器 PASS，结果与偏差见 `REPORT-parser.md`。
S4 已落地（分支 `test/test-plan-s4`）：E-01..E-07 全 Rust、`cargo xtask e2e` 默认
`-j 4` 全绿且约 10-20 s，`run_e2e.sh`/`run_e2e_ipv6.sh`/`run_aggregation.sh` 已删除，
只剩 `run_perf.sh` 走 `--legacy`；S4 抓到的两个产品 bug（L4 端口字节序、
启动期 SIGTERM 竞态）与偏差见 `REPORT-e2e.md`。
S5 未开工。计划正文已按实测对齐：§3 各层用例数、§4 E2 的 `Result` 签名与
`take::<N>` 方案、§5.1/§5.2 的用例与位置、§8 的 S3 覆盖率；历史偏差另记在
`REPORT-parser.md` §5。

**第 0 天就能做的三件小事**（不等重构；S1 已全部完成）：
1. `verification/` 进 git —— 现在就丢在版本控制外，风险最大、成本最低。
2. `check()` 失败时把被测命令的 stdout/stderr 打到日志，并把 `exit "$FAIL"` 改成 `[ "$FAIL" -eq 0 ] || exit 1`。
3. 给 `validate()`（`probe/src/main.rs:298-333`）补 4 个单测——它已经是纯函数，只是没人测。

---

## 10. 完成标准（DoD）

- [ ] 每个 A1–A15 验收项都能用一个 `test id` 精确定位，且 `cargo xtask report` 自动生成证据。
- [ ] `cargo xtask test` 在无 root、无网络的干净机器上 < 30 s 全绿（覆盖 L0–L2）。
- [x] `cargo xtask e2e` 在特权容器内 < 6 min 全绿，可 `-j 4` 并行（实测 10-20 s）。
- [ ] 仓库内 0 处固定 `sleep`、0 处 `exit $FAIL`、0 处 `sudo` in CI。
- [ ] 人为回退任一 bug（例如把 `window_complete` 恒置 1、把 `late_dropped` 恒置 0），必须有测试变红——这是"测试有效"的唯一证明，用 `cargo mutants` 或手工 mutation 抽查。
- [ ] 抖动：连续 20 次 CI e2e 无失败（flake 率 < 1%）。

---

## 11. 范围外

- 内核版本矩阵（只承诺 nightly 的一个 LTS + 容器内固定内核）；多架构（arm64 的 XDP 语义差异另立项目）。
- Verifier 层面的 fuzz（用 `bpftool prog load` 的性质测试成本过高，本期不做）。
- UI/管理面（Train 0 尚未引入）。
- 引入 pytest/pytest-bdd/Bats 等异构测试栈——仓库是 Rust，测试也应是 Rust，否则又多一套要维护的语义。

---

## 12. 风险

| 风险 | 概率 | 影响 | 缓解 |
|---|---|---|---|
| E2 的 `Pkt` trait 被 verifier 拒绝 | 中 | 阻塞 S3 | 1 天 spike 先验证；备选"首 128 B 拷栈"，用 A9 基线守 ≤2% 回退 |
| 特权容器在 CI 不可用 | 低 | e2e 只能本地跑 | 保留自托管 runner 备选；e2e 不阻塞 PR（只阻塞 main） |
| 用例数增长后维护成本 | 中 | 变成新的"粗糙" | 表驱动 + fixture 单源；每条新用例必须能指出它守护的是哪条契约 |
| L2 假内核与真内核语义漂移 | 中 | 假绿 | E-01/E-03 强制走真机；`for_each_slot` 的假实现与 `AggMap` 实现共享同一份合并代码 |
| 重构期功能回归 | 中 | Train 0 交付延期 | 顺序是"先加测试再改结构"：S2 先用现有结构加 L0/L1，再端口化 |
