# 造流器（Traffic Generator）设计草案：调试、压测、pcap 回放与只读观测台

- 状态：草案 v0.3（2026-12-13；Q1–Q5/Q7 已拍板，实现计划见 [E11-implementation-plan.md](E11-implementation-plan.md)）
- 日期：2026-12-13（v0.1/v0.2 同日）
- 编号：`E11`（2026-12-13 拍板）；**排期不定**，由 Planning/PO 后续排（见 §14）
- 影响面：新增 crate `probe/traffic/`；复用 `probe/testkit/`、`probe/verification/traffic_gen.rs`；
  控制面（`control-center/`）**不改**；需新增 ADR-0018（见 §2）
- 评审对象：本文 + 一份场景文件样例 + 一张页面草图 + §10 的 L0 用例清单
- 实施结果与验收证据见 [REPORT-e11](../../verification/REPORT-e11.md)；本文保持设计口径，不回填状态

变更记录：

| 版本 | 变更 |
|---|---|
| v0.1（2026-12-13） | 初稿：现状、决策 D1–D12、场景模型、对账、观测台、里程碑、风险 |
| v0.2（2026-12-13） | 纳入 Q1（独立 crate）/Q3（不为 demo 缩范围）/Q4（仅本机 + SSH 转发）/Q7（raw 不默认）；补 §3.0 决策记录、§5.2 场景字段契约、§7.1 pcap 格式矩阵、§8.1 列映射、§9.2 状态/SSE 契约、§10 用例初稿；pcapng 降级为 M3 可选扩展 |
| v0.3（2026-12-13） | 编号定为 `E11`、排期不定；Q5（门禁换源）拍板"先不做"；新增 Q9（依赖面：`libc` 必需、`clap`/`toml` 待定）；§14 剩余问题收敛为 Q6/Q8/Q9；补实现计划入口（§15） |

## 0. 摘要

把现有"一次性发包"升级为**有状态、可编排、可对账**的开发期造流器，并配一个只读的本地观测台：

- 速率：从已验证的 100k pps 单线程 UDP 路径出发，横向扩到**几十万 pps**（目标 200k pps / 60 s，真机 NIC 实测为准，不预先承诺数字）；
- 参数化：场景文件驱动 5-tuple / 端口段 / 负载形态 / 分布 / 权重，取代写死 5-tuple 的 fixture；
- 回放：读 classic pcap（自实现解析，**不引入 tcpreplay**，见 §2），支持原时序与目标速率两种模式；
- 观测：`127.0.0.1` 上的单页只读观测台，给"别人看"演示用；远程观看**只允许 SSH 端口转发**（Q4）。

一句话边界：**它是开发期工具，不是产品面，不进 agent/生产镜像，不进控制面写面，不替 L3 门禁定性。**

## 1. 背景：现有造流能力与缺口

仓库里已有三代"造流"件，职责不同，不能简单合并也不能直接重写：

| 件 | 位置 | 现状 | 缺口（相对本次需求） |
|---|---|---|---|
| 确定性 fixture 矩阵 | `probe/probe/tests/fixtures/frames/index.tsv`（16 个 `*.bin`，8 列：file/family/src/dst/sport/dport/proto/accept） | E-03 的"同一份帧、同一份期望"（9 收 7 拒）；`FrameTable::load`（`testkit/src/frames.rs:51`）供发送器与断言共用 | 5-tuple 写死、帧数固定，无法参数化、无法上量 |
| `cargo xtask send` | `xtask/src/main.rs:474-534`，`--iface/--frames/--count/--only` | L3 `chain-check.sh` 的固定发包步骤（ADR-0014 决策 D3） | 一次性、无速率控制、无对账、无回放 |
| `traffic_gen` | `probe/verification/traffic_gen.rs`（std-only，`run_perf.sh:154` 用 `rustc -O` 现编） | A9 性能对比包源：UDP send/recv、`--pps`（默认 100000）、`--secs`、`--payload`、`--dports`；1 ms 绝对 deadline 节奏（`traffic_gen.rs:22-26`） | 仅 UDP、单线程、单目的地；无 L2/任意帧、无场景、无回放、无验证、无界面 |

两个已被证伪的方向（不要再走）：

- 给**一次性** `xtask send` 加 web 界面：没有状态可交互，投入产出不成立；
- 把观测台做进 `control-center` 的 web：那是产品面的只读骨架（`App.jsx:19-37`，后端只有两个 GET），
  且绑定 21 端口/鉴权/审计/Nginx 边界；为一个开发期工具扩大产品面和控制面写面，收益为负。
  （`probe/docs/STATUS.md:25` 的"缺 Web 流量页 S2-7"是**产品面**缺口，不是本工具的理由。）

### 1.1 本次需求（四点需求逐条转成可判定约束）

| 编号 | 需求原话（归纳） | 转成设计约束 |
|---|---|---|
| R1 | 几十万 pps 的压测 | 单进程可持续 ≥200k pps（UDP 100 B 帧基准），速率可设定、可观测、可对账；给出实测上限而非口号 |
| R2 | 参数化生成 5-tuple / 端口 / 负载 | 场景文件覆盖 L2/L3/L4 字段、地址/端口段、分布、权重、payload 大小与内容、VLAN/QinQ、IPv4/IPv6 |
| R3 | 要 pcap 回放 | 读 classic pcap；原时序（可加速/减速）与目标 pps 两种模式；loop；不支持的 linktype/格式明确报错 |
| R4 | 有别人要看 | 本地只读观测台：实时速率、分 profile 计数、对账结果；**仅本机，远程走 SSH 转发** |
| R5 | （隐含）仍是调试工具 | 每条流量有可断言标签；失败/停止可解释；退出码可被脚本消费 |

### 1.2 非目标

- N1 不做通用流量平台：不做集群编排、多机协同、分布式发包（TRex 一类工具的范围，见 §12）。
- N2 不做协议仿真/状态机（TCP 握手、TLS 等）；只构造静态帧与无状态流。
- N3 不做"精确回放"承诺：内核调度决定抖动，工具只报告实际值。
- N4 不替换 L3 门禁的确定性包源，不改 E-03 的"同一份帧、同一份期望"（见 §2）。
- N5 观测台不做远程服务：只监听 `127.0.0.1`（Q4 拍板，§9.3）。
- N6 不引入外部**运行时**依赖（node/npm/libpcap/tcpreplay）；构建依赖限于 workspace 已锁版本（`libc` 必需，`clap`/`toml` 见 §14 Q9）。
- N7 不做控制面 DB 写入：对账只读 CSV 或查询 API，不碰 `control.*` 表。

## 2. 与既有决策的关系

ADR-0014 已接受的三条相关决策：

1. **D3 造流器**：`chain-check.sh` 用 `cargo xtask send` + 固定 fixture 保证确定性（`docs/adr/0014-datapath-and-traffic.md:30-32`）；
2. **明确否决 tcpreplay**：理由是"引入外部依赖与时间不确定性，且与 E-03 语义脱节"（同文 `:53-54`）；
3. **断言口径**只覆盖"样本入库 + 引用完整性 + 幂等"。

本设计与之一致、不冲突，只需把边界写明白：

- **L3 门禁不动**：`chain-check.sh` 继续用 `xtask send` + fixture；本工具流量不进门禁断言路径。
  门禁若将来想换包源，是**另一个决策**，需单独立项（§14 已拍板 Q5：本阶段先不做）。
- **pcap 回放自实现**：读文件与调度都在进程内（std-only，§7），不引入 tcpreplay，故不违反原否决的**理由**，
  只提供"回放"这个新能力。本设计**不改写** ADR-0014，而新增 ADR-0018 记录"开发期造流工具的边界与形态"：
  工具归属、特权面、观测台安全边界、与门禁的隔离。
- **不扩大控制面写面**：观测台只读，不监听非回环地址（Q4），不接控制面鉴权体系。

## 3. 设计决策

### 3.0 已拍板项（2026-12-13，第一轮评审）

| 编号 | 问题 | 结论 | 对设计的影响 |
|---|---|---|---|
| Q1 | 工具归属 | **独立 crate** `probe/traffic/`（lib + `traffic` bin，`publish = false`；依赖面极小：`libc` 必需，`clap`/`toml` 见 Q9） | D1 定稿；`xtask`/`testkit` 不承载 web/线程/特权逻辑 |
| Q2 | 编号与排期 | **编号 `E11`**；**排期不定**（只定编号，不定日期；实施顺序见实现计划） | 文档/ADR/backlog 统一用 E11；不承诺日历 |
| Q3 | 工期与范围 | **不在 2026-12-18 demo 前交付**；按完整范围推进，质量优先；不为 demo 裁剪验收范围 | §11 改为完整里程碑；demo 用现有链路或录屏，工具完成后专场演示 |
| Q4 | 观看方式 | **仅本机回环**；远程只允许 SSH 端口转发；**不提供**局域网/公网监听开关 | §9.3 删除"`--listen 0.0.0.0` + `--allow-remote`"逃生口；页面只绑 `127.0.0.1` |
| Q5 | 门禁是否换源 | **先不做**：`chain-check.sh` 继续用 `xtask send` + fixture 包源；本工具不接门禁 | D12 定稿；将来若换源需新 ADR 与门禁重验 |
| Q7 | `raw` 是否默认 | **不默认**：默认 `udp` 路径，`raw` 需显式开启 | D3/D4 定稿；特权门槛显式化，普通无特权运行仍可用 |

剩余问题见 §14：Q6（pcapng，可选）、Q8（是否复用 `testkit::csv`）、Q9（`clap`/`toml` 依赖面，实现期定）。
实现计划：[E11-implementation-plan.md](E11-implementation-plan.md)。

### D1 形状：独立 dev crate，std 优先、依赖面极小

一句话：新增 `probe/traffic/`（`Cargo.toml` 标 `publish = false`，lib + 一个 `traffic` bin），
核心逻辑（调度、帧构造/解析、对账、pcap 读取）不依赖第三方库；`libc` 必需（`AF_PACKET`、`CLOCK_MONOTONIC` 常量），
`clap`/`toml` 是否引入见 §14 Q9。子命令 `send / replay / verify / watch`。

理由：核心零依赖便于单测与移植，也延续 `xtask`/`traffic_gen` 的风格；但本 crate 由 cargo 构建，
不必再背 "`rustc` 一条命令现编" 的约束（那是 `run_perf.sh` 对 `traffic_gen` 的要求，本工具不复用该路径）。
`cargo xtask` 不宜再长成多形态工具；独立 crate 让 `testkit`（测试工具）与 `traffic`（开发工具）职责不混。已拍板 Q1。
代价：workspace 多一个成员（不进 `default-members`）、CI 多一个 target；库部分要被 e2e/xtask 复用时加 path 依赖（后续可选项）。
检查点：`cargo xtask test --layer l0` 变绿（含新 crate）；`traffic --help` 不依赖网络与容器。

被否方案：并入 `testkit`（web/线程/特权逻辑污染测试库）；并入 `xtask`（门禁入口最该保持小且稳）；
写成 `verification/*.rs` 脚本（无法单元测试/复用/演进，`traffic_gen` 已是这条路的尽头）。

### D2 引擎基线：吸收 `traffic_gen`，不重写

一句话：调度器沿用 1 ms 绝对 deadline tick（每 tick 补齐应发数、余数结转、按实际值报 pps），
recv 排空逻辑保留（避免 ICMP port-unreachable 污染发送端）。

理由：100k pps 的节奏与"报实测不报目标"的纪律已被 A9 验证；重写只会引入新的抖动。
代价：单线程节奏在几十万 pps 时需批量（每 tick 内置 `batch`，不再一包一次 `sendto`）。
检查点：`--pps 100000 --secs 5` 的 `pps=` 与目标偏差 ≤2%，量级与 `verification/perf/RESULTS-A9.md` 一致。

### D3 双发送路径：udp（内核栈）与 raw（AF_PACKET），默认 udp

一句话：`udp` 路径用内核 UDP 栈构造报文（快、易上量）；`raw` 路径直接写以太网帧（L2/VLAN/QinQ、IPv6、
畸形/负向帧）。**默认 `udp`；`raw` 显式 `--raw` 开启**（Q7）。

理由：两个需求本质不同——"上量"要省每包开销并复用已验证路径；"任意帧"必须能自己拼 L2。
合并成一条路径会牺牲其中一个目标的性能或表达力。
代价：两条路径各自需要参数铺开与对账适配（`raw` 需对帧预测 AggKey，`udp` 由参数得知）。
**`udp` 路径的固有限制（写明，不静默）**：源地址变化需要 `IP_FREEBIND`（特权）或源地址已配置在本机；
源端口变化需要 socket 池（每源端口一个 socket，池大小受限），否则内核随机选临时端口。
`raw` 路径无此限制，且可完全控制 L2。
检查点：同一语义场景在两条路径下，帧数一致时对账结果一致。

`raw` 的进一步优化（M2 再做，不进 v0 决策）：先 `sendmmsg` 批量；仍不达标再上 `PACKET_TX_RING`。

### D4 上量：多线程 + 线程内批量 + 独立 5-tuple 空间

一句话：`--threads N`，每线程独立 socket、独立 pacing、独立（默认可配置重叠的）5-tuple 段；线程内按 tick 批量发；
统计按线程原子汇总后统一报。

理由：单 UDP socket 每包 `sendto` 在 10 µs 量级，单线程 100k pps 已接近其节奏上限；几十万 pps 必须横向扩。
代价：核数与 veth/NIC 队列是硬顶（§6.3）；默认**按线程划分 src 端口段**避免同 key 竞争，需要"同 key 多线程"时显式开启
（此时对账按 key 汇总，不按线程）。
检查点：`--threads 4` 的聚合 pps ≥ 单线程的 3 倍（饱和前线性），且 `Σcount` 与 `sent` 一致。

### D5 场景文件（TOML）驱动

一句话：一个场景 = 若干 profile（带 weight），profile 内声明 L2/L3/L4/payload/分布/可选静态 fixture 引用；
`seed` 决定随机序列，同场景 + 同 seed 逐包可复现。

理由：R2 的"参数化"必须在文件里表达，才能评审、复用、进 CI、进演示；CLI 只做覆盖（`--profile/--rate/--threads/--raw`）。
代价：TOML 校验错误信息要写清楚（错误即文档）；与 fixture 的互操作要定义（`fixtures = [...]` 时忽略参数化字段）。
检查点：同场景 + seed 两次运行，逐 profile 发出的 5-tuple 序列逐包一致（工具自报 hash 相等）。

### D6 profile 必须落在 AggKey 可区分的槽位上

一句话：标签只能用聚合键能区分的字段——`src_prefix`（按 `--src-prefix-v4/v6` 掩码后）、`dst_addr`、`dst_port`、
`protocol`、`direction`、`action`、`rule_id`、`window_id`；**`src_port` 不在键里**（`probe-common/src/lib.rs` 的 AggKey 无 src_port）。

理由：否则"参数化"生成得再花，CSV 里也分不开，对账和演示都是空话。
代价/约束：每个 profile 需要占一个可区分槽位（推荐 `dst_port` 段或 `dst_addr` 段；src 差异要用不同前缀段，
且掩码要覆盖到差异位）；装载时做**标签冲突检查**并拒绝自相矛盾的场景。
检查点：`traffic verify` 能把每个 profile 的期望计数映射到 CSV 的 `(window_start_ms, src_prefix, dst_addr, dst_port, protocol)`；
冲突场景在装载期报错而非运行期错乱。

### D7 pcap 回放：classic pcap 自实现，时间语义显式化

一句话：只读 classic pcap（4 种 magic 组合，见 §7.1），linktype `EN10MB`；两种节奏：`--speed`（原间隔 ÷ speed）
与 `--rate`（目标 pps 覆盖）；`--loop` 循环；流式读取 + 帧池复用。pcapng **不做硬性要求**（可选扩展，§7.1）。

理由：R3 是硬需求；pcap 读取是简单格式解析，自实现即可做到零依赖 + 可确定性调度（满足 N6 与 ADR 否决的理由）。
代价：pcapng 留作可选；多 linktype/名字解析不做；截断帧（snaplen）按原样发送并标注；"原时序"精度受 tick 粒度限制，只报实测偏差。
检查点：回放已知 pcap，`sent` 与文件中"可发送记录数"一致（跳过非 IP 帧也计数并报告原因）。

### D8 对账是第一等功能

一句话：`traffic verify` 读 CSV（默认）或控制面查询 API（可选），把"工具计划发出的计数"与"内核聚合计数"对齐；
输出缺失/多出/差值，非零差异返回非零退出码（契约见 §8）。

理由：没有对账，造流器只是"看起来在发包"；对账把它变成 E-03/E-08 这类断言的可扩展包源。
代价：窗口边界 ±1 竞态（发送时间 vs 内核算窗口），默认给容差，`--strict` 时发送对齐到窗口中部；
规则启用时 `rule_id/action` 属内核判断，默认只断言 `count` 与 5 元组部分。
检查点：参数错/文件缺/不一致的退出码可区分；失败能定位到 profile 与 AggKey。

### D9 观测：NDJSON 状态流 + 本地控制通道

一句话：运行期每秒向 stdout 打一行 JSON 状态（§9.2），控制通道（暂停/恢复/改速率/停止）走进程内命令队列；
CLI、可选 TUI、观测台共用同一份状态。

理由：状态流是机器可读的唯一来源，页面只是渲染器；避免"页面自算一套数"。
代价：JSON 序列化手写（std-only），字段名要稳定；不追求 Prometheus 兼容（N6）。
检查点：CLI 与观测台显示同名字段同值（页面不重算）。

### D10 观测台：本地单页、只读、内置资源

一句话：`traffic watch` 起单页应用（HTML/CSS/JS 内嵌在二进制里，无 CDN/构建/node），SSE 推送状态；
页面四块：总览、分 profile、对账结果、场景/回放摘要；查看者 token 只读。

理由：R4 的核心是"别人能看"，不是"别人能操作"；只读把权限面降到最低。演示时 `--open` 拉起默认浏览器。
代价：自己维护小 HTTP 服务（HTTP/1.1 + SSE + 静态三件套），代码量与安全面要守（§9.3）。
检查点：页面只依赖本进程一个端口；无网络环境可用；无效 token 401。

### D11 特权与安全边界

一句话：`raw` 路径与 `--src` 任意源地址需要发送侧特权（容器里 `CAP_NET_RAW`，必要时 `CAP_NET_ADMIN`）；
默认 `udp` 路径在源地址为本机既有地址时无需特权；观测台可独立运行（只读状态，不带特权）。

理由：本地 web 不是安全边界（CSRF/DNS rebinding 可打本地端口），带 `CAP_NET_RAW` 的进程被页面劫持代价太高。
代价：演示"边发边看"要么同进程（页面对发送进程只有只读端点），要么两进程（sender 写状态/UNIX socket，watch 只读）。
检查点：`traffic watch` 在无特权用户下可启动并渲染已有运行状态；控制端点对 viewer token 返回 403。

### D12 与 e2e/CI 的关系

一句话：`xtask send` 保留不动；`traffic` 库被 e2e 复用是**后续可选项**，本设计只承诺 CLI 层可用；
L0 单测进 CI 门禁，L1/L3 级（veth + 特权）沿用现分层，不新增阻断门禁。

理由：门禁稳定性优先；避免"工具先行、门禁重构"的连锁。
检查点：PR 不新增 CI 阻断项；L0 用例可在无特权环境全绿。

## 4. 架构

```
              scenario.toml / pcap / fixture .bin
                        │ 装载 + 校验 + 标签冲突检查
              ┌─────────▼──────────┐
              │ scenario + 帧构建器 │  帧池（每线程预分配）
              └──────┬─────────────┘
     ┌───────────────┼──────────────────────────┐
     │ per-thread 调度器（1 ms 绝对 tick，批量、余数结转） │
     └──────┬──────────────────────┬────────────┘
            ▼                      ▼
     ┌─────────────┐        ┌───────────────┐
     │ udp sender  │        │ raw AF_PACKET │  (sendmmsg / TX ring)
     │ (内核 UDP，默认)│     │ (L2/任意帧，--raw)│
     └──────┬──────┘        └───────┬───────┘
            └──────────┬────────────┘
                       ▼
              veth/NIC ──► XDP probe ──► CSV / 控制面上报
                       │
              ┌────────▼────────┐      ┌──────────────────┐
              │ stats / verify  │◄─────│ CSV 或 查询 API   │
              └────────┬────────┘      └──────────────────┘
                       ▼
            NDJSON 状态流 + SSE ──► 本地只读观测台（单页）
```

模块（建议按此分文件，评审时可调）：

| 模块 | 职责 | 可单测 |
|---|---|---|
| `scenario` | 解析/校验 TOML，权重与分布，seed，标签冲突检查 | 是 |
| `frame` | 由 profile 构造 L2/L3/L4 帧 + 校验和 + payload 模式；`raw`/`udp` 共用字段模型 | 是（golden bytes） |
| `pcap` | classic pcap 读、记录迭代、时间基准与速率覆盖、可选 pcapng 子集 | 是（字节向量） |
| `schedule` | tick 推进、批大小、余数、速率上限、暂停/恢复 | 是（注入时钟） |
| `send` | `udp`/`raw` 两后端，统一 `Sender` trait（`send_batch(&[Frame])`） | 后端可 mock |
| `stats` | 计数、每秒窗口、NDJSON | 是 |
| `verify` | 从帧/场景预测 AggKey 与计数，读 CSV/API，比对、容差、退出码 | 是（夹具 CSV） |
| `control` | 命令队列（暂停/恢复/改速率/停止），CLI/watch 共用 | 是 |
| `web` | 内嵌单页、SSE、token/Origin 校验 | 仅接口级（不起真端口） |
| `main` | CLI 参数、子命令、退出码 | — |

依赖方向：`main → {scenario, send, verify, web}`；`send → {frame, schedule}`；`verify → {frame, scenario, pcap}`。
`traffic` 不依赖 `testkit` 的核心逻辑；CSV 读取可复用 `testkit/src/csv.rs:14-84`（dev 依赖，见 §15），
fixture 路径由 `testkit/src/lib.rs:26` 的 `frames_dir` 给出，避免两套路径约定。

线程模型：1 个主线程（装载、控制、统计、web）+ N 个发送线程；统计用原子计数，web 每 1 s 采样一次；
发送线程只累加原子，不取锁。

错误与背压：场景/参数错误在装载期失败并退出（不启动线程）；发送错误按类型计数（`send_err`/`would_block`）；
预览/演示模式可选择"错误即停"（`--fail-fast`，默认开）或"继续并累计"（压测常用，`--no-fail-fast`）。

## 5. 场景模型

### 5.1 schema 草案（评审用）

```toml
seed = 42
rate_pps = 200000
threads = 4

[[profile]]
name = "web-tcp"           # 对账标签，必须唯一
weight = 60                # 按包数权重
l2 = { src = "02:00:00:00:00:02", dst = "02:00:00:00:00:01", vlan = 0 }
l3 = { family = 4, src = "10.10.1.0/24", dst = "10.10.2.10" }
l4 = { proto = "tcp", sport = "40000-40100", dport = "8080-8089" }
payload = { size = 100, kind = "seq" }    # seq | random | fixed | zeros
dist = { src = "roundrobin", sport = "roundrobin", dport = "uniform" }

[[profile]]
name = "udp-bulk"
weight = 40
l3 = { family = 4, src = "10.10.3.0/24", dst = "10.10.4.10" }
l4 = { proto = "udp", sport = "50000-50010", dport = "9000-9009" }
payload = { size = 512, kind = "random" }
```

### 5.2 字段契约（装载期全量校验）

| 字段 | 类型 | 默认 | 语义与校验 |
|---|---|---|---|
| `seed` | u64 | 必填 | 随机序列种子；同 seed 序列逐包可复现 |
| `rate_pps` | u64 | 必填 | 全局目标包速率；≤0/超上限报错 |
| `threads` | u16 | 1 | 发送线程数；> CPU 数给出警告 |
| `profile.name` | string | 必填 | 对账标签，全场景唯一（冲突即错） |
| `profile.weight` | u32 | 1 | 相对权重（包数份额），0 报错 |
| `l2.src` / `l2.dst` | MAC | 由场景默认 | 非法 MAC 报错；只有 `raw` 路径生效（`udp` 路径忽略并警告） |
| `l2.vlan` | u16 | 0 | 0 = 无 VLAN；非 0 生成 802.1Q；`udp` 路径不支持（报错而非静默忽略） |
| `l3.family` | 4/6 | 必填 | 4 或 6；与地址族一致校验 |
| `l3.src` | CIDR 或范围 | 必填 | 地址集合；掩码由 probe 的 `--src-prefix-v4/v6` 决定聚合粒度（§5.3） |
| `l3.dst` | 地址/CIDR | 必填 | 目标集合；单播/组播不校验（probe 只按字段聚合） |
| `l4.proto` | tcp/udp/icmp | 必填 | 决定端口语义；ICMP 端口写 0 |
| `l4.sport` / `l4.dport` | 端口或范围 | 必填（TCP/UDP） | `lo-hi` 或单值；越界报错 |
| `payload.size` | u16 | 64 | 负载字节数；含 L4 头时总帧长上限校验（MTU 提示） |
| `payload.kind` | enum | fixed | `seq`（首 4 字节全局序号）/`random`/`fixed`/`zeros` |
| `dist.*` | enum | roundrobin | `roundrobin`/`uniform`/`zipf`；zipf 参数缺省固定（实现期定） |
| `fixtures` | string[] | 空 | 回退到静态帧（负向帧只能这样来）；与参数化字段互斥 |

### 5.3 分布、确定性、标签落位

1. `weight` 决定包数份额；`rate_pps` 为全局目标，按线程均分（可配置）。
2. 随机一律由 `seed` 派生；`roundrobin` 下无需随机。同一 seed 的"profile → 5-tuple 序列"逐包一致（D5 检查点）。
3. `payload.kind = "seq"` 在负载首 4 字节写全局序号，便于抓包侧无损核对（不依赖 probe）。
4. **标签落位规则**：profile 的差异必须映射到 AggKey 可见字段。校验器计算"该 profile 的 AggKey 投影"，
   若两个 profile 投影相交则装载期报错；`--strict-labels` 关闭时只警告（演示用）。
5. 若场景里 `src` 集合跨越多个前缀段，而 probe 的 `--src-prefix-v4` 掩码把差异位抹掉，
   这些 src 会在 CSV 里合并——校验器在装载时检测并提示（不静默）。

## 6. 速率与容量：目标、测法、已知瓶颈

### 6.1 现有实测（设计输入，不当承诺）

- 20 vCPU、单键：100k pps × 5 s，`sample_failed=0`（`probe/README.md:679` 附近）。
- 多键（50k `dst_port`）：`sample_failed=86,996`，但 `Σcount` 精确——**上量压的不只是发包端**，
  还有 probe 侧 ringbuf（256 KiB）与"每窗口新键基数"；A5 的 100k 键场景同理（`sample_failed=103,414`）。
- 结论：造流器必须能分别压"少键高速"与"多键中速"，并把 probe 侧指标（`sample_dropped` 行、`Σcount` 一致性）
  纳入观测台，而不是只报自己的 `sent`。

### 6.2 目标与测法

- v0 目标：UDP 100 B 帧、少键，**≥200k pps 持续 60 s**，`pps` 实测与目标偏差 ≤2%；
  多键（10k 键/窗口）同时长下 `Σcount` 与 `sent` 一致、`sample_dropped` 行数可解释。
- 三方对账：工具自报 `sent` ↔ 接口计数器（`ip -s link`，粗校验）↔ probe `Σcount`（精确断言）。
  三者进观测台"对账"区块；接口计数在容器里可能不可读，降级为"不可用"而非假 0。
- 数值记录进 `verification/perf/`（沿用 `RESULTS-A9.md` / `perf-summary.tsv` 位置与格式），不写进本文。

### 6.3 已知瓶颈（设计必须承认）

| 瓶颈 | 影响 | 对策/说明 |
|---|---|---|
| veth 单队列 + 同 netns 转发 | 容器内压测上限远低于真机 NIC | 容器 e2e 只验正确性与中速；"几十万"必须在真机 NIC 上测并记录 |
| XDP_PASS 后走协议栈 | 未绑定端口产生 ICMP，反向打扰发送端 | 保留 `recv` 排空（D2）；或要求目标端口有监听 |
| 每窗口新键基数 | 首包样本挤满 ringbuf，`sample_failed` 上升 | 场景显式给"键基数"；观测台展示 `sample_dropped` |
| CSV 写入 | 万级键 × 10 s 窗口的落盘 | 已有 flush/scan 机制；压测期建议只开聚合，必要时抽样 |
| 单核 pacing 粒度 | 高 pps 时 tick 内批量、批量大小影响突发 | 批量可配；突发/限速曲线后续（非 v0 必选） |
| `udp` 路径源地址/源端口变化受限 | 5-tuple 里 src 部分不能任意变 | `raw` 路径补齐；文档与校验器提示（D3/§5.2） |

## 7. pcap 回放

### 7.1 格式支持矩阵

| 项 | v0 支持 | 说明 |
|---|---|---|
| classic pcap，µs 分辨率（magic `0xa1b2c3d4`） | ✅ | 本机/交换字节序两种读法 |
| classic pcap，ns 分辨率（magic `0xa1b23c4d`） | ✅ | 纳秒时间戳按比例换算 |
| linktype `EN10MB`(1) | ✅ | 其他 linktype 明确报"不支持"并退出非 0 |
| 截断帧（`incl_len < orig_len`） | ✅ | 按原样发送并计数/标注，不静默补齐 |
| 非 IP 帧 | ✅ | 默认跳过并计数、报告原因（`--send-non-ip` 可强制原样发） |
| `--loop` | ✅ | 回到文件头重建时间基准 |
| pcapng（SHB/IDB/EPB 最小子集） | ⚪ 可选扩展 | 不阻塞 v0 DoD；M3 有余量再做，见 §11 |
| 多 linktype / 名字解析 / 加密 | ❌ | 报"不支持" |

### 7.2 时间语义与内存

- `--speed X`：`间隔 = 原间隔 / X`（X>1 加速）；首帧为基准，不等待历史。
- `--rate N`：忽略原间隔，按 N pps 均匀调度（多线程时按线程切分）。
- 两者互斥，默认 `--speed 1`。
- 内存：默认流式（单遍、帧池复用）；`--preload` 全量进内存以换取高 pps 与 loop 稳定性（上限可配）。
- 计数与对账：不假设帧的 5-tuple 已知——用内置最小解析器从帧算 AggKey（§8.2），与 probe 语义交叉验证（§10）。
- 错误：坏 magic / 坏记录长度 / 文件截断中途 → 退出非 0 并打印记录号与偏移。

## 8. 对账契约

### 8.1 数据来源与列映射

| 来源 | 列/字段 | 对账用途 |
|---|---|---|
| CSV `aggregates`（默认） | 16 列：`window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete`（`sink.rs:7-11`） | `window_start_ms` 分桶；`src_prefix/dst_addr/dst_port/protocol/count` 精确断言；`action/rule_id` 仅在 `--assert-action` 时断言；`window_complete=false` 的尾部窗口默认跳过 |
| CSV `samples` | 7 列：`ts_unix_ms,iface,src_ip,dst_ip,src_port,dst_port,protocol` | 弱断言：每窗口每键"首包样本是否存在"；样本可丢，不作为计数依据 |
| 控制面查询 API（可选） | `summary/timeseries/topn/windows/samples`（`control-center/docs/query-api.md`） | 演示给人看；不作为门禁（需 compose/k3d，N7） |
| 接口计数器（可选） | `ip -s link` RX/TX | 粗校验发送侧是否真发到接口；容器内不可读时显示"不可用" |

### 8.2 AggKey 预测

- `raw` 路径与 pcap：内置最小解析器（Ethernet → VLAN/QinQ → IPv4/IPv6 → L4 端口）；分片语义对齐 probe：
  非首分片 `dst_port=0`、按 `protocol` 聚合；解析失败（非 IP/截断）按 probe 语义归类为"不产生聚合行"并计数。
- `udp` 路径：由参数直接得 5-tuple，不解析（因此源地址/源端口的实际取值必须与场景一致，见 D3 限制）。
- window 归属：发送时刻取 `CLOCK_MONOTONIC`（与 `bpf_ktime_get_ns` 同源），按 `--window-ms` 预测窗口，
  需与 probe 的 `--window-ms` 一致；边界 ±1 窗口默认容差，`--strict` 时发送对齐到窗口中部。
- `rule_id/action`：规则启用时属内核判断，默认不断言（只断言 `count` 与 5 元组投影）；`--ignore-action` 显式化。

### 8.3 算法、输出、退出码

算法（伪步骤）：装载期望（profile 投影 × 计划计数，按窗口切分）→ 读 CSV → 过滤（iface/window 范围/完整窗口）
→ 按 `(window_start_ms, src_prefix, dst_addr, dst_port, protocol)` 聚合 → 与期望求差 → 生成报告。

输出：

- 成功：每个 profile 一行 `name sent= expected= counted= delta=0`；`--json` 输出同结构。
- 失败：列出缺失/多出的 key 及差值，定位到 profile 与窗口；`--json` 同样结构化（供观测台与 CI 消费）。
- 退出码：0 = 一致；2 = 参数/场景错；1 = 文件/IO 错；3 = 计数不一致（实现期可与 CLI 常规统一，但必须可区分）。

## 9. 观测台

### 9.1 页面与交互

- 进程：`traffic watch --state <ndjson|unix socket> --listen 127.0.0.1:<port> --token-file ...`；
  独立于发送进程时只读状态。
- 四块：① 总览（目标/实测 pps、线程、错误、运行时长、暂停状态）；② 分 profile 计数与权重达成；
  ③ 对账结果（含缺失键计数）；④ 场景/回放摘要（seed、文件、速率模式、probe 窗口参数）。
- 推送：SSE 每秒一帧；首帧全量、后续增量；断线自动重连（`Last-Event-ID`）。
- 只读：viewer token 只能读，无任何写端点（无改场景/改文件/执行命令）。

### 9.2 状态 / SSE 契约

NDJSON 每秒一行（`--stats ndjson`），页面直接渲染，不重算：

| 字段 | 类型 | 含义 |
|---|---|---|
| `t_ms` | u64 | 状态时间（monotonic ms） |
| `run` | object | `{mode: "send"/"replay", target_pps, threads, seed, scenario, pcap, speed}` |
| `sent` | u64 | 累计已发帧数 |
| `pps_1s` | f64 | 最近 1 s 实测 pps |
| `errors` | object | `{send_err, would_block, load_err}` 计数 |
| `profiles` | array | `[{name, sent, pps_1s, weight}]` |
| `probe` | object | 可选：`{agg_rows, sample_dropped_rows, sum_count, available: bool}`（读 CSV 后可用） |
| `verify` | object | 可选：`{state: "idle"/"running"/"pass"/"fail", delta_keys, failed_profiles}` |

SSE：`event: state`（data = 同结构 JSON），`event: farewell`（进程结束，data = 退出原因），`event: error`（非法/过期 token）。

### 9.3 安全（Q4 拍板后）

- **只监听 `127.0.0.1`**；不提供局域网/公网监听开关（Q4）。远程观看只允许 SSH 端口转发
  （具体命令进 `CONTRIBUTING.md`/`README.md`，本文不复制）；演示用投屏。
- token 校验：`viewer` 与 `operator` 两枚 token 分离（operator 仅本机/由发送进程持有）；无 cookie 会话；
  token 不写日志；URL 只在回环传输。
- `Host` 白名单 + `Origin` 校验（防 DNS rebinding/CSRF）；CSP 内联，无外部资源。
- 无任何写端点；`operator` 能力限定在"暂停/恢复/改速率/停止"，不越界到文件或 shell。
- 进程以非特权用户运行时，`watch` 只能读状态/CSV（D11）。

## 10. 测试策略

| 层 | 对象 | 断言 | 环境 | CI |
|---|---|---|---|---|
| L0 | `schedule` | 注入时钟下每虚拟秒包数 = 目标（±1 余数），暂停/恢复无泄漏 | 无特权 | 阻断 |
| L0 | `frame` | 5 元组/校验和/VLAN/QinQ 的 golden bytes；负向帧由 fixture 覆盖 | 无特权 | 阻断 |
| L0 | `pcap` | 手工字节向量：4 种 magic、截断、坏长度；`--speed/--rate` 时间换算 | 无特权 | 阻断 |
| L0 | `verify` | 构造 CSV 验证 delta/容差/退出码；fixture 语料算出的 AggKey 与 `index.tsv` 期望一致 | 无特权 | 阻断 |
| L1/L2 | `send` + probe | veth 对 + probe，短时 10k pps：`Σcount` 与 `sent` 一致；多 profile 标签不串 | 特权容器 | 非阻断/手动 |
| L3 | 速率 | 200k pps × 60 s 实测与偏差；`sample_failed` 记录 | 真机 | 手动+记录 |
| L3 | 回放 | 已知 pcap 的 sent/跳过/对账 | 特权 | 手动 |

L0 用例初稿（编号供评审，进 `verification/TEST-PLAN.md` 时再定层）：

| 编号 | 场景 | 判定 |
|---|---|---|
| GT-01 | 单 profile 1 s 调度（注入时钟） | 每虚拟秒包数 = 目标，余数结转正确 |
| GT-02 | 暂停/恢复/改速率 | 恢复后速率生效、无突发补包 |
| GT-03 | 场景装载：权重和/端口越界/标签冲突 | 分别报错，错误信息指到字段 |
| GT-04 | 同 seed 两次装载 | 5-tuple 序列 hash 相等 |
| GT-05 | IPv4/IPv6 × TCP/UDP × VLAN/QinQ golden 帧 | 字节级一致 |
| GT-06 | `udp` 路径限制（VLAN/任意源地址） | 显式报错/警告，不静默 |
| GT-07 | pcap 4 种 magic + 截断 + 坏长度 | 解析/拒绝符合 §7.1 |
| GT-08 | `--speed`/`--rate` 时间换算 | 期望间隔表内所有点误差 0（纯算术） |
| GT-09 | verify：一致/缺键/多键/尾部不完整窗口 | 退出码与报告正确 |
| GT-10 | 解析器 vs `index.tsv`（16 帧） | 每帧 AggKey 投影与期望一致 |
| GT-11 | SSE 首帧/增量/重连（接口级，不起真端口） | 事件顺序与 `Last-Event-ID` 行为正确 |
| GT-12 | token 校验/Origin 校验（接口级） | 401/403 正确，无写端点 |

纪律：**时序类断言不进 CI 阻断**；速率只记录不门禁；L0 用注入时钟，绝不在单测里 sleep。
fixture 语料（16 帧）同时充当"解析器与 probe 语义一致"的交叉验证集——防"两套解析漂移"的最低成本手段。

## 11. 里程碑（完整范围，不设 demo 硬截止；Q3 拍板）

| 里程碑 | 范围 | 交付物 | 估时 |
|---|---|---|---|
| M0 | 本文评审 + ADR-0018 草案 | 评审结论、ADR、`TEST-PLAN` 用例登记 | 0.5 |
| M1 | 场景 + 帧构建 + UDP 路径 + NDJSON + `verify`（CSV） | 可参数化、可对账、可脚本化 | 2–3 |
| M2 | `raw` 路径 + 多线程 + 批量；200k pps 真机实测记录 | 任意帧 + 上量 + 数据 | 2.5–3.5 |
| M3 | pcap 回放（classic）+ 解析器交叉验证；（pcapng 可选扩展） | `replay` 子命令 | 1.5–2（+1 可选） |
| M4 | 观测台（单页 + SSE + 只读 + token/Origin） | `watch` | 2–3 |
| M5 | 文档/性能报告/演示脚本/CI 接线 | README 段落、`verification/perf` 数据、ADR 回链 | 1–1.5 |

总计约 9.5–13.5 人日（不含评审往返）；pcapng 可选则 +1。

排序理由：M1 先出"可对账的最小闭环"（没有对账，后面都是盲测）；M2 才有资格谈"几十万 pps"；
M3/M4 在 M1 之后可并行（不同人，M4 依赖 M1 的 NDJSON 契约，不依赖 M2）。
**2026-12-18 demo**：按 Q3 不在 demo 前硬交付；demo 用现有链路（`chain-check.sh` + 控制面查询 API + CSV 报告），
工具完成后另做专场演示（或录屏）。不因 demo 改变验收范围，也不在 demo 现场用未验证速率。

## 12. 替代方案与风险

### 12.1 替代方案（为什么不用）

| 方案 | 否决/延后原因 |
|---|---|
| tcpreplay | ADR-0014 已否（外部依赖 + 时间不可控）；可作为**仅离线对照**的 oracle，不进仓 |
| `pktgen`（内核模块） | 需宿主模块与 root，容器/k3d 不可用；脚本可重复性差 |
| TRex / MoonGen / DPDK | 重量级、需专用网卡与 CPU 隔离、运维成本远超"开发期工具"；展示场景收益低 |
| AF_XDP | 低开销但依赖驱动/网卡，veth 不能用；把工具变成"只在真机可用" |
| XDP 原生造包（`XDP_TX` + map） | 只能发预置帧、编写复杂、无 5-tuple 参数化；调试价值低 |
| 只扩展 `xtask send` | 把门禁入口变成多形态工具，违背 ADR-0014 的确定性取向（D1 已论） |
| 复用 `control-center` web | 产品面/鉴权/nginx 边界，成本与风险都错位（§1） |

### 12.2 风险

| 风险 | 等级 | 缓解 |
|---|---|---|
| veth 上"几十万 pps"不达标 | 高 | 目标先定 200k 并在真机 NIC 验收；文档如实写环境差异（§6.3） |
| `raw` 路径每包开销高于 UDP，达不标 | 中 | D3 允许 TX ring 优化；先跑基准再定是否进 v0 |
| 对账在窗口边界抖动导致假失败 | 中 | ±1 窗口容差 + `--strict` 对齐模式；演示用长窗口 |
| 两套解析（工具 vs probe）漂移 | 中 | fixture 语料交叉验证（§10）；规则/非首分片语义显式覆盖 |
| 页面被本地恶意页面劫持 | 中 | D10/D11：只读、token、Host/Origin、无写端点、权限分离 |
| 范围扩张（"尽可能完善"）导致长期不收敛 | 中 | Q3 只放宽工期不放宽验收：按 M1–M5 里程碑验收；pcapng 仅可选；M5 收口 |
| 工具蔓延进产品镜像/控制面 | 低 | ADR-0018 写死边界；PR 评审检查 |

## 13. 验收标准（DoD）

1. `traffic send --scenario s.toml --pps R --secs T`：无特权环境可校验/装载场景，特权环境可按 R 发送；
   实测 pps 与目标偏差 ≤2%（单线程 100k、多线程 200k 各测一次）。
2. 参数化覆盖：IPv4/IPv6、TCP/UDP、端口段、payload 大小/内容、VLAN/QinQ、负向帧（fixture）均有可运行样例。
3. 同场景 + seed 两次运行，5-tuple 序列逐包一致（工具自报 hash 相等）。
4. `traffic replay x.pcap --speed/--rate` 可回放，sent/跳过数与文件内容一致；坏 pcap 退出码可区分。
5. `traffic verify` 对一次真实运行的 CSV 给出逐 profile 对账，0 差异退出 0，构造性差异退出非零并定位到 key。
6. 观测台在 `127.0.0.1` 可打开，展示实测 pps/分 profile/对账，SSE 断线自动恢复；无效 token 401；
   不监听非回环地址（Q4）。
7. L0 用例（§10 初稿）全绿且无 `sleep`；CI 未新增阻断项；L1/L3 记录进 `verification/`。
8. 文档：README 一段"开发期造流器"定位、本文、ADR-0018；不把工具写进产品面/控制面文档。
9. pcapng（可选扩展）不承担 DoD 义务；若实现，需补 §7.1 对应行与用例。

## 14. 评审决策记录与剩余问题

已拍板（2026-12-13）：Q1 独立 crate；Q2 编号 `E11`、**排期不定**；Q3 不为 demo 缩范围（工期放宽、验收不放宽）；
Q4 仅本机 + SSH 转发；Q5 门禁换源**先不做**（继续 `xtask send` 包源）；Q7 `raw` 不默认（默认 `udp`）。

实施顺序与切片依赖见 [E11-implementation-plan.md](E11-implementation-plan.md)（不承诺日历）。

| 编号 | 问题 | 当前默认 | 若不定会影响什么 | 拍板时机 |
|---|---|---|---|---|
| Q6 | pcapng | 可选扩展、不阻塞 DoD（§7.1） | 若需求方硬性要求，M3 增 0.5–1 人日并改 DoD | 评审时确认 |
| Q8 | `traffic` 是否复用 `testkit::csv` 读 CSV | 倾向复用（dev 依赖） | 影响 §4 依赖方向与 crate 边界；不影响对外行为 | 实现时定 |
| Q9 | `clap`/`toml` 是否引入 | 核心零第三方；`clap`/`toml` 倾向允许（workspace 已锁版本） | 不允许则 CLI/TOML 手写，W1/W2 各 +0.5–1 人日 | W1 开工前 |

## 15. 路径索引

| 想知道 | 读 |
|---|---|
| 实现计划（WBS/文件清单/验证矩阵） | `probe/docs/design/E11-implementation-plan.md` |
| 现造流脚本与节奏 | `probe/verification/traffic_gen.rs:1-29`、`probe/verification/run_perf.sh` |
| 现 fixture 矩阵与发送器 | `probe/probe/tests/fixtures/frames/index.tsv`、`probe/testkit/src/frames.rs:51`、`probe/testkit/src/raw.rs:74-177` |
| 一次性发包 | `probe/xtask/src/main.rs:474-534` |
| CSV 列定义 | `probe/probe/src/sink.rs:7-11` |
| CSV 读取/对账可复用 | `probe/testkit/src/csv.rs:14-84`（`CsvTable`、`agg_rows`、`sample_rows`） |
| fixture 路径约定 | `probe/testkit/src/lib.rs:26`（`frames_dir`） |
| AggKey / 配置 / 窗口 | `probe/probe-common/src/lib.rs`（`AggKey`、`ProbeConfig`、`DEFAULT_WINDOW_NS`） |
| 造流相关 ADR | `probe/docs/adr/0014-datapath-and-traffic.md:30-54` |
| demo 节奏基线 | `probe/docs/adr/0006-six-week-cadence-baseline.md:21` |
| 性能证据 | `probe/verification/perf/RESULTS-A9.md`、`perf-summary.tsv` |
| 控制面 web 现状（为什么不并进去） | `probe/docs/STATUS.md:25`、`control-center/README.md:125-146` |
| 文档纪律 | `probe/docs/README.md` |
