# E11 实现计划书（v0.1）

> 状态：v0.1（2026-12-13），对应设计草案 v0.3 [traffic-generator-plan.md](traffic-generator-plan.md)（编号 `E11`）。
> 编号已拍板（E11）；**排期不定**（Q2 只定编号，不定日期）——本文的 W 编号表示**依赖顺序**，不是日历承诺。
> 范围声明：只落地"开发期造流器 + 只读观测台"。**不改**数据面/ABI/CSV 列序、`agent`/proto、控制面、
> `control-center/scripts/chain-check.sh` 门禁包源（Q5 已拍板"先不做"）；不把工具打进 `probe/Dockerfile.agent`
> 或生产镜像；不做非回环监听（Q4）；不做 pcapng（Q6 默认可选，见 §9）。
> 实施结果、验证证据与 DoD 核对见 [REPORT-e11](../../verification/REPORT-e11.md)；本文只保留计划口径。

## 0. 验收目标（DoD 映射）

判定以**可复现命令 + 输出**为准；全部命令在容器 `aya-dev` 内执行（宿主无 Rust 工具链）。

| 编号 | 目标 | 判定命令/证据 | 切片 | 设计 |
|---|---|---|---|---|
| G1 | 场景可装载、参数化 | `traffic send --scenario <示例> --dry-run` 打印计划与标签投影；非法场景退出 2 且错误带 `文件:行:列` | W1 | §13-2 |
| G2 | 速率可控 | 特权容器 veth 对：`--pps 100000 --secs 5`，实测偏差 ≤2%，`send_err=0` | W2 | §13-1 |
| G3 | 几十万 pps | 真机：`--threads 4 --pps 200000 --secs 60`，记录实测 pps/偏差/`sample_failed` | W7 | §13-1 |
| G4 | 可复现 | 同场景 + seed 两次运行，工具自报 5-tuple 序列 hash 相等 | W1 | §13-3 |
| G5 | 可对账 | `traffic verify --csv <aggregates.csv>`：一致退出 0；构造差异退出 3 并定位到 key | W3 | §13-5 |
| G6 | pcap 回放 | `traffic replay <fixture.pcap>`：sent/跳过数与文件一致；坏文件退出码可区分 | W5 | §13-4 |
| G7 | 观测台 | `traffic watch` 页面四块可渲染；SSE 断线重连；无效 token 401；非回环地址拒绝 | W6 | §13-6 |
| G8 | 文档/ADR | `docs/adr/0018-*.md` 合入、索引连续；`verification/TEST-PLAN.md` 有 GT-01…GT-12 | W0/W8 | §13-8 |
| G9 | 不回归 | `cargo xtask test --layer all` 全绿（含 traffic 单测）；`fmt`/`clippy -D warnings` 全绿；CI 无新增阻断 job | 每个 W | §13-7 |

**前置条件**：无。W1–W6 全部只依赖仓库自身；W7 依赖"可跑特权容器的真机/宿主机"（§9 Q11）。

## 1. 实施顺序

```
W0 评审 + ADR-0018 + 用例登记
   └─▶ W1 骨架/场景/帧构建 + L0 接线
         ├─▶ W2 调度 + UDP + NDJSON + CLI send ─┬─▶ W3 verify(CSV) ──▶ W7 压测与记录 ──▶ W8 文档收口
         │                                       └─▶ W6 观测台
         └─▶ W4 raw + 多线程 + 批量 ─────────────┴─（复用 W3 的对账验证）
W3 ──▶ W5 pcap 回放（W1+W4 就绪时最强；与 W6 可并行）
```

硬依赖：
- W1 是根（`Sender` trait、场景模型、`Clock` trait、帧构建/解析契约都在这里定稿）；
- W3 先于 W7：先能对账，再谈"几十万 pps"的结论；
- W6 只依赖 W2 的 NDJSON 契约，可与 W4/W5 并行（不同人时）；
- W4 依赖 W3 的验证手段（否则"发出去了"无法证明）。

## 2. WBS

| ID | 任务 | 依赖 | 交付物 | 验证 | 人日 |
|---|---|---|---|---|---|
| W0 | 设计/计划评审 + ADR-0018 + `TEST-PLAN` 登记 + `backlog` 行 | — | `docs/adr/0018-*.md`、`docs/adr/README.md` 索引行、`verification/TEST-PLAN.md` GT-01…GT-12、`docs/backlog.md` E11 行 | ADR 编号连续、链接可达；TEST-PLAN 与设计 §10 一一对应 | 0.5 |
| W1 | crate 骨架 + 场景装载/校验 + 帧构建/解析 + L0 接线 | W0 | `probe/traffic/Cargo.toml`、`src/{lib,main,scenario,frame}.rs`、`probe/Cargo.toml` members、`xtask/src/main.rs:155-170` L0 追加 `-p traffic` | `cargo test -p traffic --lib`；`cargo xtask test --layer l0`；GT-03/04/05/06 过 | 1.5 |
| W2 | 调度器 + UDP 发送 + NDJSON stats + `send` 子命令 + drain | W1 | `src/{schedule,stats,control}.rs`、`src/send/{mod,udp,recv}.rs`、`main.rs` | GT-01/02 过；veth 100k pps 偏差 ≤2%（G2） | 1.5 |
| W3 | `verify`（CSV 对账）+ 解析器交叉验证 | W2 | `src/verify.rs`、`frame.rs` 解析器、CSV 读取 | GT-09/10 过；G5 | 1.5 |
| W4 | `raw` 路径 + 多线程 + 批量 | W3（复用对账） | `src/send/raw.rs`、多线程与 5-tuple 切分策略 | L1/L2：veth + probe 10k pps `Σcount==sent`；`--threads 4` 聚合 pps ≥3× 单线程（未饱和时） | 2.0 |
| W5 | pcap 回放（classic） | W1（帧/调度）+ W4（发送） | `src/pcap.rs`、`main.rs` `replay` | GT-07/08 过；G6 | 1.0 |
| W6 | 观测台 `watch` | W2（NDJSON 契约） | `src/web/mod.rs`、`src/web/index.html`（`include_str!`） | GT-11/12 过；G7 | 2.0 |
| W7 | 真机压测 + 性能记录 | W3+W4；需真机窗口 | `verification/REPORT-e11.md` 性能段、`verification/perf/` 新数据 | G3；200k pps×60 s 实测 + 三方对账 | 1.0 |
| W8 | 文档收口 + 证据归档 | W7 | README 段、CONTRIBUTING 命令、设计文档回链、REPORT-e11 定稿 | 链接可达；DoD 逐条有证据 | 0.5 |

合计 ≈12.5 人日（不含评审往返与等真机窗口）。与设计 §11 的 9.5–13.5 一致：设计把 W0/W7/W8 隐含在 M0/M2/M5 里，
本计划显式化，并把 M1 从"2–3 人日"修正为 W1–W3 共 4.5 人日（原估未计 CLI、drain、L0 接线与交叉验证）。

## 3. 逐文件改动清单

### 3.1 workspace 与门禁接线（W1，先做，否则新 crate 测试不进 CI）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/Cargo.toml:3-10` | `members` 追加 `"traffic"` | **不进** `default-members`（`:13`）：`cargo build/test` 在根目录仍只覆盖 shipped crates；`cargo test -p traffic` 可用 |
| `probe/xtask/src/main.rs:155-170` | L0 分支的 `-p` 列表追加 `"traffic"`（沿用 `:156-158` 注释"显式列出以保持层稳定"的写法） | `cargo xtask test --layer l0` 含 traffic 单测；用 `--layer l0` 的包清单核对一次 |
| `probe/traffic/Cargo.toml`（新） | `name = "traffic"`、`version.workspace`、`edition.workspace`、`license.workspace`、`publish = false`；`[lib]` + `[[bin]] name = "traffic"`；依赖 `libc`（workspace 已锁 `0.2.159`）；`clap`/`toml` 见 §9 Q9 | `cargo check -p traffic` 零告警；`cargo clippy -p traffic --all-targets -- -D warnings` 绿 |
| `probe/traffic/src/**`（新） | 单测**必须**写成 `#[cfg(test)] mod tests`（L0 用 `--lib`，`tests/` 下的集成测试不会被 L0 跑到） | `cargo test -p traffic --lib` 与 `cargo xtask test --layer l0` 结果一致 |
| `.github/workflows/ci.yml` | 不改（L0 已覆盖） | 不新增阻断 job（D12）；若 W6 需要真端口 smoke，只放手动 job |

### 3.2 crate 骨架与公共契约（W1）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/traffic/src/lib.rs`（新） | 模块声明 + 公共类型：`ProfileId`、`FrameBuf`、`AggKeyView`、`Sender` trait、`Clock` trait；`#![forbid(unsafe_code)]`，仅 `send/raw.rs` 局部 `#[allow(unsafe_code)]` 并逐处 `// SAFETY:` | 模块边界清晰；`frame`/`schedule`/`verify`/`pcap` 不含 unsafe |
| `probe/traffic/src/main.rs`（新） | 子命令 `send / replay / verify / watch`；退出码 0/2/1/3（对应设计 §8.3） | `--help` 不联网；未知子命令退出 2；`--version` 可脚本消费 |
| `probe/traffic/src/scenario.rs`（新） | 场景解析（TOML 子集：标量、字符串、数组、行内表、`[[profile]]`）+ 语义校验 + 标签投影/冲突检查 | GT-03/04/06；错误信息带 `文件:行:列`；`--dry-run` 打印每个 profile 的标签与计划包数 |
| `probe/traffic/src/frame.rs`（新） | 帧构建：Ethernet/VLAN/QinQ/IPv4/IPv6/TCP/UDP/ICMP + 校验和 + payload 模式（`fixed/seq/random`）；最小解析器（build/parse 互逆，供 replay 与自检） | GT-05/10；golden bytes 用 `assert_eq!` 硬编码 |

### 3.3 调度与发送后端（W2/W4）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/traffic/src/schedule.rs`（新） | `Clock` trait（生产 `CLOCK_MONOTONIC`，测试注入）；1 ms 绝对 deadline tick（吸收 `verification/traffic_gen.rs:22-26`）+ 批量 + 余数结转 + 暂停/恢复 | GT-01/02；单测零 `sleep` |
| `probe/traffic/src/stats.rs`（新） | 原子计数、每秒采样、NDJSON 行（字段与设计 §9.2 表逐项一致） | GT-01；`jq` 可解析 |
| `probe/traffic/src/control.rs`（新） | 命令队列：暂停/恢复/改速率/停止；CLI 与 `watch` 共用 | 单测状态机；非法命令不改状态 |
| `probe/traffic/src/send/mod.rs`（新） | `Sender` trait + 错误分类（`send_err`/`would_block`）+ 批量接口 | mock 后端单测；计数不丢不重 |
| `probe/traffic/src/send/udp.rs`（新） | 默认路径：单 socket/线程；源端口池；源地址变化用 `IP_FREEBIND`（特权）或仅本机地址；VLAN/任意源地址显式报错（GT-06） | 无特权可发本机地址；100k pps 可跑 |
| `probe/traffic/src/send/raw.rs`（新） | `--raw`：`AF_PACKET + SOCK_RAW`、`bind` ifindex、`sendmmsg` 批量；`PACKET_TX_RING` 仅当 W4 不达标再评估（§9 Q10） | 需 `CAP_NET_RAW`；L1/L2 veth `Σcount==sent`；逐处 `// SAFETY:` |
| `probe/traffic/src/send/recv.rs`（新，或并入 `udp.rs`） | drain 接收（吸收 `traffic_gen` 的 recv 语义） | 发送端 `send_err=0`；不留 ICMP 反向噪声 |
| 线程模型 | `--threads N`；每线程独立 sender，5-tuple 段互不重叠；全局速率按权重分配，余数归并到主线程 | L1/L2：4 线程聚合 pps 线性度 ≥3× |

### 3.4 对账（W3）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/traffic/src/verify.rs`（新） | 期望构建（profile 标签投影 × 计划计数，按 `window_id`）；CSV 读取；逐 key 比对；容差规则；退出码 | GT-09；`window_complete=false` 跳过；`--strict` 要求窗口对齐；差异打印 `key/期望/实际/delta` |
| CSV 读取 | 默认复用 `probe/testkit/src/csv.rs:14-84`（`CsvTable`/`agg_rows`/`sample_rows`，path dev 依赖）；若坚持 crate 边界则自带 ≤200 行读取（§9 Q8） | 两种实现二选一，不并存；列序按 `probe/probe/src/sink.rs:7-11` |

### 3.5 pcap 回放（W5）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/traffic/src/pcap.rs`（新） | classic pcap：4 种 magic（LE/BE × µs/ns）、记录迭代、`io::Read` 流式；`--speed`（原时序缩放）、`--rate`（目标 pps，可配 `--batch`）、`--loop`；不支持 linktype 明确报错 | GT-07/08；坏文件报记录号/偏移；不一次性读全文件 |
| `probe/traffic/src/main.rs` | `replay` 子命令接线：文件 → 帧缓冲 → 调度器 → `Sender`；到文件尾/`--secs` 停止 | sent/跳过/loop 次数进 stats；G6 |

### 3.6 观测台（W6）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/traffic/src/web/mod.rs`（新） | 最小 HTTP/1.1（`std::net::TcpListener`）：`GET /`、`GET /events`（SSE，`Last-Event-ID` 重连）、`GET /state.json`；**只绑 `127.0.0.1`**；token/`Host`/`Origin` 校验；无写端点 | GT-11/12；`--listen 0.0.0.0` 直接拒绝并退出 2（Q4）；单测用接口级注入，不起真端口 |
| `probe/traffic/src/web/index.html`（新） | 单文件（内联 CSS/JS，无外部资源），四块：控制条、实时速率/分 profile 表、对账结果、日志尾；`include_str!` 进二进制 | 离线可用；页面只读；SSE 断线自动恢复 |
| 安全细则 | token 从 `--token` 或环境变量读；比较用常量时间；`Host` 白名单含 `127.0.0.1:<port>`；`Origin` 必须同源 | 允许"他人本机查看"无需登录（本机已是边界，Q4） |

### 3.7 文档、ADR 与证据（W0/W8）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/docs/adr/0018-dev-traffic-tool.md`（新） | 工具边界、特权面、观测台安全、与 ADR-0014 的关系、不接门禁 | `docs/adr/README.md` 索引表编号连续、文件名 kebab |
| `probe/docs/design/traffic-generator-plan.md` | 回链本文（§14/§15 已加）；文件名保留原样（历史引用不变，改名需同步所有引用，W8 处理） | 链接可达 |
| `probe/README.md` | 新增"开发期造流器（E11）"一段：定位、权限、不进门禁、几行示例 | 产品面不写工具内部细节 |
| `probe/CONTRIBUTING.md` | 命令唯一来源：构建、`--layer l0`、特权运行、`watch` + SSH 转发示例 | 命令可复制执行；不在设计文档重复命令 |
| `probe/verification/TEST-PLAN.md` | 登记 GT-01…GT-12，标层与是否 CI 阻断（L0 阻断；L1/L2 手动；L3 记录） | 编号唯一来源 |
| `probe/verification/REPORT-e11.md`（新） | W7 性能数据（实测 pps/偏差/`sample_failed`/环境 veth vs NIC）+ DoD 逐条证据 + 命令 | 数字与命令并列，可复跑 |
| `probe/docs/backlog.md` | E11 行：状态"未排期"（排期不定）、证据链到设计/计划 | 不改其他行 |
| `probe/docs/STATUS.md` | **实现期不改**；合并后按 `STATUS.md` 触发条件更新 | 遵守单一来源 |
| `probe/verification/traffic_gen.rs` / `run_perf.sh` | **不改**；W8 可在注释里指向本工具，但 `run_perf.sh` 的 `rustc -O` 现编路径必须原样可用 | `run_perf.sh` 行为不变 |

### 3.8 本计划范围外（明确不做）

- 不接 `chain-check.sh` / L3 门禁包源（Q5）；不改 `xtask send`；
- 不改 `probe-common` ABI、CSV 列、`probe-ebpf`、`agent`/proto、控制面任何文件；
- 不做 pcapng（Q6）、不做 `PACKET_TX_RING`（Q10，除非 W4 不达标）、不做多机/集群（N1）；
- 不做 TCP 状态机/TLS 仿真（N2）、不承诺回放抖动精确（N3）；
- 不做远程监听/公网访问/鉴权体系（Q4）、不写控制面 DB（N7）。

## 4. 验证矩阵

| 层 | 命令（容器 `aya-dev`，`cd /workspace/probe`） | 期望 | 证据 |
|---|---|---|---|
| L0 | `cargo xtask test --layer l0` | 全绿，含 traffic 单测；无 `sleep` | CI 日志；REPORT-e11 记录新用例数 |
| 门禁 | `bash scripts/ci/fmt.sh`；`cargo clippy --exclude probe-ebpf --all-targets -- -D warnings` | 全绿 | CI 日志 |
| 装载（无特权） | `traffic send --scenario examples/... --dry-run --pps 1000` | 打印计划与标签投影，退出 0 | REPORT-e11 摘录 |
| 速率（特权） | `traffic send --scenario ... --pps 100000 --secs 5`（veth 对，probe 已 attach） | 实测偏差 ≤2%，`send_err=0` | REPORT-e11 |
| 对账 | `traffic verify --csv out/aggregates.csv --window-ms 10000` | 一致退出 0；构造差异退出 3 | REPORT-e11 |
| raw | `traffic send --raw --scenario ... --pps 10000 --secs 2`（veth + probe） | `Σcount == sent` | REPORT-e11 |
| pcap | `traffic replay probe/.../fixture.pcap --rate 5000` | sent/跳过与文件一致；坏文件退出非 0 | REPORT-e11 |
| 观测台 | `traffic watch --listen 127.0.0.1:0 --token <t>` | 页面四块；SSE 重连；无效 token 401；`0.0.0.0` 被拒 | 截图/录屏（演示） |
| L3（真机） | `traffic send --raw --threads 4 --pps 200000 --secs 60` | 记录实测与偏差、`sample_failed`；三方对账 | `verification/perf/` + REPORT-e11 |

纪律：**时序类断言不进 CI 阻断**；速率数据只记录；真机数据未出前，文档不写"已验证 200k"。

## 5. 分支、提交与合并

按 `docs/PROCESS.md` §3 与 `docs/adr/0008-branch-and-merge-policy.md`：

| 分支 | 内容 | 提交前缀 |
|---|---|---|
| `feat/e11-skeleton` | W1 | `feat(e11):` |
| `feat/e11-send-udp` | W2 | `feat(e11):` |
| `feat/e11-verify` | W3 | `feat(e11):` |
| `feat/e11-raw-threads` | W4 | `feat(e11):` |
| `feat/e11-pcap` | W5 | `feat(e11):` |
| `feat/e11-watch` | W6 | `feat(e11):` |
| `chore/e11-perf-docs` | W7/W8 | `chore(e11):` / `docs(e11):` |

约定：
- 基线 `main`；短分支、合并即删；PR 需 L1+L2 绿（现有门禁），不因本工具新增阻断项；
- 实现期不改 `docs/STATUS.md`；`backlog` 只在 W0 与 W8 各动一次；
- commit 正文写"为什么 + 验证命令 + 期望输出"（来自 `docs/PROCESS.md` 的约定）；
- 每个 W 结束在 PR 描述里贴 GT 用例通过输出，W7 的数据单独进 REPORT-e11。

## 6. 风险与回退

| 风险 | 触发 | 影响 | 缓解 | 回退 |
|---|---|---|---|---|
| TOML 子集手写超支 | W1 | W1 拖延 | 先写 gt-03/04 测试再写解析器；错误带行列 | 允许 `toml`（Q9）或降级为 INI 行格式（需先改设计 §5） |
| traffic 单测漏进 L0 | 忘记改 xtask | 新 crate 无 CI 覆盖 | §3.1 第二项先做；`--layer l0` 打印包清单核对 | 临时 `cargo test -p traffic` 兜底，随后补接线 |
| L0 用例总数变化 | W1 后 | REPORT 数字对不上 | REPORT-e11 记录新总数；不设阈值 | 只记录差异，不改 CI |
| 无 `CAP_NET_RAW` | W4/W7 | raw/真机跑不了 | 用与 e2e 同口径的特权容器；环境写进 REPORT | veth 中速 + 真机另行；不伪造数据 |
| 真机窗口不可得 | W7 | 200k 结论缺失 | 与排期解耦（W1–W6 不依赖）；提前预约 | 记录 veth 上限并标注"未真机验证"，PO 接受 |
| web 端口占用/绑定失败 | W6 | 启动失败 | `--listen 127.0.0.1:0` 自动端口并打印 URL | 固定端口 + 失败即退 2 |
| 解析器与 probe 漂移 | W3/W5 | 对账假失败 | fixtures 16 帧交叉验证（GT-10）；分片/非首分片用例 | 缩小断言到 `count`，并在 REPORT 写明 |
| 观测台被误用于生产 | 任意 | 违反边界 | ADR-0018 写死边界；PR checklist；README 定位 | 回滚对应文件 |
| pcapng/范围扩张 | W5 | 拖延 | 默认不做（Q6） | 需求方确认后另行排期 |

## 7. 接口边界（与 E8/E6/E10/控制面）

- **不改**：`chain-check.sh` 包源、`xtask send`、CSV 列序、ABI（`probe-common/src/lib.rs`）、`agent`/proto、控制面任何文件。
- **不依赖**：E8 上报语义、E6 规则执行（`action/rule_id` 默认不断言，只对 `count`/标签）；不依赖 `probe-common`（避免 ABI 耦合），标签语义在 `frame.rs`/`scenario.rs` 自有实现，用 fixtures 交叉验证。
- **可复用**：fixture 目录（`testkit/src/lib.rs:26` 的 `frames_dir`）、CSV 读取（Q8）、特权容器口径（同 e2e）。
- **E10**：k3d 链路继续用 `xtask send`；本工具不新增 k3d 清单、不进 `80-agent-pod.yaml`。

## 8. 里程碑对照（设计 §11）

| 设计里程碑 | 本计划切片 | 人日 |
|---|---|---|
| M0 评审 + ADR | W0 | 0.5 |
| M1 场景 + 帧构建 + UDP + NDJSON + verify | W1+W2+W3 | 4.5 |
| M2 raw + 多线程 + 200k 记录 | W4+W7 | 3.0 |
| M3 pcap（classic） | W5 | 1.0（pcapng 可选 +0.5–1） |
| M4 观测台 | W6 | 2.0 |
| M5 文档/报告/演示脚本 | W8 | 0.5 |

合计 12.5 人日；与设计 9.5–13.5 的差异来自 M1 估时修正（见 §2 末）与 W7 显式化。

## 9. 开放项（开工前逐条拍板）

| 编号 | 问题 | 默认答案 | 若不定的影响 |
|---|---|---|---|
| Q9 | `clap`/`toml` 是否引入 | 允许（workspace 已锁版本；核心逻辑仍零第三方） | 不允许则手写 CLI + TOML，W1/W2 各 +0.5–1 人日 |
| Q6 | pcapng | 不做（可选扩展） | 需求方硬要则 W5 +0.5–1 人日并改设计 §7.1/§13-9 |
| Q8 | 复用 `testkit::csv` | 复用（dev 依赖） | 不复用则 W3 自带 ≤200 行读取 |
| Q10 | `PACKET_TX_RING` | 不预排；仅 W4 的 `sendmmsg` 不达标时评估 | 不评估则 200k 目标风险由 W7 数据说话 |
| Q11 | 真机环境窗口 | 需提前预约一台可跑特权容器的机器 | 不可得则 W7 只能给 veth 上限 + 说明 |
| Q12 | issue 拆分与排期 | 编号 E11 已定、排期不定；W1–W6 各一 issue，W7 单列 | 不影响代码；影响看板与周报 |

## 10. 切片级验收清单

- [ ] **W0**：ADR-0018 合入、`docs/adr/README.md` 编号连续、TEST-PLAN 有 GT-01…GT-12、backlog 有 E11 行
- [ ] **W1**：`cargo test -p traffic --lib` 绿；`cargo xtask test --layer l0` 含 traffic；场景错误带 `文件:行:列`；同 seed 帧序列 hash 相等
- [ ] **W2**：`--dry-run` 无特权可跑；veth 100k pps 偏差 ≤2%；NDJSON 字段与设计 §9.2 一致
- [ ] **W3**：CSV 对账 delta=0 退出 0、构造差异退出 3；16 帧交叉验证一致（GT-10）
- [ ] **W4**：`--raw` veth `Σcount==sent`；`--threads 4` 线性度 ≥3×（未饱和）；无 `send_err`
- [ ] **W5**：4 种 magic + 截断/坏长度用例全过；`--speed/--rate` 纯算术误差 0（GT-08）
- [ ] **W6**：页面四块可渲染；SSE 重连；token 401 / Origin 403；`0.0.0.0` 被拒
- [ ] **W7**：200k pps×60 s 数据 + 三方对账进 REPORT-e11（或 PO 书面接受降级）
- [ ] **W8**：README/CONTRIBUTING/ADR/设计回链全部可达；DoD 9 条逐条有证据
