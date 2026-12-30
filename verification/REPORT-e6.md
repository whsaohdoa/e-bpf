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
普通路径的两种发送方式复跑与配对对照见 §8.5。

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

### 8.5 普通 IPv4 UDP 的两种造流方式复测

在 `aya-dev`（WSL2 Linux 6.6.87.2）用 §8.2–8.3 留存的 release 二进制比较
`b94ab1e` 和 `e11929b`。**历史的 +12.07 个百分点差异及相反方向未复现。**
原流程复跑时两种方法都测到当前版变慢，差值为 −12.90 个百分点。
统一条件后，12 个区组内的配对差中位数为 **+1.55 个百分点**
（95% bootstrap CI −5.78…+5.25）。差值均按 AF_PACKET 的版本增幅减 UDP socket 的版本增幅计算。

#### 原流程与计数审计

每格列出三轮 BPF ns/帧，按运行顺序排列。版本增幅用两版各自三轮中位数计算，
便于与 §8.2–8.3 直接比较。

| 流程 | 发送方式 | 基线三轮 | 当前三轮 | 版本增幅 |
|---|---|---|---|---:|
| 历史 | UDP socket | 120.75 / 123.94 / 122.82 | 133.70 / 121.70 / 120.64 | −0.91% |
| 历史 | AF_PACKET | 124.57 / 125.53 / 132.40 | 139.55 / 144.75 / 134.04 | +11.16% |
| 原样复跑 | UDP socket | 112.87 / 110.43 / 113.45 | 130.17 / 129.75 / 116.39 | +14.96% |
| 原样复跑 | AF_PACKET | 131.21 / 131.48 / 125.36 | 133.92 / 141.54 / 131.08 | +2.07% |

- 旧流程由历史外层脚本 `perf.py` 每约 200 ms 轮询一次。报告使用 attach 后至最后一次
  可读快照的累计值。它覆盖了发送前、发送中与发送后约 1 s 的 drain 阶段，
  两套原流程均无专门的 UDP 预热。旧脚本的 ping 在 attach 前完成。
  历史与复跑共 12 轮，实发和聚合都为 500,000，末次 `run_cnt` 都为 500,001，
  造流日志均为零错误，`xtask` 退出码均为 0。复跑的发送后轮询中，
  计数到 500,001 后与累计耗时一起保持稳定至卸载。
- 另用只捕获 ARP 的诊断各跑一版。两轮都在 attach 前捕获到发往接收端的 ARP request，
  并在首个 UDP 聚合时间附近捕获到 attach 后发往接收端的 ARP reply。
  两轮 XDP 从 0 增到 500,001，UDP 实发和聚合都是 500,000。这定位了诊断轮中多出的一次
  XDP 调用，历史轮次没有抓包。
- 原回放脚本在确认 attach 后取起点，发送进程结束后立即取终点，
  必要时轮询到计数达到实发量。复跑的六个普通包轮次，起点计数均为 0，
  差分、实发和聚合均为 500,000。复跑保留了两端 `bpftool` JSON，
  回放与 probe 退出码均为 0。历史回放只保存了按差分得出的 ns/帧与对账数据，
  `original-rounds.csv` 中相应的 `measured_ns` 由 ns/帧乘 500,000 反推，
  两端快照字段留空。复跑先完成旧流程的六轮，再运行原回放脚本的普通与分片共十二轮。
- 复跑旧流程保留了轮询及实际发包 5 s 的行为，改用独立命名空间与实验目录。
  容器把仓库挂在 `/workspace`，在私有 mount namespace 里补上 `xtask` 需要的
  `/workspace/probe` 映射，并直接调用已有的 debug `xtask`。
  此处 `xtask` 退出码属于整个旧脚本，子进程的退出码采集以对照实验为准。
  本次旧脚本中转 CSV 使用固定 `/tmp/perf-*` 路径，历史输入和复跑归档各有独立副本。
  交付的复现脚本给中转文件加上实验目录名作为前缀。

#### 12 区组发送方式对照

每个区组的四轮主对照覆盖两种发送方式 × 两版 probe。四种条件每四组轮换顺序，
并用种子 6229 随机化。每组再加两轮同拓扑、同计时的未绑核 UDP，成对交替版本顺序，
随机放在主对照前或后。单轮开始时重新装载 probe。测试期间串行发送，沿用原构建产物，
generation 0、flow observation 关闭、driver XDP。

两种方式共用同一 veth，发送端在单独网络命名空间，双向邻居项静态配置，veth 禁用 IPv6。
UDP 使用旧 `traffic_gen.rs` 的实验副本，唯一源码改动是源绑定从临时端口改为
`10.99.0.2:4000`。目的为 `10.99.0.1:9999`，预热使用同一地址的 9998 端口。
AF_PACKET 的 pcap 直接取自对端捕获的 UDP 帧。独立诊断 XDP 实测两种方式的 30,000 帧
均为 106 B（含 Ethernet 头，64 B UDP payload）。两端关闭 TX checksum、GRO/GSO/TSO，
保留内核报告的 RX checksum 和 UDP segmentation 设置，实验 socket 未启用 UDP GSO。
每端的 `ethtool -k` 输出、`rx-0` RPS 掩码（0）和 veth 参数均保留。

主对照发送进程固定在 CPU 0，接收器在 CPU 19，probe 用户态在 CPU 2–17。
按发送窗口差分的 per-CPU `STATS[0]`，主对照 48 轮的 XDP 调用全部发生在 CPU 0，
而未绑核的 24 轮各自用到 2–14 个 CPU。独立 syscall 审计中，10,000 包 UDP 使用
10,000 次 `sendto`（每 1 ms 集中发送 100 包），10,000 帧 replay 使用
312 次 32 帧与 1 次 16 帧的 `sendmmsg`。两种方式均以 100,000 帧/秒为目标。
主对照的实际发速为 UDP 100,016–100,017 包/秒，replay 100,003.16–100,004.37 帧/秒，
来自各发送器自身的用时统计。两种方式仍有不同的批量大小、突发间隔、内核发包路径和
skb 元数据。pcap 反复使用同一张捕获帧，UDP socket 由内核逐包构造头部。

每轮先发 10,000 预热帧并核对完成，再取起点。发完 500,000 帧立即取终点，
并在 1 s drain 后再取快照。72 轮的发送进程、预热进程、probe、UDP 接收进程都退出 0。
每轮正式实发、`Δrun_cnt`、正式端口 `Σcount`、per-CPU 包数增量均为 500,000，
预热端口 `Σcount` 均为 10,000。预热前与 drain 内的额外调用均为 0，
分片、`sample_failed`、`agg_overflow` 计数均为 0。UDP 应用实际读到的量为
350,722–500,000，统计依据是发送量、XDP 和聚合的三方对账。

| 区组 | UDP 固定 CPU，ns/帧 | 增幅 % | AF_PACKET，ns/帧 | 增幅 % | 增幅差，百分点 | UDP 未绑核，ns/帧 |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 115.81 → 115.41 | −0.34 | 128.77 → 139.58 | +8.40 | +8.74 | 117.59 → 113.93 |
| 2 | 114.25 → 129.77 | +13.58 | 128.58 → 135.27 | +5.21 | −8.38 | 114.11 → 117.09 |
| 3 | 109.80 → 113.24 | +3.13 | 126.43 → 131.87 | +4.30 | +1.17 | 105.91 → 116.25 |
| 4 | 116.49 → 114.50 | −1.71 | 126.69 → 133.82 | +5.63 | +7.34 | 117.15 → 123.41 |
| 5 | 116.09 → 115.10 | −0.85 | 126.10 → 127.47 | +1.08 | +1.93 | 110.75 → 115.77 |
| 6 | 119.65 → 125.21 | +4.64 | 133.90 → 130.54 | −2.51 | −7.15 | 119.08 → 123.44 |
| 7 | 114.22 → 123.97 | +8.53 | 127.74 → 133.02 | +4.13 | −4.40 | 108.77 → 116.18 |
| 8 | 106.00 → 124.78 | +17.72 | 120.99 → 140.52 | +16.14 | −1.58 | 109.62 → 115.18 |
| 9 | 116.04 → 114.32 | −1.48 | 127.24 → 135.97 | +6.86 | +8.34 | 113.56 → 121.84 |
| 10 | 114.81 → 116.22 | +1.23 | 131.94 → 137.73 | +4.39 | +3.16 | 107.82 → 116.36 |
| 11 | 113.62 → 116.67 | +2.68 | 128.08 → 134.91 | +5.33 | +2.65 | 116.55 → 119.56 |
| 12 | 116.81 → 128.80 | +10.26 | 131.51 → 135.45 | +3.00 | −7.27 | 110.57 → 126.99 |

以下先在每个区组内算版本差和相对增幅，再对 12 个区组取中位数。
CI 用区组为单位做 50,000 次有放回重采样，表中 IQR 是第 25–75 百分位。
置信区间描述这一台机器上的区组波动。

| 比较 | 中位数，ns/帧 | 95% CI，ns/帧 | 增幅中位数 | 增幅 IQR | 增幅 95% CI |
|---|---:|---:|---:|---:|---:|
| UDP 固定 CPU | +3.24 | −0.69…+10.87 | +2.91% | −0.47…+8.97% | −0.60…+9.40% |
| AF_PACKET 固定 CPU | +6.24 | +4.61…+7.93 | +4.80% | +3.85…+5.94% | +3.57…+6.25% |
| UDP 未绑核 | +5.91 | +3.68…+8.41 | +5.21% | +3.40…+7.45% | +3.14…+7.60% |
| AF_PACKET 减固定 CPU UDP | +2.18 | −6.26…+6.76 | +1.55 pp | −5.09…+4.21 pp | −5.78…+5.25 pp |

增幅差的分布无关中位数区间（精确覆盖率 96.14%）为 −7.15…+7.34 pp。
用历史算法先分别取各版本的中位数，UDP 为 115.31 → 116.44 ns/帧（+0.98%），
AF_PACKET 为 127.91 → 135.09 ns/帧（+5.61%），增幅差为 +4.63 pp。
区组 2 的固定 CPU UDP 当前版为该方式最慢一轮，区组 6 的 AF_PACKET 是该方式唯一一次
版本提速，区组 8 则是两种方式各自最大的版本增幅，且两种方式的基线都最低。
这些轮次的实发速率、三方计数、退出码及固定 CPU 检查均正常，全部保留。

#### 归因与旧入口

- **计时与背景报文。** 旧累计口径确实纳入 ARP 的机会，多一帧相对 500,000 包很小。
  对齐后用同一轮的 attach 至 drain 累计数重算，包含预热会让 UDP 的版本增幅按区组
  中位数改变 −0.07 pp，AF_PACKET 改变 +0.04 pp，增幅差改变 +0.04 pp
  （各组 −0.21…+1.81 pp）。计时窗口的差异在本次实验里没有产生历史量级的差值。
- **CPU 亲和性。** 固定亲和性消除了实测的跨 CPU 执行。区组内 UDP 版本增幅的
  固定减未绑核的中位数为 −2.24 pp（95% CI −6.66…+2.24）。
  历史 UDP 没有逐 CPU 证据，无法追溯每轮调度、频率或主机负载。
- **发包路径与采样波动。** 固定 CPU 后 AF_PACKET 的两版绝对耗时仍高于 UDP，
  回放的版本开销在 11/12 组为正。两种发送方式的版本增幅差跨过零。
  历史和本次原流程各自三轮的增幅差符号反转，无法从三轮中给历史差值指认一个主因。
  批量发送、内核 skb 路径和调度对版本差的各自影响尚未拆分。
  普通路径内的版本开销仍有 §8.4 的独立证据，其中前缀掩码解释一部分，
  分片缓存查询在普通包路径被跳过。
- **旧入口仍有独立用途。** `run_perf.sh` 能经 veth 走完整 UDP socket/IP 路径，
  绑定接收端、按目标速率扩大目的端口基数，结合退出时的 CSV 检查聚合和开放窗 flush，
  并记录 probe CPU、主机 CPU、UDP 接收误差和 SIGINT 退出时延。pcap 回放覆盖
  确定帧及分片路径。当前 `traffic send` 的 UDP socket 实发限制在回环。
  退役前需要用新入口覆盖隔离 veth 的 UDP 收发与可控源/目的端口基数、
  固定速率和总帧数、进程退出与半开窗口落盘、原有资源/收包统计，
  并具备逐轮真实退出码和发送、XDP、聚合对账。普通单端口和高基数负载都需要
  并跑交接，保留历史数据所需的字段映射。[功能补充 Issue #81](https://github.com/whsaohdoa/e-bpf/issues/81)

#### 复现与产物

在仓库根运行 `docker compose exec aya-dev bash`，以下命令在容器内执行。
使用现有的历史 release 产物，SHA-256 及实际调用命令随实验保存。
分析脚本可直接读取原始快照、发送日志和聚合 CSV，`data/raw-evidence.tar.gz`
同时归档了历史输入、原流程复跑、72 轮对照和 ARP 诊断。
实测时 `kernel.bpf_stats_enabled=1`，运行器会检查该设置。

```bash
cd /workspace
d=/workspace/target/e2e/e6c-udp-comparison
r=$(mktemp -d /tmp/e6c-udp-check.XXXXXX)
python3 "$d/original.py" "$r/original"
unshare -nm --propagation private bash -c \
  'mount -t sysfs sysfs /sys && exec python3 "$1/matched.py" "$2/matched"' bash "$d" "$r"
python3 "$d/analyze.py" /tmp/e6c-results/perf /tmp/e6c-results/traffic-perf \
  "$r/original" "$r/matched" "$r/data"
```

`data/original-rounds.csv` 含历史与复跑的逐轮计数，`data/matched-rounds.csv`
含 72 轮的 `Δrun_time_ns`、`Δrun_cnt`、退出码与 CPU 分布。
`data/matched-blocks.csv` 和 `data/summary.json` 含区组差值、离散度和置信区间。
实验脚本、CSV 与日志均位于忽略目录。

只重算本次留存数据时，可在容器内解包并运行同一分析脚本。

```bash
d=/workspace/target/e2e/e6c-udp-comparison
r=$(mktemp -d /tmp/e6c-udp-audit.XXXXXX)
tar -xzf "$d/data/raw-evidence.tar.gz" -C "$r"
python3 "$d/analyze.py" "$r/e6c-results/perf" "$r/e6c-results/traffic-perf" \
  "$r/e6c-udp-original-20261230" "$r/e6c-udp-matched-20261230" "$r/data"
```

## 9. E6-c 控制中心发布与混合版本验收

2026-12-31（上海），基线为远端 main `690b2a8`，旧 Agent 从 `e29c42b` 构建。
新版控制面、新旧 Agent 通过隔离的 k3d 集群 `cc-e6c` 连接 PostgreSQL 17.11。
两代 Agent 依次使用同一 mTLS 身份 `agent-m1`。发帧从 Pod 内 `veth1b` 进入真实 XDP，
每组发 20 个 IPv4 TCP/80 帧和 20 个 UDP 非首片。发帧集合只包含这两个夹具。

### 9.1 链路和数据库对账

| 场景 | desired / applied / ACK / 分片能力 | 内核配置与报告 |
| --- | --- | --- |
| 旧 Agent 收到显式 PASS、TTL 75 ms | `1 / 1 / applied / false` | 20 个非首片 PASS，索引 0。20 个 TCP/80 命中索引 1 的 `chain-legacy`，PASS |
| 新 Agent 省略分片字段 | `2 / 2 / applied / true` | CONFIG 回读为 DROP、2000 ms。20 个非首片 DROP，索引 0。20 个 TCP/80 命中 `chain-pass`，PASS |
| 新 Agent 显式 PASS、TTL 75 ms | `3 / 3 / applied / true` | CONFIG 回读为 PASS、75 ms。20 个非首片 PASS，索引 0。20 个 TCP/80 命中 `chain-block`，BLOCK |
| 直接下发非法策略 2 | `4 / 3 / rejected / true` | ACK 为 `config.invalid_document`。下一组 20 个非首片仍 PASS，20 个 TCP/80 仍命中 `chain-block` 并 BLOCK，窗口仍为版本 3 |
| 重新发布版本 3 的有效文档 | `5 / 5 / applied / true` | 同一有效内容发布为更高版本，Agent 确认版本 5 |

四个观测窗口 `1099511644411`、`1099511644423`、`1099511644436`、`1099511644445`
共 160 帧。数据库的非首片行均为 `rule_index=0, reason=0`，按版本依次报告 PASS、DROP、PASS、PASS。
数据库中的 TCP/80 行均为 `rule_index=1, reason=1`。查询 API 的窗口头、历史规则 ID、索引、判决与包数
逐窗和 PostgreSQL 一致。版本 3 生效后再次读到版本 2 的原窗口及规则 ID `chain-pass`。

发布显式零 TTL 返回 HTTP 400 / `config.invalid_document`，没有推进目标版本或增加发布审计。
数据库五份文档的 ACK 摘要均与存储摘要一致，四个正常发布版本各有发布审计。
版本 4 由验收脚本直接注入一次性数据库，验证 Agent 的独立校验。

### 9.2 命令与退出码

Maven 在 `maven:3.9-eclipse-temurin-21` 内运行，工作目录为挂载的 `control-center/app`，
设置 `CC_IT_PG=1`、`CC_ROLE=control`、`CC_DB_SCHEMA=control`、`CC_TLS_DIR=/etc/cc/tls`，
通过独立 Compose 网络的 `jdbc:postgresql://cc-pg:5432/control` 接入真库。
链路使用仓库的 PostgreSQL、控制面和 Agent Pod 清单，替换为本次构建的镜像标签。

| 命令 | 退出码 | 实测 |
| --- | ---: | --- |
| `mvn -B -ntp -Dtest=ConfigDocumentValidatorTest,ConfigPublisherTest,AgentControlHappyPathTest test` | 0 | 29 通过，零跳过 |
| `mvn -B -ntp '-Dtest=*Test,TrafficQueryIT' package` | 0 | 155 通过，含 23 项 `TrafficQueryIT`，零跳过 |
| `bash control-center/scripts/chain-config-check.sh --legacy` | 0 | 旧 Agent ACK 和 PostgreSQL 窗口对账通过 |
| `kubectl -n cc-agents set image pod/probe-agent agent=probe-agent:e6c-new` | 0 | 切换同一 Pod 的 Agent 镜像 |
| `bash control-center/scripts/chain-config-check.sh` | 0 | 默认 DROP、显式 PASS、拒绝、归因及回滚对账通过 |
| `CC_K3D_CLUSTER=cc-e6c bash control-center/scripts/chain-check.sh --count 20 --timeout 60` | 0 | 通用链路 `report_window=17 report=439 report_sample=39 truncated=PASS query=ok`，查询快照包数 API / SQL 均为 1332 |
| `cargo build --locked -p agent --bin probe-agent` | 0 / 0 | 旧、新 Agent 分别使用各自的目标目录 |
| `cargo xtask test --layer agent` | 0 | 217 通过 |
| `cargo xtask test --layer all`、`cargo test --doc --workspace` | 0 / 0 | Rust 分层测试与文档测试通过 |
| `cargo xtask e2e --case E-11` | 0 | 直接检查内核返回值，DROP、PASS、无端口规则 BLOCK 分别为 1、2、1 |
| `cargo +nightly fmt --all -- --check`、`cargo clippy --workspace --exclude probe-ebpf --all-targets -- -D warnings` | 0 / 0 | 通过 |
| `for f in control-center/scripts/*.sh; do bash -n "$f" \|\| exit; done` | 0 | 全部脚本语法通过 |
| `shellcheck --external-sources --format=gcc chain-config-check.sh` | 0 | 使用 `koalaman/shellcheck:stable` 容器 |
| `docker compose -f control-center/compose.yaml config -q`、`kubectl kustomize control-center/deploy/k3d/k8s` | 0 / 0 | Compose 和 kustomize 静态校验 |
| `cmp agent/proto/control.proto control-center/app/src/main/proto/control.proto`、`git diff --check` | 0 / 0 | 两份 proto 一致，补丁空白检查通过 |

`FAILED` 由 `TrafficQueryIT` 在真实 PostgreSQL 中验证目标版本回执、错误码和前一已应用版本。
混合版本链路使用 IPv4 veth，未在该链路注入真实内核 map 写入或回读故障。
