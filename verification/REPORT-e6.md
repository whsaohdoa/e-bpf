# E6-a 规则执行验收记录

**结论为暂不关闭**。目的端口字节序已修复，业务 A/B 复算通过（§3）。既有 L3 用例合计耗时仍待复核（§4）。[Issue #31](https://github.com/whsaohdoa/e-bpf/issues/31) 继续开放。

2026-12-14（上海），依据 [v0.4 §5.4、§7–§9](../docs/design/E6-rule-execution-plan.md) 与 [契约 §7.3](../docs/Control-Agent-API-v2.md#73-测试向量)。基线 [#38](https://github.com/whsaohdoa/e-bpf/pull/38) `5e4b6a5`，规则接线 [#39](https://github.com/whsaohdoa/e-bpf/pull/39) `4fe989d`，主线 `01e4343`，修复前的测试代码 `6280d4e`、`d98dabe`。无生产代码、ABI、CSV、proto 或冻结向量变更。排除 E6-b 默认拒绝、E6-c 分片缓存、E11 及控制面部署。

环境为特权 aya-dev，WSL2 6.6.87.2-microsoft-standard-WSL2，x86_64，20 CPU，Rust 1.99.1，nightly 1.101.0（41089d07a），bpftool 7.4.0。Docker 后端中断后已恢复，以下采用完成的重跑结果。未安装 nextest，xtask 回退到 cargo test。

## 1. 验收矩阵（修复前）

| 设计要求 | 已有自动化与缺口 | 本轮处理和实测 |
|---|---|---|
| §7 U-ABI-07/08、旧布局 | [common](../probe-common/src/lib.rs) 布局与常量 | 复跑通过。SampleEvent/AggKey/AggValue/ProbeConfig 为 64/56/32/32 B，RuleEntry/RuleTable 为 72/2312 B |
| U-RULE-01..03 | 空表、地址族、协议和 ICMP | 复跑通过 |
| U-RULE-04..07 | 前缀边界、跨族、目的地址和多端口 | 复跑通过 |
| U-RULE-08..11 | 首命中、禁用留洞、三元组、忽略 state_mask | 复跑通过，common 共 32/32 |
| L1 规则与能力 | [C-RULE-01..04](../agent/tests/rules.rs) 由 agent 层调度 | 4/4。9 端口拒绝，20 条 APPLIED 且无降级，Register 能力为 true，代号 1→2→3 |
| L1 CSV | [C-SCHEMA](../probe/tests/csv_schema.rs) 原只验证动作值域 | 增加 block/1 与 pass/0 的列值对照，3/3。样本 7 列、聚合 16 列，表头另由 sink 单测锁定 |
| L2 规则行与刷新 | [P-17/18](../probe/tests/pipeline.rs) 已有假表和时钟，缺拦截样本关联 | P-17 核对 reason、样本 block 与行摘要，P-18 保留旧窗宽度断言。26/26 |
| L3 E-01..07 | [既有驱动](../probe/tests/e2e.rs) 无规则回归 | 7/7，含配置版本异常回退与 small-maps。未比较含时间戳的整份 CSV 字节 |
| E-08/E-09 | 已有 E-08，缺真实 apply 刷新 | 两条单跑及默认 L3 均通过，见下节 |
| A/B 复算 | [固定 A/B/C](../probe/src/keyhash.rs) 直接构造键，绕过端口解析 | 固定向量通过，新增 U-KEY-02 的 A/B 两条均失败 |
| §8 PR3 | 缺报告，帮助和限制表过时 | 同步索引、测试计划、契约、使用说明与状态，保留设计历史 |

L0 合计 224/226（agent 149、probe 43/45、common 32）。`--layer all` 退出码 2，L0 失败后各层独立补跑。agent 213/213 含重复的 149 个库测试与 64 个集成测试，含 [延迟应用与版本 ACK](../agent/tests/deferred_config.rs)。fmt、Clippy、release 构建和 xtask bpf 均通过，后者提示未使用依赖 aya-log-ebpf。文档测试命令成功，5 个目标共 0 个用例。

## 2. 真机窗口证据

- E-08 复用进程内 attach 和 UDP 接收器。53 端口收 10/10，8080 收 0/10。聚合分别为 pass/0 与 block/1，各 10 包，packets_total=20，config_missing=0。
- E-09 使用独立 veth，同一 UDP/53 帧各发 10 次。generation 1 拦截 53，等待 STATS 后 drain，尚无聚合行。改为 generation 2 拦截 8080，apply 返回时已写旧窗 block/1/10、complete=0 和 1 条样本。按单调时钟进入新窗，tick 后得到 pass/0/10、complete=1。旧窗结束和新窗开始均为 1797187588581 ms。退出后旧行未改，2 行聚合、2 行样本、20 包，缺配置、溢出、采样失败、畸形和迟到均为 0，已 detach。
- 单跑 E-08/E-09 分别为 0.86/1.03 s。全套默认对象 8/8（2.43 s），small-maps 1/1（0.41 s）。E-09 验证驱动回读代号，信封版本由 agent 测试覆盖。未验证切换瞬间持续并发到包。

## 3. 目的端口字节序与复验

修复前，`cargo xtask test --layer l0` 复现 `sample_path_contract_a/b`。用 IPv4 TCP fixture 设置 10.0.1.7 → 10.0.2.5:8080，经 parse_ip、evaluate、SampleEvent、AggKey::from_sample 重建 /24 键。判决分别为 (0,0,0) 和 (1,1,1)。56 B 输入仅偏移 53–54 不符，实际尾部 `901f06`，规范为 `1f9006`。

| 向量 | 冻结 SHA-256 | 业务路径实测 |
|---|---|---|
| A | `2bd3476570235caf978971eac565dc1e63931786ae3c817bd31ea795c3e23c4a` | `b0e8f45ac47168c72056fc7db0dcdcbe99ee646150e3b193b54478cdfc33eebc` |
| B | `2da4fcf437006d16db67fb98e71cc0d6e5248715e11ef6d4811786a7b6f8f115` | `7c797ebb54338ccdb0f167c5612cf76cd59f814ce1363060ef95a50c7b7c896a` |

[解析器](../probe-common/src/parse.rs) 按原始网络序保存端口，from_sample 原样复制，key_hash_input 再调用 to_be_bytes()，导致小端机器上两个不同的端口字节颠倒。固定测试直接给主机序数值 8080，未覆盖此差异。[样本](../probe/src/pipeline.rs) 和 [聚合上报](../agent/src/report.rs) 共用同一函数，内部关联仍可成功，但外部按显式维度复算会不一致。C 仅验证固定键，未跑 IPv6 业务路径。

**修复后**，`key_hash_input` 用 `to_ne_bytes()` 直接取出端口的网络序字节。固定键也按网络序构造，契约向量和业务断言均保留。`cargo xtask test --layer l0` 通过 226/226，含固定 A/B/C 与业务 A/B。

**历史窗口**按 `(agent_id, window_id, key_hash)` 去重（[契约 §2.5](../docs/Control-Agent-API-v2.md#25-幂等)）。样本和聚合行入队前已写入哈希，原样重试保留原键。小端平台上，若端口的两个字节不同，用新版重新生成旧窗口会改变哈希，可能重复入库。此次未改写历史数据。

## 4. 性能与资源

在同一 aya-dev 中对 #38 与当前生产代码分别构建 release，交替运行 [run_perf.sh](run_perf.sh) 各 3 次。两版均用 MODE=new 显式隔离聚合文件，单端口 UDP，64 B，5 s，目标 100000 pps，generation 0。第一轮按 perf0 的程序 ID 和 map_ids 核对 bpftool 输出。

| 实测项 | #38 | 当前 |
|---|---:|---:|
| xlated 字节 / 8（指令槽） | 7216 / 902 | 14392 / 1799 |
| JIT 字节 / 程序 memlock B | 4578 / 8192 | 9915 / 16384 |
| AGG / RULES memlock B | 100664832 / 无 | 100664832 / 5008 |
| 每轮发送 / 聚合 / 发送错误 | 500000 / 500000 / 0 | 500000 / 500000 / 0 |
| UDP 接收参考值 | 496111、492792、497264 | 496997、495553、496372 |
| probe CPU %（schedstat） | 0.033、0.037、0.034 | 0.032、0.039、0.035 |
| E-01..07 逐条串行合计 s | 3.49、3.57、3.46 | 3.94、3.98、4.11 |

- 指令槽比值 1.9945，低于 2 倍目标。RULES 值区推算 2×2312=4624 B，内核实际记账多 384 B。[数据面](../probe-ebpf/src/main.rs) 代码核对得到 generation 0 跳过 RULES，非零增加一次查表，最多比较 32 条且首命中退出。未动态计数。
- [#39 历史实测](https://github.com/whsaohdoa/e-bpf/pull/39) 记录 generation 1 同为 1799 槽，栈 376→448 B，两个预留阶段移除前后 xdp 段哈希相同。此次未重建去掉占位调用的对象。
- 六轮均达目标，sample_failed、agg_overflow 均为 0。UDP 接收数低于发送数，不能据此宣称端到端零丢包。CLI 不装载规则，带规则吞吐及饱和上限未验证。
- **旧用例耗时未达标**。两版均放在容器 /tmp，逐例取 libtest 时间相加，排除编译，保留挂载和等窗口时间。三轮 42 次均通过，中位数增加 0.49 s（14.0%）。基线和当前 E-05 的断言有差异，尚无法归因于每包处理。

## 5. 复现

在 aya-dev 仓库根运行。各命令独立执行，哈希失败时继续其余层。性能比较在两个 checkout 分别构建并交替执行最后一条命令，各三轮，确保 perf-ns 和 perf0/1 空闲。

```bash
export CARGO_BUILD_JOBS=3
cargo +nightly fmt --all -- --check
cargo clippy --workspace --exclude probe-ebpf --all-targets -- -D warnings
cargo xtask test --layer all
for layer in l0 l1 l2 agent; do cargo xtask test --layer "$layer"; done
cargo test --doc --workspace
cargo xtask bpf
cargo xtask e2e --case E-08
cargo xtask e2e --case E-09
cargo xtask e2e
for n in {1..7}; do cargo xtask e2e --case E-0$n; done
cargo build --release -p probe
MODE=new PROBE_NEW="$PWD/target/release/probe" PPS=100000 DUR=5 PAYLOAD=64 RUN_TAG="$(date +%s)" cargo xtask e2e --legacy --script run_perf.sh
```

运行期间另开终端用 `bpftool net show dev perf0` 获取程序 ID，`bpftool prog show id <id>` 与 `bpftool map show id <map_id>` 核对资源。现场数据在 `target/e2e/` 和指定的 `PERF_DIR` 中，不入库。回退字节序修复会恢复旧哈希，使小端平台上的业务 A/B 复算再次失败。

## 6. 本轮 E6-a 发布加固复验

驱动在写 `RULES` 前回读 `CONFIG`，用当前生效的 `config_generation` 判断目标槽。首次发布只接受代号 1，旧代号拒绝，同槽更新在写表前拒绝，`u32::MAX → 1` 的回绕也因目标槽仍由旧代号激活而拒绝。若一次调用已经写成功 `CONFIG` 但回读失败，重试先回读 `CONFIG`，再比较目标 `RuleTable` 和全部 `ProbeConfig` 字段。两者一致时按幂等成功接管实际代号，否则不写活动槽。写 `RULES` 或 `CONFIG` 前失败都保留原代号，Agent 下一次轮询可用同一代号重试。

E-09 扩展后在 aya-dev 真机通过。generation 1 的同代号重试成功且未改写活动槽，generation 1→3 的同槽发布失败并保持 generation 1，随后 generation 1→2→3 连续切换成功。持续 UDP 流共 30 个包，聚合与样本各 3 行，判决顺序为 `block/1`、`pass/0`、`block/1`，`config_missing`、`agg_overflow`、`sample_failed`、畸形和迟到计数均为 0。

快速复用槽位时，XDP 报文先读取 `CONFIG.config_generation`，按 `generation & 1` 取槽，再检查 `RuleTable.generation` 相等后才执行首命中规则比较。用户态始终先写完整表并回读，再翻转 `CONFIG`，因此在途报文只能看到翻转前的完整表或翻转后的完整表，不会读取用户态写入一半的规则。E-09 覆盖了顺序切换、同槽拒绝、幂等重试、实际收包、聚合和样本对账，未注入内核 map 写成功后人为制造的回读 I/O 故障。

## 7. E6-c C1 解析验收

基线为规则发布加固 #78。在特权 `aya-dev`（WSL2 6.6.87.2）中，`cargo xtask bpf`、`cargo xtask test --layer all`、`cargo xtask e2e` 全部通过，L3 含默认构建八项和小 map 构建 E-06。

- 单跑 E-01 通过内核 verifier，已挂载程序的翻译后大小为 8272 B，由 `bpftool prog show` 读取。实际嵌入对象的反汇编显示入口帧 216 B、解析子程序 80 B、`memset` 无本地栈访问。按该内核的 32 B 取整和零深度帧下限，最长栈路径为 224 + 96 + 32 = 352 B。修复前 verifier 报告合并栈 576 B。
- E-03 的 16 帧索引包含 9 个可解析帧。聚合计数、样本行数和 `packets_total` 均为 9，`STATS_FRAG_FIRST` 为 1。原有 CSV 列序、规则阻断与规则热更新断言在 L1/L2、E-08 和 E-09 通过。
- L0 分别验证双边界 L4 元数据和 E6-a 规则输入。声明长度较短的帧保留既有观察端口，内部 L4 元数据按声明长度截断。IPv6 扩展链仍按 base Next Header 和零端口进入规则及报表。

## 8. E6-c C2/C3 实现与复验（2026-12-30）

- 实现：新增共享 `FRAG_CACHE` LRU hash，64K 条目，`FragKey`/`FragValue` 为 40/16 B。`frag_resolve` 在 generation 检查外运行，首片学习网络序端口、TCP flags 和 `bpf_ktime_get_ns()`，非首片按地址族、协议、ID 查询并按 `frag_ttl_ms` 判定。IPv6 只扫描设计允许的八层扩展头。未解析非首片默认 `XDP_DROP`，显式 `frag_policy=1` 时跳过端口谓词并保留其它规则。
- ABI：`CONFIG_VERSION` 2→3。`ProbeConfig` 仍 32 B，偏移 0..26 保持，`frag_policy@27`、`frag_ttl_ms@28`。`STATS_LEN` 仍 14，`STATS_FRAG_*` 使用 4..7，E7 `STATS_FLOW_*` 8..13 未改。`RuleEntry`、`RuleTable`、`SampleEvent`、`AggKey` 和 CSV 16 列未改。agent protobuf 与 control-center proto 同步新增 8/9 字段，省略时使用 drop/2000 ms。
### 8.1 验证退出码

容器内的实际挂载点为 `/workspace`。验证使用独立挂载命名空间将同一仓库挂到 `/workspace/probe`，构建目录独立于宿主缓存。kernel 为 WSL2 `6.6.87.2-microsoft-standard-WSL2`。

| 命令 | 最终退出码 | 结果 |
|---|---:|---|
| `cargo +nightly fmt --all -- --check` | 0 | 通过 |
| `cargo clippy --workspace --exclude probe-ebpf --all-targets -- -D warnings` | 0 | 通过 |
| `cargo xtask test --layer l0` | 0 | 316 通过（agent 152、probe 48、probe-common 43、traffic 73） |
| `cargo xtask test --layer l1` | 0 | 3 通过 |
| `cargo xtask test --layer l2` | 0 | 26 通过 |
| `cargo xtask test --layer agent` | 0 | 216 通过 |
| `cargo test --doc --workspace` | 0 | 通过 |
| `cargo xtask bpf` | 0 | 通过 |
| `cargo xtask e2e --case E-10` | 0 | 1 通过 |
| `cargo xtask e2e --case E-11` | 0 | 1 通过 |
| `cargo xtask e2e` | 0 | 默认构建 E-01…E-05、E-07…E-12 共 11 项通过，小 map E-06 通过 |
| `cargo build --release -p probe` | 0 | 通过 |
| `git diff --check` | 0 | 通过 |

L0 实际覆盖 agent（152）、probe（48）、probe-common（43）和 traffic（73）四个 lib test target，共 316 项。traffic 的用例覆盖 GT 造流、帧/pcap 解析、控制台和对账。分片解析、缓存键、TTL、flags 与策略单测在 probe-common；E-10/E-11 通过真机 AF_PACKET 发送验证 traffic dataplane，不新增 traffic crate 专属的分片单测。

首轮失败分别来自 IPv6 单测帧的切片长度（L0 退出 2）、clippy 的测试断言写法（101）、旧构建产物内嵌的路径及 e2e 子模块被识别成独立 L1 测试（相关 xtask 退出 2）。内核第一次加载也因 verifier 处理到 1,000,001 条达到上限（e2e 退出 2）。将前缀掩码改成两段 64 位运算后正式对象通过加载，L0 的全前缀范围断言和既有哈希向量通过。

E-10 聚合六行合计 10 包，样本按现有键去重为五条。IPv4 generation 0 与规则启用后均可归并首片和命中的非首片，IPv6 Fragment→Destination Options→UDP 命中端口规则。两颗 CPU 的首片/命中计数槽分别为 1。E-11 的 `bpftool prog run` 返回 1 / 2 / 1，分别对应默认 drop、显式 pass 和无端口谓词规则的 block。

### 8.2 Verifier 与性能

| 指标 | main `b94ab1e` | C2/C3 |
|---|---:|---:|
| 内核翻译后字节 | 11168 | 14952 |
| 8 B 指令槽数 | 1396 | 1869（+33.9%） |
| JIT 字节 | 6681 | 8678 |
| BPF ns/包，依次三轮 | 120.75 / 123.94 / 122.82 | 133.70 / 121.70 / 120.64 |
| BPF ns/包，中位数 | 122.82 | 121.70（−0.9%） |

对两个 release 二进制交替各跑三轮 `cargo xtask e2e --legacy --script run_perf.sh`，全部退出 0。单 UDP 端口、非分片、64 B、100,000 pps、5 s，generation 0，流观测关闭。每轮都发送并聚合 500,000 包，`sample_failed=0`、`agg_overflow=0`。BPF ns/包为 `bpftool` 的 `run_time_ns / run_cnt`。三轮耗时范围重叠，固定速率仅验证该负载。实际 `FRAG_CACHE` 为共享 `lru_hash`，65536 条，键 40 B、值 16 B，含内核开销的 `bytes_memlock=7865856`（7.50 MiB）。

本轮未测物理 NIC、分片吞吐上限或 Java 控制面运行时。测试输出在 aya-dev 的 `/tmp/e6c-results`，E-10/E-11 的 CSV 和 verdict 在本轮构建目录 `/tmp/e6c-build/e2e`。

### 8.3 traffic replay 性能补测

使用仓库 `traffic` release 二进制的 AF_PACKET pcap 回放，在独立网络命名空间的 veth 对上比较基线 `b94ab1e` 和当前版。固定发送线程到同一颗可用 CPU，单线程，generation 0、流观测关闭。两组负载的每帧长度均为 106 B（含 Ethernet 头），目标 100,000 帧/秒，每轮发送 500,000 帧。每组基线/当前交替各跑三轮，共 12 轮。构建期间完成后才开始测量。

普通负载为 IPv4 UDP，源/目的端口 4000/5000。分片负载每个 IP ID 含首片（MF=1、offset=0）和一个非首片（MF=0、offset=9），两帧连续发送。pcap 包含 10,000 个分片集合，循环回放覆盖 ID 复用。各帧 IPv4 checksum 有效，UDP checksum 为 0。

```bash
cargo build --release -p traffic
taskset -c <cpu> traffic replay <plain-or-fragments.pcap> \
  --iface e6cttx --rate 100000 --loop --count 500000 --preload
```

| 负载 | 基线 BPF ns/帧，三轮 | 当前 BPF ns/帧，三轮 | 中位数变化 |
|---|---|---|---|
| 普通 IPv4 UDP | 124.57 / 125.53 / 132.40 | 139.55 / 144.75 / 134.04 | 125.53 → 139.55，+11.2% |
| IPv4 首片/非首片 | 130.48 / 127.45 / 136.61 | 332.72 / 302.92 / 309.41 | 130.48 → 309.41，+137.1% |

耗时使用同一程序发送前后的 `run_time_ns` 差除以 `run_cnt` 差。12 轮 traffic 和 probe 退出码均为 0，实发速率在 100,003.69–100,004.70 帧/秒，每轮 `sent=500000`、XDP 调用增量 500000、聚合 `Σcount=500000`，`sample_failed=0`、`agg_overflow=0`。

普通包的四个分片计数均为 0。当前版分片负载每轮 `FRAG_FIRST=250000`、`FRAG_HIT=250000`、`FRAG_MISS=0`、`FRAG_DROP_UNRESOLVED=0`，全部 500000 帧聚合到目的端口 5000。基线的首片 250000 帧聚合到 5000，非首片 250000 帧聚合到 0。缓存处理所增加的工作量反映在分片负载的耗时中。

本组普通路径结果与 §8.2 旧造流器的 −0.9% 有差异，保留两套实测口径。性能结论使用本组统一 AF_PACKET 回放的 +11.2% 与分片 +137.1%。这组固定速率测量覆盖了分片命中路径，物理 NIC、最大吞吐、miss/drop 高负载及 IPv6 分片性能仍待测。

完整 pcap、逐轮 NDJSON、聚合 CSV、退出码与 `results.json` 保存在工作区忽略目录 `target/e2e/e6c-traffic-perf/`。发包脚本也保存在该目录，运行产物不进入版本库。

### 8.4 性能差异复核与归因

§8.3 的每组三轮尚不足以精确估计性能分布，随后使用固定 CPU 的
`bpftool prog run … repeat 1000000` 做 12 组配对复核。两版同时装载，
每轮交替 baseline/current 与 current/baseline 顺序，预热后测量。输入仍来自相同 pcap，
分别测试普通报文、首片、缓存命中的非首片及 miss 的非首片。命中前写入同键首片，
避免 TTL 到期。数据取内核 test-run 返回的 `duration`（ns/帧）。

| 路径 | 基线中位数 ns/帧 | 当前中位数 ns/帧 | 配对差值范围 ns | 当前更慢的组数 |
|---|---:|---:|---:|---:|
| 普通 IPv4 UDP | 96 | 107 | −22…12 | 11/12 |
| 首片，同 ID 更新 | 98 | 203 | 91…109 | 12/12 |
| 非首片，缓存命中 | 93.5 | 129 | 32…38 | 12/12 |
| 非首片，缓存 miss | 93.5 | 128 | 30…37 | 12/12 |

普通包有一个基线离群值 130 ns，保留该值后仍有 11/12 组变慢，其余组差值为 8–12 ns。
这组结果支持普通路径存在可重复的额外开销。分片路径的每组差值也均为正。
test-run 使用固定热键，AF_PACKET 回放使用 10000 个分片键，二者的绝对耗时和增幅分别记录。
miss 在当前版返回 DROP、基线返回 PASS，其策略工作量随版本变化。

进一步在独立工作树从 `b94ab1e` 构建仅替换 `mask_src_prefix_into` 的实验版。
该版未包含分片缓存，其普通包 12 组中位数为 100 ns，配对基线为 96 ns，
12/12 组都增加 1–6 ns。前缀掩码改写能够解释普通路径的一部分额外开销。
完整当前版还新增分片配置读取/校验、PacketMeta 写入及 flags 分支，余下开销尚未逐项拆解，
因此不会把完整 11 ns 都归因于单一改动。

源码与装载后的 BPF 反汇编确认普通包在 flags 判断处跳过 `frag_resolve`，
从而跳过 `FRAG_CACHE` 访问。首片路径新增共享 LRU 的 `insert(BPF_ANY)`，
命中路径新增 LRU 查询、TTL 检查、端口补齐和命中统计。首片的新增耗时明显高于命中路径，
与共享 LRU 更新和键值准备的工作量一致。此处尚无逐 helper 的周期采样。

本轮测量和实验版构建均退出 0。正式功能代码未因本次归因发生变动。
12 组原始结果和实验脚本保存在 `target/e2e/e6c-traffic-perf/kernel-repeat/`、
`mask-only-repeat/` 及同目录脚本中。普通路径优化、分片高基数/多 CPU 的最大吞吐
和独立机器复核仍待后续验证。
