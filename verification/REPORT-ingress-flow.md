# TCP/UDP ingress 流观测验收

2026-12-30，在同一台 i7-13700H 主机的 `aya-dev` 特权容器内运行。内核为
`6.6.87.2-microsoft-standard-WSL2`，20 个可用逻辑 CPU，使用 veth 单接口 XDP ingress。
基线是 `8db4a67` 的规则发布加固及当前工作树中已验收的 L4 元数据改动。

## 功能与门禁

- `fmt`、workspace Clippy（`-D warnings`）、L0/L1/L2/agent、workspace 文档测试和 `cargo xtask bpf` 通过。
- `cargo xtask e2e` 通过。标准对象 9/9，`small-maps` 1/1。E-12 另行串行运行，两个 CPU 各有同流
  重复观测，首轮同流 128 包对应一次 FIRST 和 127 次 REPEAT。IPv4 UDP、IPv6 TCP 均验证了 TTL 后
  首次重见和随后重复。测试把现有槽的时间后移至过期，在真实 XDP 路径上发送报文触发更新。
- E-12 共 73,871 包，聚合全数对上。FIRST 73,731，REPEAT 132，EXPIRED 2，UNKNOWN 4，BLOCK 2，
  UPDATE_FAILED 0。压力后驻留 65,536 个槽，最终累计回收 8,195 个。验证了回收后重见、跨窗口、
  规则 1→2→3 切换，以及 BLOCK 无法创建新流或刷新已有流。不可判定样本包含端口可读但头部不完整的
  TCP、截断 L4、首片和非首片。样本 7 列、聚合 16 列，聚合溢出、配置异常和迟到均为 0。
- `cargo xtask e2e --legacy` 的脚本入口硬编码 `/workspace/probe`。本容器将仓库挂在 `/workspace`，
  在临时 mount namespace 中为已构建的 `xtask` 提供预期路径后，历史脚本以 `MODE=new` 跑通。
  发送 300,000，XDP 和聚合均为 300,000，历史 UDP 接收器实际收到 298,058。下节的开关对照
  使用独立的逐轮 UDP 收包断言。

## 同环境 A/B 对照

用 `PROBE_FLOW_PERF=1 cargo xtask e2e --case E-12 --jobs 1`。每种组合串行测三轮，交替开关顺序。
同一个嵌入对象、同一 veth、同一 CPU 亲和性，AF_PACKET 每轮总共发 240,000 帧，两个 UDP
目的端口各 120,000 帧。规则开启时，前 19 条规则均不命中，第 20 条拦截其中一个端口。
发送与本地 UDP socket 批量排空都在计时线程内。XDP CPU 来自内核 `run_time_ns` 与 `run_cnt` 差值，
线程 CPU 使用 `CLOCK_THREAD_CPUTIME_ID`，含发送与接收驱动开销。下表为三轮中位数。

| 规则 | 流追踪 | 经过 XDP 的包/秒 | XDP CPU ns/包 | 发包与收包线程 CPU ns/包 | `FLOWS` memlock B | 程序引用 map memlock B |
|---|---|---:|---:|---:|---:|---:|
| 关闭 | 关闭 | 633,914 | 100.7 | 1,576.8 | 584 | 100,949,832 |
| 关闭 | 开启 | 622,378 | 129.0 | 1,605.9 | 3,277,184 | 104,226,432 |
| 20 条 | 关闭 | 807,760 | 156.9 | 1,237.6 | 584 | 100,949,832 |
| 20 条 | 开启 | 792,067 | 169.6 | 1,261.9 | 3,277,184 | 104,226,432 |

每轮实际收到的两个端口数据报，规则关闭为 120,000/120,000，规则开启为 120,000/0。
聚合 PASS/BLOCK 分别为 240,000/0 和 120,000/120,000，规则命中 ID 为 20。
每组开关数据严格一致。规则场景因为一半报文在 XDP 被拦截，veth 后续栈和接收器承担的工作较少。
这组数据测量已有流命中，容量压力单独通过 E-12 的 73,728 个新元组验证。原始逐轮数据在
`target/e2e/e12/flow-perf.tsv`，加载后指令转储同目录 `flow-off.bpf` 和 `flow-on.bpf`。

关闭时 `bpftool prog dump xlated` 中没有 `track` 调用。开启时 `track` 帧 120 B，其调用链按
验证器的 32 B 粒度计算占 352 B。两组共同的最长链是入口 216 B → 解析 152 B → `memset` 0 B，
按相同算法为 416 B，低于 512 B。数值为从加载后指令的栈偏移和调用图计算出的上界。
[Linux 6.6 验证器算法](https://github.com/torvalds/linux/blob/v6.6/kernel/bpf/verifier.c#L5282-L5325)

握手确认与双向 UDP 仍需回程可见性的单独用例。本轮未测物理网卡，也未注入流桶 lookup 失败。
状态含义、回收依据及 `state_mask` 待定策略见[流观测契约](../docs/design/E7-ingress-flow-observation.md)。
