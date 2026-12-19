# E11 验收报告：开发期造流器与只读观测台（W1–W8）

- 日期：2026-12-15（Asia/Shanghai）
- 依据：[ADR-0018](../docs/adr/0018-dev-traffic-tool.md)、[设计草案](../docs/design/traffic-generator-plan.md)、[E11 实现计划](../docs/design/E11-implementation-plan.md)、[TEST-PLAN §5.8](TEST-PLAN.md)
- 实现仓库：`whsaohdoa/e-bpf`；本报告随 W7/W8 PR（`#69`）提交，记录的是**实际运行过**的测试与测量，不含估算或补写数据。

> **重要声明（W7 与线性度）**
>
> 1. **W7 真机物理 NIC 验收（UDP 100 B、200k pps × 60 s）未验证**。本次可用的环境是 WSL2 虚拟机内的 Docker 容器，只有虚拟 TUN 网卡 `eth0` 与 veth 对，没有可用的物理 NIC。第 7 节所有 200k/10k 数字都是 **veth** 数据，**不得当作真机物理 NIC 结果**。按计划 §6 风险与 Q11 的降级路径，此项需要 PO 决定：接受带"未真机验证"标记的 veth 证据，或另约真机窗口重跑。
> 2. **W4 四线程线性度 ≥ 3× 未证明**。在附加 probe 的 veth 上，单线程在约 44.5–45.1 万 pps 已经饱和，四线程聚合约 60.2–61.0 万 pps（约 1.35×）并出现 ENOBUFS；不附加 probe 时单线程可到约 100 万 pps 的工具上限，四线程没有提升空间。这是**环境饱和证据**（单队列 veth + generic XDP + probe 采集），不是线性度达标。

## 1. 交付范围与 PR

W1–W3（场景/帧构建、本地 UDP 与调度、NDJSON 统计与 CSV 对账）已在 `main` 合并（#54–#64）。本阶段 W4–W8 的 PR：

| 工作包 | 分支 | PR | 状态 / 依赖 |
|---|---|---|---|
| W4 AF_PACKET 原始发送、多线程、批量发送 | `feat/e11-raw-threads` | [#66](https://github.com/whsaohdoa/e-bpf/pull/66) | OPEN，base `main`；head `5c86ad8`；13 文件 +1757/−31（超 400 行门，拆分理由见 PR） |
| W5 classic pcap 回放 | `feat/e11-pcap-w5` | [#67](https://github.com/whsaohdoa/e-bpf/pull/67) | OPEN，base `feat/e11-raw-threads`（W4 合并后 retarget `main`）；head `9dc5edb`；7 文件 +3274/−0（不含 W4 提交） |
| W6 本地只读观测台 | `feat/e11-watch-w6` | [#68](https://github.com/whsaohdoa/e-bpf/pull/68) | OPEN，base `feat/e11-raw-threads`（W4 合并后 retarget `main`）；head `f79384e`；7 文件 +3776/−1（不含 W4 提交） |
| W7 性能验收 + W8 文档收口 | `chore/e11-perf-docs` | `#69` | OPEN，base `main`，仅文档与报告；含 CHANGELOG 更新 |

未自行合并任何 PR，未改分支保护，未改 `docs/STATUS.md`（按仓库规则合并后由状态文档触发规则处理）。

## 2. 验证环境

| 项 | 值 |
|---|---|
| 宿主机 / 内核 | Windows 11 + WSL2，`Linux docker-desktop 6.6.87.2-microsoft-standard-WSL2 x86_64` |
| 容器 | `aya-dev`（Docker Desktop 29.7.2，宿主 cgroup 内、共享 WSL2 VM 网络命名空间） |
| 发行版 | Ubuntu 24.04.5 LTS |
| CPU | 20 vCPU（13th Gen Intel Core i7-13700H，10 核 × 2 HT，hypervisor Microsoft） |
| 内存 | 7.7 GiB（MemTotal 8,023,204 kB） |
| 权限 | `CapEff=000001ffffffffff`（全部能力），可创建 veth、挂 XDP、开 `AF_PACKET` |
| 网络接口 | `lo`；`eth0`（虚拟 `tun`，192.168.65.3/24，WSL2 NAT，无 `/sys/class/net/eth0/device`）；Docker `br-*`/`veth*`；**无物理 NIC** |
| 工具链 | `cargo`/`rustc` 1.99.1（aya-dev 镜像内），`bpftool`、`ip`、`python3` 可用 |
| probe | `/workspace/.tmp/e11-perf/target/debug/probe`（从 `/workspace/probe` `main@b9e582e` 构建；sha256 `1ebb2acdb8f2142213c85b14130245ec4c06f978a7750385b2a7f5067b5c2438`） |
| traffic | `/workspace/.tmp/e11-perf/wt-raw-target/release/traffic`（从 `wt-raw@e5133aa` 构建；sha256 `12ba60f5286e9e6a4aa54bee240b3d67bddea67b06212504f0cea812d23d7b81`；W4 head `5c86ad8` 仅 clippy 修复，行为不变） |
| 场景 | `perf-10k.toml`（UDP payload 100 B → 以太网帧 142 B，单键 `10.0.0.0/24 → 10.0.0.2:9000/udp`）；`perf-multikey.toml`（`dport 10000–19999`，每窗口 10k 键）；`perf-10k-t4.toml`（四线程 5-tuple 划分） |
| 测量纪律 | 所有测量期间只运行一个 traffic 负载；期间无构建、无其他测试；每轮记录 `/proc/loadavg` |

环境核验与测量脚本的完整记录保存在临时区 `D:\repos\rust\eBPF\.tmp\e11-perf\W7-ENV-HARNESS.md`，运行原始产物在 `.tmp\e11-perf\runs\<run>\`，均未入库。

## 3. 自动化验证（实际运行）

| 分支 / 状态 | 命令（aya-dev 容器内） | 结果 |
|---|---|---|
| `feat/e11-raw-threads@5c86ad8`（W4） | `cargo test -p traffic` | 27 lib + 3 CLI = 30 passed，0 failed |
| W4 | `bash scripts/ci/fmt.sh` | 通过（nightly rustfmt） |
| W4 | `cargo clippy -p traffic --all-targets -- -D warnings` | 通过（0 告警；`5c86ad8` 修复 clippy 1.99 的 11 处告警） |
| `feat/e11-pcap-w5@9dc5edb`（W5，基于 `5c86ad8`） | `cargo test -p traffic` | 57 lib + 4 CLI = 61 passed，0 failed（含 30 个 GT-07/GT-08 用例） |
| W5 | `bash scripts/ci/fmt.sh`；`cargo clippy -p traffic --all-targets -- -D warnings` | 通过 / exit 0 |
| `feat/e11-watch-w6@f79384e`（W6，基于 `5c86ad8`） | `cargo test -p traffic` | 27 lib + 3 CLI + 6 watch_cli + 20 web = 56 passed，0 failed |
| W6 | `bash scripts/ci/fmt.sh`；`cargo clippy -p traffic --all-targets -- -D warnings`；`cargo build -p traffic` | exit 0 / exit 0 / 通过 |
| 回归 | `git diff` 检查 | 未改 `probe-common`/`probe-ebpf`/agent/`control-center`/`chain-check.sh`/E10 门禁包源；CSV 列序与 ABI 未变 |

未运行项：全仓 `cargo xtask test --layer l0`（该命令会连带构建 probe 的嵌入式 eBPF 对象；本阶段各 WP 分支按仓库分支规则在独立 worktree 验证，未合并到同一棵工作树，`cargo test -p traffic` 已覆盖 traffic 的 L0 库测试与 CLI/接口测试；全仓门禁由 PR CI 与合并后流程执行）。时序/性能断言未进入任何 CI 阻断路径。

## 4. W4 — AF_PACKET 原始发送、多线程与批量发送

### 4.1 实现（`traffic/src/send/raw.rs`、`send/run.rs`、`send/mod.rs`、`model.rs`、`scenario.rs`、`schedule.rs`、`stats.rs`、`main.rs`）

- `AF_PACKET` + `SOCK_RAW`，`sockaddr_ll` 绑定目标接口 ifindex；用 `sendmmsg`（`mmsghdr`）按批发送。未使用 `PACKET_TX_RING`。
- 错误分类与诊断：无 `CAP_NET_RAW`/权限不足、接口不存在（`ENODEV`/`ENXIO`）、syscall 失败均带接口名与动作上下文报错（`open_error`、`missing_interface_is_not_found`、`loopback_open_succeeds_or_reports_privilege`、`open_rejects_nul_name`）。批量结果区分发送成功、短发送（`short_send`）、可重试 `would_block`（`EAGAIN`/`EINTR`）、可恢复错误（如 `ENOBUFS`，带退避并在统计中保留逐线程错误文本）与不可恢复错误（`failed`/`send_err`）。
- 安全：crate 级 `#![deny(unsafe_code)]`，仅 `send/raw.rs` 允许 `unsafe`；8 个 `unsafe` 块（`if_nametoindex`、`socket`、`OwnedFd::from_raw_fd`、`zeroed`、`bind`、`sendmmsg` 等）每处都有 `// SAFETY:` 说明。
- `--threads N`：每个 worker 拥有独立 `Sender`（`RawSender` 持有自己的 fd，线程退出时随 `OwnedFd` 关闭）；5-tuple 空间按 `Scenario::partitioned` 在 `slice_span` 上确定切分，线程间不重叠（`two_threads_split_profile_weights`）；全局目标速率按确定规则拆分（`split_rate_is_deterministic_and_exact`、`split_count_matches_rate_rule`），余数处理有单测；汇总统计可解释每线程发送数与错误数（`four_threads_count_sums_to_sent`）；`pause`/`resume`/`rate N`/`stop` 与既有调度器共用控制状态（`control_transitions`、`sync_mirrors_state_and_split_rate`）；计划结束后排空待发队列，部分发送/失败/短发送不重复计数（`partial_batch_is_retried`、`short_send_is_counted_and_fails`、`fatal_partial_drops_pending_and_fails`、`single_thread_count_and_error_accounting`、`pending_queue_overflow_counts_dropped_frames`）。
- 统计不变量（测试与实测均验证）：`sent = Σ threads[i].sent`；`failed = Σ threads[i].failed`（帧数）；`errors.*` 计数系统调用错误。

### 4.2 测试（W4 相关 27 lib + 3 CLI）

除 W1–W3 已有的 `gt01`–`gt10` 外，W4 新增：`split_rate_is_deterministic_and_exact`、`split_count_matches_rate_rule`、`errno_classification`、`open_rejects_nul_name`、`missing_interface_is_not_found`、`loopback_open_succeeds_or_reports_privilege`、`single_thread_count_and_error_accounting`、`fatal_partial_drops_pending_and_fails`、`partial_batch_is_retried`、`short_send_is_counted_and_fails`、`four_threads_count_sums_to_sent`、`two_threads_split_profile_weights`、`pending_queue_overflow_counts_dropped_frames`、`control_transitions`、`sync_mirrors_state_and_split_rate` 等。

### 4.3 veth 10k pps 对账（Σcount == sent）

隔离环境：`aya-dev` 内创建 veth 对（发送端 `e11tx*`，接收端 `e11rx*` 挂 probe 的 XDP，`XdpMode::default()` 在 veth 上为 generic/SKB XDP），probe `--window-ms 1000 --grace-ms 500 --scan-ms 200`，traffic `send --raw --iface <tx> --pps 10000 --secs 10`。

| run | 场景 / 线程 | 目标 | sent / planned | pps_avg（偏差） | errors (send_err/would_block/short_send/load_err) | failed | probe Σcount | `ip -s` TX=RX 包 | probe sample_failed / kernel_dropped / agg_overflow；CSV `sample_dropped` | 结论 |
|---|---|---|---|---|---|---|---|---|---|---|
| `w4-10k-t1` | perf-10k，1 线程，10 s | 10,000 pps | 100,000 / 100,000 | 9,999.888（−0.00%） | 0/0/0/0 | 0 | 100,000 | 100,000 = 100,000 | 0/0/0；0 | **通过，三方相等** |
| `w4-10k-t4` | perf-10k-t4，4 线程，10 s | 10,000 pps | 100,000 / 100,000 | 9,999.904（−0.00%） | 0/0/0/0 | 0 | 100,000 | 100,000 = 100,000 | 0/0/0；0 | **通过，三方相等**；4×(target 2500, sent 25000, errors 0) |

结论：两轮均 `Σcount == sent == ip TX == ip RX`，`send_err=0`，无丢帧；每线程发送数确定性拆分且合计等于 `sent`。

### 4.4 单线程 vs 四线程线性度

场景 `perf-10k-t4.toml`，目标 1,000,000 pps（工具 `MAX_RATE` 上限），预热 2 s，再连续 2 次 × 5 s，probe 附加在接收端。

| run | 线程 | secs | sent / planned | 实测 pps_avg（偏差） | t_ms | send_err / would_block / failed | tx dropped | 说明 |
|---|---|---|---|---|---|---|---|---|
| `w4-linear-warmup-t1` | 1 | 2 | 2,000,000 / 2,000,000 | 437,874.20（−56.21%） | 4,567 | 0/0/0 | 0 | 已饱和，无错误 |
| `w4-linear-t1-a` | 1 | 5 | 5,000,000 / 5,000,000 | 450,736.86（−54.93%） | 11,092 | 0/0/0 | 0 | 已饱和，无错误 |
| `w4-linear-t1-b` | 1 | 5 | 5,000,000 / 5,000,000 | 445,291.84（−55.47%） | 11,228 | 0/0/0 | 0 | 已饱和，无错误 |
| `w4-linear-warmup-t4` | 4 | 2 | 1,228,285 / 2,000,000（failed 771,715） | 606,069.87（−39.39%） | 2,026 | 7,191 / 848 / 771,715 | 13,750 | ENOBUFS `thread 1: No buffer space available (os error 105)` |
| `w4-linear-t4-a` | 4 | 5 | 3,062,765 / 5,000,000（failed 1,937,235） | 610,423.23（−38.96%） | 5,017 | 17,942 / 2,072 / 1,937,235 | 34,100 | ENOBUFS；`pps_1s_last` 1,466,826 |
| `w4-linear-t4-b` | 4 | 5 | 3,019,798 / 5,000,000（failed 1,980,202） | 601,705.81（−39.83%） | 5,018 | 18,040 / 1,989 / 1,980,202 | 34,518 | ENOBUFS |

- 4T/1T ≈ 1.35×，**未达 3×**。
- 饱和证据：probe 附加时 1T 在 ~45 万 pps 触顶（veth 是单队列，generic XDP + probe 采集是瓶颈）；不挂 probe 时单线程可到约 100 万 pps 的速率上限，四线程没有提升空间；四线程在 1M 目标下与 probe 竞争产生 ENOBUFS 瞬时发送错误。
- 按任务允许的"准确的环境饱和证据"路径记录；不声称线性度达标。
- 观测：1T @1M 的 `--secs 5` 两轮都把计划内 5,000,000 帧发完，墙钟约 11.1 s（`pps_avg` 按 sent/t_ms 计）；4T 两轮在 ~5 s 结束、未发满计划。原始记录见各 run 的 `traffic.log`/`summary.txt`。

## 5. W5 — classic pcap 回放（PR #67）

### 5.1 实现（`traffic/src/pcap.rs`、`replay.rs`、`main.rs` `replay` 子命令、`tests/cli.rs`）

- 只支持 classic pcap（`pcapng` 与非 `LINKTYPE_ETHERNET` 明确拒绝）。四类 magic：微秒 `a1b2c3d4` / `d4c3b2a1`、纳秒 `a1b23c4d` / `4d3cb2a1`，两种字节序均可读。
- 全局头与 packet record 长度校验；截断文件、坏 magic、非法/越界长度安全拒绝（保留原始帧并计入 truncated/skipped，报错带 record 序号与偏移）。
- 流式逐包读取（默认）与 preload 模式（`--preload`，内存上限默认 64 MiB，`--preload-max-bytes` 可调，超限拒绝）。
- 帧解码复用 W1 帧构建/解析（`frame.rs`）与 W4 `Sender`/`Clock` 抽象，没有复制发送实现。
- 时间语义：`--speed X` 按原始间隔缩放（X>1 加速）、`--rate N` 忽略原时间戳按 N pps 调度、二者互斥、默认 `--speed 1`；loop 时末包→下一轮首包间隔置零、时间基正确回绕；换算为整数微秒/纳秒的纯函数，测试不依赖 wall-clock sleep。
- 统计：`planned/sent/skipped/failed/loops/eof/truncated`、`skipped_reasons`、`count_hit` 等进入 NDJSON `replay.*` 字段；`--stats` 仅 `ndjson`。

### 5.2 测试与结果（GT-07 / GT-08）

`cargo test -p traffic` → 57 lib + 4 CLI 全过。GT-07（10 条）：`gt07_all_magics_byte_orders_and_resolutions`、`gt07_timestamp_resolution_conversion`、`gt07_rejects_bad_global_header`、`gt07_rejects_bad_record_headers_and_lengths`、`gt07_truncated_frames_are_kept_as_is`、`gt07_valid_fixture_counts_match_file`、`gt07_preload_enforces_memory_cap`、`gt07_streams_without_reading_ahead_and_handles_short_reads`、`gt07_replay_fixture_counts_skip_and_truncated`、`gt07_replay_short_frame_skip_reason`。GT-08（10 条）：`gt08_speed_table`、`gt08_rate_table`、`gt08_speed_parsing`、`gt08_rounding_is_cumulative_without_drift`、`gt08_loop_rebases_time_base`、`gt08_out_of_order_and_skipped_records`、`gt08_replay_speed_deadlines`、`gt08_replay_rate_deadlines_and_skips`、`gt08_replay_rate_loop_continues_spacing`、`gt08_replay_loop_zero_gap_between_last_and_first`。全部通过；GT-08 计算表覆盖边界与舍入，算术误差为 0。

CLI 验证（临时 pcap：4 条记录 = 2 条 IP + 1 条非 IP + 1 条截断）：
- `traffic replay /tmp/w5-demo.pcap --dry-run --speed 2` → exit 0，stderr `replay: planned=4 sent=3 skipped=1 failed=0 loops=0 eof=true truncated=1`；NDJSON 末行含 `run.mode="replay"`、`run.speed=2.0`、`replay.eof=true`、`replay.truncated=1`、`replay.skipped_reasons={"unsupported or truncated IP header":1}`。
- `traffic replay /tmp/w5-demo.pcap --dry-run --rate 1000 --loop --count 3 --send-non-ip` → exit 0，`run.target_pps=1000`、`sent=3`、`count_hit=true`、`eof=false`。
- 坏文件退出码（`w5_cli_replay_dry_run_and_errors` 覆盖）：坏 magic / linktype 101 / 第 2 条记录截断（报 `record 2`、`offset 82`）→ exit 1；缺文件 → exit 1；`--preload --preload-max-bytes 10` 超上限 → exit 2；`--loop` 无 `--secs`/`--count` → exit 2；`--speed`+`--rate` 互斥 → exit 2；`--speed 0` → exit 2；无 `--iface` 的真实发送路径 → exit 2。
- 包数/跳过数与文件一致由 `gt07_valid_fixture_counts_match_file` 与 `gt07_replay_fixture_counts_skip_and_truncated` 断言。

未验证/限制：真实 veth 上的 pcap 回放未运行（仅 dry-run 与假 `Sender` 单测；真实 `--iface` 路径复用 W4 `RawSender`）；`--speed` 下 `--loop` 要求文件时间戳前进（零时长拒绝）；`--loop` 必须配 `--secs`/`--count`；`--count` 只计实际待发帧（跳过帧不计）；不实现 pcapng。

## 6. W6 — 本地只读观测台（PR #68）

### 6.1 实现（`traffic/src/web/mod.rs`、`web/index.html`、`tests/web.rs`、`tests/watch_cli.rs`、`main.rs` `watch` 子命令）

- 手写最小 HTTP/1.1 服务（纯 `std`，无新依赖，无 web framework），只监听 IPv4 回环 `127.0.0.1`；`--listen 0.0.0.0`、`:port` 以外的非回环地址在参数解析阶段拒绝并以 exit 2 退出；端口为 0 时自动分配并打印一次可访问 URL（URL 不含 token）。
- 路由：`GET /`（内嵌单文件 HTML/CSS/JS，无 CDN/外部字体/外部脚本/网络资源，CSP `default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'`）、`GET /events`（SSE）、`GET /state.json`（只读状态）；仅 `GET`，无任何写/控制/文件写入端点（`POST` → 405 `Allow: GET`）。
- 页面四区：总览（目标/实际 pps、线程、错误、运行时长、暂停状态）、profile 计数与权重达成、对账结果与缺失键计数、场景/seed/pcap/速率模式摘要与最近事件；兼容 W2 NDJSON 行与 W4 新增的 `threads`/`paused`/`errors.short_send`，可选顶层 `verify`/`probe` 对象用于对账展示。页面用 `fetch('/events', {Authorization})` + `ReadableStream` 读取 SSE，处理断线与重连，token 由页面密码框采集后放在 `Authorization` 头，不落 URL、不进日志。
- SSE 与重放：首个事件为完整状态快照，随后增量；事件单调有序、无重复无缺口；支持 `Last-Event-ID` 重连重放（有界重放缓冲，未知/过期 id 回退当前快照），EOF 时发送 `event: farewell`。
- token 与安全：viewer/operator token 区分（两者均可读，当前只读；至少配置其一；两者必须不同；token 可来自 `--token`/`--token-file`/`--operator-token`/`--operator-token-file`/环境变量 `TRAFFIC_WATCH_TOKEN`/`TRAFFIC_WATCH_OPERATOR_TOKEN`/stdin，按 ADR-0018 不写日志、不进 URL）；比较使用常量时间比较（对两角色都完整比较，无早退）；`Host` 必须命中回环白名单且端口精确匹配，否则 403；`Origin` 存在时必须精确同源，否则 403；无效/缺失 token 返回 401（`GET /state.json` 与 `/events` 均不建立订阅）；所有响应带安全头（`X-Content-Type-Options`、`Cache-Control: no-store`、`Referrer-Policy: no-referrer`、`X-Frame-Options: DENY` 等，无 `Set-Cookie`）。
- 状态数值保持原文：hub 保存原始 NDJSON 行文本，`/state.json` 与 SSE `data`（含 `Last-Event-ID` 重放）直接输出原文，避免 JSON 浮点 parse→serialize 的 1 ULP 改写（`f79384e` 修复，见 6.3）。

### 6.2 测试与结果（GT-11 / GT-12）

`cargo test -p traffic` → 56 条全过（27 lib + 3 CLI + 6 `tests/watch_cli.rs` + 20 `tests/web.rs`）。GT-11/GT-12 用接口级注入（直接构造请求/流，不打开真实监听端口、不用固定 sleep）：

- GT-11（`tests/web.rs`）：`gt11_fresh_connection_first_event_is_latest_full_state_then_increments`、`gt11_live_events_are_ordered_without_duplicates_or_gaps`、`gt11_disconnect_and_reconnect_with_last_event_id_has_no_duplicates_or_gaps`、`gt11_replay_is_bounded_and_unknown_ids_fall_back_to_snapshot`、`gt11_event_wire_format_and_farewell_payload`、`gt11_feed_ndjson_streams_increments_live_then_sends_farewell`、`gt11_feed_reason_follows_final_stopped_runtime_error_and_eof`、`gt11_feed_read_error_finishes_hub_with_io_error`。
- GT-12（`tests/web.rs` + `tests/watch_cli.rs`）：`gt12_state_json_requires_a_valid_viewer_or_operator_token`、`gt12_events_requires_a_valid_token_and_registers_no_subscriber_on_401`、`gt12_host_header_is_whitelisted_to_loopback_and_exact_port`、`gt12_origin_must_be_exact_same_origin_when_present`、`gt12_only_get_is_allowed_and_there_are_no_write_endpoints`、`gt12_security_headers_on_every_response_class`、`gt12_request_parser_rejects_malformed_requests`、`gt12_page_is_self_contained_offline_and_read_only`、`gt12_token_config_validation_roles_and_secret_hygiene`、`gt12_listen_address_must_be_ipv4_loopback`、`gt12_state_semantics_keep_w2_rows_and_w4_additive_fields_intact`、`gt12_feed_serves_original_ndjson_text_without_float_rewriting`；`gt12_watch_rejects_non_loopback_listen_addresses`（含 `0.0.0.0` 被拒绝并 exit 2）、`gt12_watch_requires_distinct_valid_tokens`、`gt12_watch_accepts_distinct_viewer_and_operator_tokens`、`gt12_watch_help_never_reveals_token_values`、`gt12_watch_reads_role_tokens_from_files`、`gt12_watch_reads_one_token_from_stdin`。

接口级测试覆盖 token、Host、Origin、403/401、禁止写端点与 `0.0.0.0` 拒绝。

### 6.3 真实运行核对与页面人工验证

真实 `traffic watch`（一次性演示 token，127.0.0.1）启动后（stdout 仅打印一次 URL，URL 不带 token）：

| 请求 | 结果 |
|---|---|
| `GET /` | 200 `text/html; charset=utf-8` + CSP/`nosniff`/`no-store`/`no-referrer`/`DENY` 头，无 `Set-Cookie` |
| `GET /state.json` 无 token / 错 token / `?token=` 查询参数 | 均 401 `{"error":"missing or invalid token"}` |
| `GET /state.json` + `Authorization: Bearer <viewer>` | 200，最新完整状态 JSON；`X-Watch-Token: <operator>` 同样 200 |
| `Host: evil.example:18765` / `Origin: http://evil.example` | 403 / 403 |
| `Origin: http://127.0.0.1:18765`（同源） | 200 |
| `POST /state.json` / `GET /nope` | 405（`Allow: GET`）/ 404 |
| `GET /events` 无 token | 401（不建立流） |
| `GET /events` 首次连接 | `event: state` / `id: 1` / 完整 JSON |
| `GET /events` + `Last-Event-ID: 1` | 仅重放 `event: farewell`，无重复 |
| stdin 实时流（`traffic watch --state -`） | `event: state id: 1` → `event: state id: 2` → `event: farewell` |

页面人工检查：用 host-network 的 headless Chromium 容器 + CDP 打开真实 `traffic watch` 页面，在密码输入框输入 viewer token 并连接；页面通过 `fetch('/events', {Authorization})` + `ReadableStream` 渲染。四块均正常渲染：总览（target 10000 / pps_1s 9987 / t_ms 12500 / run.threads 2 / paused=false / final=true / errors 含 short_send=5 / 逐线程 2 行）、profile（3 行权重 50/30/20%，达成率 100%）、对账（verify state=pass，delta_keys=0；probe available=true，agg_rows=42，sum_count=125000）、上下文（mode/scenario/seed=42/pcap 与 speed 未提供 + 最近事件）。截图与页面文本保存在临时区 `D:\repos\rust\eBPF\.tmp\watch-demo\w6.png`（1440×1650，251,981 字节）与 `page-text.txt`，**未提交进仓库**。限制：仅在 Chromium 124 headless 验证，未在 Firefox/Safari/Edge 实机验证；未做长时间/多客户端 SSE 压测；非本机访问按设计不支持（远程只允许 SSH 端口转发）。

### 6.4 与 W7 数据的一致性核对

用真实 W7 运行 `w7-veth-200k-60s-t1` 的 NDJSON 末行 + `aggregates.csv`（8 行，Σcount=13,000,000，`sample_dropped` 全 0）+ `traffic verify --json`（`--window-ms 10000`，rc=3，1 个 count 差异来自 10 s 窗口相位，`skipped_tail` 已跳过，`delta_keys=1`，`failed_profiles=["udp-100b"]`）拼成顶层带 `verify`/`probe` 对象的 state，启动 `traffic watch --state … --listen 127.0.0.1:0 --token <viewer>`，用 `curl -H 'Authorization: Bearer <viewer>' .../state.json` 逐字段比对，**全部一致**：`sent=13000000`、`pps_1s=199972.37904731018`、`pps_avg=199998.02848712684`、`errors{load_err:0,send_err:0,short_send:0,would_block:0}`、`run.threads=1`、`profiles[udp-100b]`、`threads[0]`、`paused=false/final=true/stopped=false/t_ms=65000` 与 NDJSON 末行完全相同；`probe{agg_rows:8,sample_dropped_rows:0,sum_count:13000000,available:true}` 与 CSV 一致；`verify{state:"fail",delta_keys:1,failed_profiles:["udp-100b"]}` 与 verify JSON 一致；`/state.json` 正文与 state 行（去行尾换行）字节一致；SSE 快照同样保留原值。核对中发现并修复了首轮 `pps_1s` 末位 1 ULP 改写问题（`f79384e`，已加 GT-12 回归测试）。

## 7. W7 — 性能验收与三方对账（全部为 veth 数据）

### 7.1 环境结论

`aya-dev` 只有 WSL2 虚拟网卡 `eth0`（driver `tun`，无 PCI 设备）与 Docker 桥/veth，PCI 扫描无 SR-IOV/直通网卡。**物理 NIC 不可用**；本节所有测量在自建 veth 对（发送端 `e11tx*` → 接收端 `e11rx*` 挂 probe 的 generic XDP）上完成，输出统一标记 `LINK_LABEL=veth`。**W7 真机物理 NIC 验收（200k pps × 60 s）未验证。**

帧长口径：设计示例 `payload = { size = 100, kind = "seq" }`，故 100 B 为 UDP payload；以太网帧 142 B（14+20+8+100）；veth `ip -s` 字节计数为 L3 长度 128 B/帧，包计数精确，对账使用包计数。`ip -j -s link` 计数器在本环境可读（根权限），未出现"不可用"；harness 对缺失/不可解析计数输出 `unavailable`，不会写成 0。

### 7.2 测量矩阵

| run | 场景 / 线程 | 目标 | sent / planned | pps_avg（偏差） | send_err / would_block / failed | Σcount（probe CSV） | `ip -s` TX=RX 包 | sample_failed / kernel_dropped / agg_overflow；CSV `sample_dropped` | 结论 |
|---|---|---|---|---|---|---|---|---|---|
| `w7-veth-200k-60s` | perf-10k-t4，4T，60 s | 200,000 pps | 12,000,000 / 12,000,000 | 199,998.56（−0.0007%） | **13** / 0 / 0 | 12,000,000 | 12,000,000 = 12,000,000 | 0/0/0；0 | 速率与三方相等；**send_err 13 → rc=1**，ENOBUFS thread 3，tx dropped 25，61 窗 |
| `w7-veth-200k-60s-t4-retry` | perf-10k-t4，4T，60 s | 200,000 pps | 12,000,000 / 12,000,000 | 199,998.33（−0.0008%） | **22** / 0 / 0 | 12,000,000 | 12,000,000 = 12,000,000 | 0/0/0；0 | 速率与三方相等；**send_err 22**（各线程 7/1/8/6）→ rc=1，ENOBUFS thread 2，tx dropped 37，61 窗 |
| `w7-veth-200k-60s-t1` | perf-10k，**1T**，65 s，probe 窗 10 s | 200,000 pps | 13,000,000 / 13,000,000 | 199,998.03（−0.001%） | **0** / 0 / 0 | 13,000,000 | 13,000,000 = 13,000,000 | 0/0/0；0 | **PASS clean**（send_err=0，failed=0，rc=0，tx dropped 0）；8 窗：980,600（complete=1）+ 6×2,000,000（complete=1）+ 19,400（complete=0） |
| `w7-multikey-10k-60s` | perf-multikey，4T，10k pps × 60 s，probe 窗 1 s | 10,000 pps | 600,000 / 600,000 | 9,999.976（−0.00%） | **0** / 0 / 0 | 600,000 | 600,000 = 600,000 | 0/0/0；0 | **PASS clean**；61 窗，10,000 个不同 dst_port（10000–19999），381,144 聚合行；59 个满窗各 10,000 键 × 1 包 |
| `w7-multikey-10k-60s-w10` | perf-multikey，4T，10k pps × 60 s，probe 窗 **10 s** | 10,000 pps | 600,000 / 600,000 | 9,999.977（−0.00%） | **0** / 0 / 0 | 600,000 | 600,000 = 600,000 | 0/0/0；0 | **PASS clean**；7 窗：首窗 9,992 键/64,908 包（complete=1）、5 个满窗各 10,000 键/100,000 包（complete=1）、尾窗 9,728 键/35,092 包（complete=0）；69,720 聚合行 |

测量期间 `/proc/loadavg`（before → after）均低于 1.2，未并发运行构建或其他负载。

### 7.3 200k pps × 60 s 三方对账结论

- **速率**：两轮四线程与一轮单线程的 `pps_avg` 偏差均 ≤ 0.001%，远小于 2% 目标误差；`pps_1s` 末值分别为 200,013.44（4T 首轮）、199,983.94（4T retry）、199,972.38（1T）。
- **三方对账**：`traffic` 自报 `sent` = `ip -s link` TX/RX 包计数 = probe 聚合 CSV 的 `Σcount`，所有 200k 运行与 10k 多键运行均 **EQUAL**（`sent == Σcount == TX == RX`）。probe 侧 `sample_failed=0`、`kernel_dropped=0`、`agg_overflow=0`、CSV `sample_dropped` 全 0。
- **`send_err` 问题（重要）**：
  - 计划中的 4 线程命令（`--pps 200000 --secs 60 --threads 4`）两次尝试都在 1200 万帧中出现瞬时 `ENOBUFS`（`thread N: No buffer space available (os error 105)`）：分别 13 次和 22 次 `send_err`，全部被重试，`failed=0`（`attempted=sent=12,000,000`），但工具按错误策略返回 **rc=1**；发送端 `ip -s tx dropped` 分别为 25 和 37 包（probe 接收端未见丢包）。原因定位：单队列 veth + generic-XDP probe 在 200k pps 下与 4 个并发 `AF_PACKET` 发送者竞争，socket 发送缓冲瞬时耗尽。**不是统计丢失**（`Σcount == sent` 精确相等）。
  - **干净的 `send_err=0` 数据点**是 `w7-veth-200k-60s-t1`：单线程 + 65 s（probe 窗口 10 s），发送 13,000,000 帧，199,998.03 pps（−0.001%），`send_err=0`、`failed=0`、`rc=0`、tx dropped 0、sample_dropped 0、三方相等。
  - 因此严格对照计划验收条件（`--threads 4 --pps 200000 --secs 60` 且 `send_err=0`），本次 veth 结果**未完全满足**：4T 命令达到速率与精确记账但伴随瞬时发送错误；1T 65 s 满足 `send_err=0` 与速率。此项与"物理 NIC 200k×60 s 未验证"一起列为待 PO 决策项（见第 10 节），不自行判定通过。

### 7.4 多键负载（每窗口 10k 键）

- `w7-multikey-10k-60s-w10`（probe 窗 10 s，与计划"每窗口 10k 键"对齐）：10,000 个不同 `dst_port`（10000–19999）；首窗 9,992 键/64,908 包、5 个满窗各 10,000 键/100,000 包（约 10 包/键，逐键直方图 1–25，中位数 10）、尾窗 9,728 键/35,092 包；Σcount=600,000=sent=TX=RX；69,720 聚合行；`sample_dropped` 全 0。
- `w7-multikey-10k-60s`（probe 窗 1 s）：61 窗，59 个满窗各 10,000 键 × 1 包，381,144 聚合行；同样的 EQUAL 对账与零丢弃/零溢出。
- 观测现象：不完整的边界窗口被 probe 标记为 `complete=1`（1 s 窗首窗、10 s 窗首窗）或 `complete=0`（尾窗）取决于 probe 关闭窗口的时机；按原始值记录，未做修改。

### 7.5 `traffic verify` 的补充观察（非主要对账方式）

主要对账使用 `Σcount`（聚合 CSV 全部行，含不完整窗口）与 `sent`，上述所有运行均相等。`traffic verify` 需要以发送起始时刻为窗口原点，而本次 probe 在 traffic 启动前的任意时刻开始写窗口，导致相位错位：对 10 s 窗口运行返回 rc=3（`expected=600,000`，`counted=564,908`，`delta=−35,092`，跳过尾窗，16,240 个逐窗口差异）；对 1 s 窗口运行返回 rc=3（总量对平 `delta=0`，但 215,087 个逐窗口差异）；对 t1 返回 rc=3（`expected=13,000,000`，`counted=12,980,600`，`delta=−19,400`，1 个差异窗口 `1797332281743`：expected 1,000,000 / counted 980,600，`skipped_tail=1797332291743`，`rejected=0`）。原因是 traffic 启动时刻落在 probe 当前窗口中间（例如 1T 晚了约 5.1 s），verify 无法从 CSV 反推出真实发送起点；不是计数或对账逻辑错误。说明 verify 有 `--start-ms` 对齐选项（见 `traffic/README.md`），本次未强制对平；`verify` 的 JSON 仍被 W6 页面/`/state.json` 原样反映（见 6.4）。

### 7.6 与既有基线的可比性

本次之前没有可比的物理 NIC 基线；W1–W3 的 veth/回环数字与本次在场景（单键 100 B）、线程数、probe 附加方式与窗口口径上不同，不能直接横比。同口径下本次唯一的对照是 1T vs 4T（§4.4）：附加 probe 时 veth 单队列在 ~45 万 pps 饱和。真机结果需要另约物理 NIC 窗口后按同一命令矩阵重测。

## 8. W8 — 文档与证据归档

本 PR（`#69`）更新：

- `README.md`：新增 `## 开发期造流器 traffic` 定位、权限与边界、最小示例；不混入内部实现细节。
- `CONTRIBUTING.md`：新增 `### 开发期造流器 traffic` 构建/测试/命令（唯一来源，命令可复制）；链接本报告。
- `docs/README.md`：E11 索引新增本报告链接。
- `docs/backlog.md`：仅更新 E11 行状态/证据/备注（进行中，W1–W6 已实现、W7 真机未验证；PR 号与证据）。
- `verification/TEST-PLAN.md` §5.8：更新实现覆盖说明（GT-07/08 由单测覆盖，GT-11/12 由接口级测试覆盖，不打开真实监听端口），登记不代表通过，以本报告为准。
- `docs/design/traffic-generator-plan.md`、`docs/design/E11-implementation-plan.md`：只增加回链本报告，不改写为运行报告。
- `CHANGELOG.md`：`## [Unreleased]` 新增 W7/W8 条目（含 PR 号）。
- `docs/STATUS.md`：未改（按 W8 约定，合并后由状态文档触发规则处理）。
- 未提交任何 CSV、日志、性能原始产物、`target/` 或 `out/` 数据；截图与演示数据仅在 `.tmp/`。保留可复现命令与摘要（本报告、`traffic/README.md`、`.tmp` 原始记录路径）。

核对：相对链接、`git diff --check`、`git diff --cached --check`、GT 编号与支持范围（classic pcap、回环监听、无 TCP/TLS/多机）在提交前逐项检查。

## 9. DoD 核对（`docs/design/E11-implementation-plan.md` G1–G9）

| 编号 | 验收 | 状态 | 证据 / 说明 |
|---|---|---|---|
| G1 | 场景校验/预演，非法输入非零退出 | 完成 | `traffic` 单测 `gt03_validation`、`gt04_reproducible`、`gt06_udp`；实测 `send --dry-run` 输出场景/速率/线程规划，`invalid.toml` rc=2 并报行列位置 |
| G2 | 回环 UDP 与调度器，`--threads` 拆分 | 完成 | W2/W3 已并入 main；`gt01_counts`、`gt02_transitions`；`split_rate_is_deterministic_and_exact`、`split_count_matches_rate_rule` |
| G3 | W7 真机性能验收（`--threads 4 --pps 200000 --secs 60`，偏差 ≤2%，send_err=0，Σcount 对账） | **未验证（真机）/ veth 部分满足** | 无物理 NIC；veth 上速率与三方对账通过（偏差 ≤0.001%），4T 有 ENOBUFS `send_err`；1T 65 s 干净；见 §7 与 §10 |
| G4 | 回测异常/缺口（verify 对账） | 完成（W3） | `gt09_*`；本次运行中 verify 的相位偏差已记录（§7.5） |
| G5 | CSV/schema 兼容 | 完成 | 样本 7 列/聚合 16 列未变；未改 `probe`/`probe-common`/`probe-ebpf`/agent/控制面 |
| G6 | 文档、测试计划、CHANGELOG | 完成 | 本 PR；`cargo test -p traffic`、fmt、clippy 通过 |
| G7 | W6 观测台四块 + 只读 + 回环保守 | 完成 | GT-11/12 56 条测试通过；真实运行安全矩阵与页面截图（§6）；只绑 127.0.0.1、无写端点 |
| G8 | pcap 回放（GT-07/08，原时间戳/速率） | 完成 | 30 条 GT-07/08 测试通过；CLI dry-run 与坏文件退出码实测（§5）；未做 pcapng |
| G9 | 自动化测试与 CI 门禁不退化 | 完成 | `cargo test -p traffic` 全过（W4 30 / W5 61 / W6 56 条）；fmt/clippy 通过；未新增 CI 阻断 job，时序/性能断言不入 CI |

**E11 完整 DoD 判断：未满足完整 DoD。** 独立实现与自动化验收（W4 10k 对账、W5 GT-07/08、W6 GT-11/12、W8 文档）已完成并有真实结果；W7 真机物理 NIC 200k pps × 60 s 未验证，且 veth 上计划规定的 4 线程命令伴随瞬时 ENOBUFS（`send_err` 非 0），W4 四线程 ≥3× 线性度未证明（环境饱和证据）。上述项需 PO 决策或真机窗口重跑后才能关闭。

## 10. 未验证项、阻塞与待 PO 决策

1. **W7 真机物理 NIC 验收未验证（Q11 / G3）**：`aya-dev` 无物理 NIC，只有 WSL2 虚拟 `eth0` 与 veth；本次 200k pps × 60 s 全部为 veth 数据。PO 选项：接受带明确标记的 veth 证据并保留"未真机验证"，或预约物理 NIC 主机并重跑同矩阵（含 `--threads 4` / 1T 对比、三方对账、多键 10k）。
2. **W7 4 线程 `send_err=0` 条件**：计划验收命令 `--threads 4 --pps 200000 --secs 60` 在 veth 上两次均出现瞬时 ENOBUFS（13/22 次，均重试成功，`failed=0`，`Σcount == sent` 精确），工具返回 rc=1；干净 `send_err=0` 数据点为 1T 65 s（13,000,000 帧，199,998.03 pps）。PO 需决定：W7 以 1T 干净数据为主、4T 记录为竞争证据，或要求先消除 4T 的 ENOBUFS（例如更大 socket 缓冲/发送调度调整，会扩大 W4 范围）并在真机重测。
3. **W4 四线程线性度 ≥3×**：未证明；已提供饱和证据（§4.4）。按任务允许的"准确的环境饱和证据"记录，交由评审/PO 判定是否满足该条。
4. 观测台人工验证在 Chromium 124 headless 完成，截图在 `.tmp`，未提交；Firefox/Safari/Edge 未验证；W5 真实 pcap 回放在 veth 上未运行（仅 dry-run/单测）；全仓 `cargo xtask test --layer l0` 未在未合并的分支树上运行（traffic 包级测试已覆盖）。
5. 未改 `docs/STATUS.md`、未自行合并 PR、未改分支保护；W4 合并后需把 #67、#68 的 base retarget 到 `main` 再评审/合并。

## 11. E11 控制台阶段交付

| 工作包 | 提交 | 实际结果 |
|---|---|---|
| A1 | c3780e3 | 预演、目录、修订失效、不可变快照、工作区锁和配额。preview 9/9、store 4/4。 |
| A2 | 7251fa3 | 受管 UDP ready/release、pause/resume/rate/stop 回执、EOF、墙钟和尝试上限。进程 5/5。 |
| A3 | e3ff298 | 单活动运行、幂等启动、控制修订、回执查询、HTTP 权限/Origin/Host 和 SSE 快照。console_http、web、watch_cli 全过。 |
| A4 | 2592390 | 内嵌控制台页面、内存令牌、图表、历史视图和 loopback relay 入口。页面入口回归通过。 |
| B1/B2/C1/C2/C3 | 8e43d89 | 批次校验、急停清队列、预设/历史接口、verify CSV、证据清单和 classic pcap 有界时间线。evidence 2/2、batch 2/2。 |

收尾门禁在 aya-dev 的 Compose 项目 ebpf 中通过。traffic 包级测试、Clippy、nightly rustfmt、L0 和 diff 检查均通过。

相对设计的实现调整是首版控制台将 CSV 和 pcap 作为浏览器上传的字节内容处理，不接受服务器路径。pcap 预览当前返回 classic pcap 记录索引，跳过分类和浏览器拖动需要后续扩展。批次接口已提供有界校验与急停清队列，阶段自动出队和完整历史对比仍需后续迭代。

未完成验收包括 Windows 宿主浏览器经容器转发的人工实测、真实 probe 回环采集后的三方对账、批次跨阶段真实发送，以及完整的五类 verify 浏览器展示。Docker 容器内的自动化回归和离线夹具已完成，物理网卡性能项沿用原报告的未验证状态。

## 12. 复现命令与原始产物位置

以下均在 `aya-dev` 容器内执行；工具脚本在临时区（不随仓库提交），可按本报告参数重建：

```bash
# veth 环境（W4/W7）：发送端 tx、接收端 rx 挂 probe；场景文件来自 .tmp/e11-perf/
ip link add e11tx0 type veth peer name e11rx0
ip link set e11tx0 address 02:00:00:00:00:02; ip link set e11rx0 address 02:00:00:00:00:01
ip link set e11tx0 up; ip link set e11rx0 up

# probe 接收端（generic XDP）
RUST_LOG=info PROBE=/workspace/.tmp/e11-perf/target/debug/probe
"$PROBE" --iface e11rx0 --out samples.csv --agg-out aggregates.csv --window-ms 1000 --grace-ms 500 --scan-ms 200 &
# 等待日志 "attached XDP program to 'e11rx0'"

# W4 10k 对账（1T；4T 用 perf-10k-t4.toml 与 --threads 4）
TRAFFIC=/workspace/.tmp/e11-perf/wt-raw-target/release/traffic
"$TRAFFIC" send --scenario /workspace/.tmp/e11-perf/perf-10k.toml --raw --iface e11tx0 \
    --pps 10000 --secs 10 --threads 1 --stats ndjson > traffic.log
# 停止 probe（SIGTERM）后读取 stats: 行与 CSV；再执行 ip -j -s link show dev e11tx0 / e11rx0

# W7 200k × 60 s（4T 与 1T/65s）与多键 10k（w10/1s 窗口）用 run_case.sh 包装：
#   SCENARIO=perf-10k.toml     RUN=... send ... --pps 200000 --secs 60 --threads 4   # veth
#   SCENARIO=perf-10k.toml     RUN=... send ... --pps 200000 --secs 65 --threads 1   # veth
#   SCENARIO=perf-multikey.toml RUN=... send ... --pps 10000  --secs 60 --threads 4   # veth，probe window 1000/10000 ms
# 每个 run 的 summary.txt 给出 sent / Σcount / ip 计数 / sample_dropped 与 EQUAL 判定；
# 原始 CSV、NDJSON、probe.log、traffic.log、env.txt、binaries.sha256 均在 .tmp/e11-perf/runs/<run>/。
```

原始产物（未提交，保留在本机临时区）：

- W4/W7：`D:\repos\rust\eBPF\.tmp\e11-perf\runs\<run>\`（`w4-10k-t1`、`w4-10k-t4`、`w4-linear-*`、`w7-veth-200k-60s`、`w7-veth-200k-60s-t1`、`w7-veth-200k-60s-t4-retry`、`w7-multikey-10k-60s`、`w7-multikey-10k-60s-w10`）；环境与 harness 说明 `W7-ENV-HARNESS.md`、汇总 `W7-RESULTS.md`。
- W6：截图 `D:\repos\rust\eBPF\.tmp\watch-demo\w6.png`、`page-text.txt`、W7 字段核对文件 `w7/state.ndjson`、`w7/state-http.json`、`w7/verify.json`。
- 这些位置可复现本报告数字；仓库只保留可复现命令和本报告摘要。
