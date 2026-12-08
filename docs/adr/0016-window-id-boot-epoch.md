# ADR-0016 窗口身份：window_id 编码 boot epoch

> 状态：已接受
> 日期：2026-12-08
> 决策者：Train0 团队
> 影响面：`agent/src/epoch.rs`、`agent/src/bin/probe-agent.rs`、`agent/src/spool.rs`、报告协议 §5.5.1、control-center 游标/保留查询

## 背景

- E8-1/E8-2 的 `window_id` 直接用内核单调窗口号 `mono_window`（自 attach 起的 1s 计数）。宿主或 agent 重启后，单调时钟从 0 重新计数，同一个 `mono_window` 会在重启前后重复，控制面主键 `(agent_id, window_id)` 因此无法区分两次启动，补发/重放会互相覆盖。
- 报告协议已经要求「窗口必须可排序、重启后可继续补发、控制面能识别遗留窗口」，但窗口身份本身没有承载「第几次启动」。
- 早期方案是取 `boot_id[:6]` 拼进窗口号；但 `boot_id` 是契约里的固定 64-bit 随机值（`docs/Control-Agent-API-v1.md:515`），截 6 字节会引入碰撞，而 64-bit 本身又塞不进窗口号剩余 40 bit。需要把「启动身份」做成有明确语义、可自增的 epoch，而不是随机散列。

## 决策

**一句话**：窗口身份由 `(boot_epoch, mono_window)` 唯一确定，编码为 `window_id = (boot_epoch << 40) | mono_window`（`mono_window < 2^40`，`boot_epoch ∈ 1..=2^23-1`）；`boot_epoch` 由 `<state-dir>/epoch.json` 原子持久化，启动时按规则自增或复用，本地无状态且无 spool 且离线时宁可不报（fail-closed）也不猜。

1. **编码**：`window_id: u64 = (boot_epoch << 40) | mono_window`；`boot_epoch` 占 24 bit、必须 ≥ 1 且 ≤ `2^23-1`，`mono_window` 必须 < `2^40`。`(0, mono)` 保留给历史兼容窗口（epoch = 0，见条款 5），不得为新窗口生成。实现见 `agent/src/epoch.rs:32-46`。
2. **启动规则**：每次启动读 `<state-dir>/epoch.json`。若当前 `os_boot_id`（非空）与 `machine_id` 都与持久化状态一致（同一次开机、同一台机器），**直接复用**该 epoch，无需网络也能安全续传；否则取所有可用提示的最大值再加一：`max(state.epoch, cursor>>40, spool_max_epoch) + 1`（有 cursor 但无 state 也从 1 起）。一个提示都没有 → `NoStateNoCursor` fail-closed；`base >= MAX_EPOCH` → `Exhausted` 拒绝启动。`epoch.json` 与 spool 目录分离（默认 `/var/lib/probe-agent/epoch.json`，`--state-dir` 可覆盖），清空 spool 不会重置 epoch。
3. **原子写入**：`epoch.json` 先写临时文件 + fsync，再 rename，再 fsync 目录；写入失败视为致命错误，agent 不启动上报（`agent/src/epoch.rs:204-223`）。读取失败/解析失败按「无状态」处理，不复用未经验证的旧值。
4. **fail-closed**：既无本地 state、也无 `GetCursor` 游标、spool 里也没有带 epoch 的窗口时，没有任何提示能推出安全 epoch，禁止自增/猜测，直接 `NoStateNoCursor` 失败；只要 cursor（含 0）/state/spool 三者有任一提示，就按 `max(...)+1` 继续。
5. **遗留窗口（epoch = 0）**：升级前写入的 spool header 没有 epoch，其 `window_id` 是裸 `mono_window`（< 2^40）。扫描时按 `--spool-legacy` 决定：`claim`（默认）= 认可 `1 <= window_id <= 2^40-1` 的窗口按原值继续发送（不重写成当前 epoch，控制面按该 `window_id` 入库，过旧时会被 `window_too_old` 拒绝，属正常），`window_id == 0` 或 ≥ 2^40 仍隔离；`quarantine` = 全部移入 `<spool-dir>/quarantine/` 不发送。已带 epoch 的窗口若 epoch 大于当前（来自更晚启动）或 boot hash 不符 → 一律 quarantine，绝不改写成当前 epoch。
6. **上行与重启语义**：控制面不解析 epoch 语义，只把 `window_id` 当不透明可排序主键；`window_too_old` 由服务端按窗口时间与游标判定（`docs/Control-Agent-API-v1.md:552`），agent 收到后丢弃该窗口并前进游标，不在本地推算「哪些窗口过期」。
7. **控制面配套（窗口号不溢出）**：`window_id` 高 24 bit 非零后，控制面任何「最近 N 个窗口」的整数比较都必须防溢出；`ReportRepository` 的保留下限用 `cursor > 1000 ? cursor - 1000 : 0L` 计算，禁止直接 `cursor - retention`（`control-center/app/src/main/java/dev/train0/cc/control/repo/ReportRepository.java:73-81`）。

## 替代方案与被否原因

- **A. 继续用裸 `mono_window`，重启后由控制面去重/加启动序号**：控制面看不到启动边界，只能按到达顺序猜；同一 `window_id` 的两次启动数据会互相覆盖，无法区分「重复上报」和「新窗口」。否。
- **B. 用墙钟时间生成 `window_id`（如 epoch 秒）**：NTP 回拨/跳变会造成乱序与碰撞；离线机器无法拿到可靠时间。否。
- **C. 取 `boot_id[:6]` 作为 epoch**：随机 6 字节有碰撞风险，且与契约里 `boot_id` 只用于观测的定位冲突（上行契约明确 `boot_id` 不在窗口号里）。否。
- **D. 把 epoch 状态存在 spool 目录内**：清 spool（运维/升级）会重置 epoch，等于回到 A 的碰撞问题；且 spool 是数据面、epoch 是身份，两者生命周期不同。否。
- **E. 由控制面分配 epoch**：需要一次「分配」往返，离线启动无法完成，违背「先本地记好再补发」。否。

## 后果

- 正面：`window_id` 全局单调可排序；重启前后窗口不再碰撞；补发、`GetCursor` 对账、`window_too_old` 判定都有确定语义；控制面/agent 可各自独立升级。
- 负面/代价：`window_id` 从「1 秒计数」变成「24 bit epoch + 40 bit 计数」，任何把它当 32-bit 或当时间用的代码都会错，需要全链路回归；`epoch.json` 写失败会阻塞上报，运维需要 `--state-dir` 备份；历史 epoch = 0 窗口需要一次性 claim/quarantine 决策。
- 配套：`epoch.json` 与 `applied.json`、`spool/` 同目录，备份 state-dir 即可迁移；E10 真机重启验收必须覆盖 epoch 提升；`--spool-legacy` 升级后按默认 `claim` 处理一次。

## 证据

- 编码/上限/字段位：`agent/src/epoch.rs:32-63`
- `epoch.json` 读取/校验/原子写：`agent/src/epoch.rs:144-223`
- 启动解析与 fail-closed：`agent/src/epoch.rs:268-340`
- 启动顺序（读 state → resolve → 写回）：`agent/src/bin/probe-agent.rs:726-790`
- 遗留窗口 claim/quarantine：`agent/src/spool.rs:975-1000`
- 协议定位：`docs/Control-Agent-API-v1.md:515`（`boot_id` 随机且不入窗口号）、`:552`（`window_too_old` 防御）、`:559-567`（§5.5.1 窗口号/epoch 规则）
- 控制面防溢出保留：`control-center/app/src/main/java/dev/train0/cc/control/repo/ReportRepository.java:73-81`
- 集成测试：`agent/tests/boot_epoch.rs`（遗留 claim/quarantine、跨 boot 隔离、无 state 且无游标 fail-closed）
- 合入记录：PR #19（commit `19fc198`）

## 关联

- 计划：`docs/design/E8-sample-reporting-plan.md` §3 D9、§6.4
- 上行契约：`docs/Control-Agent-API-v1.md` §5.5.1
- 相邻 ADR：ADR-0017（spool 溢出策略，窗口墓碑的 `window_id` 同样是本编码）
