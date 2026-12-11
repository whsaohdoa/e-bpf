# ADR-0014 数据面与造流：同 Pod 同 netns veth 对，造流复用 xtask send

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：已接受
- 日期：2026-12-01
- 决策者：Train0 团队
- 影响面：`control-center/deploy/k3d/k8s/80-agent-pod.yaml`、
  `control-center/scripts/chain-check.sh` / `chain-faildump.sh`、`probe/Dockerfile.agent` 内的 `xtask`
## 背景（为什么现在必须有决定）

“真机链路”要证明的是：包真的经过 XDP、窗口真的关闭、`WindowReport` 真的经 gRPC 落进
`control.report_window` / `control.report` / `control.report_sample`。需要一个**确定性**的包源
和一个**可判定**的拓扑，否则 chain-check 只能验“握手成功”，像 E8 的 `k3d-agent-check.sh` 那样停在
边界（`control-center/scripts/k3d-agent-check.sh:82-123`）。

现有可复用件：`cargo xtask send --iface IF --count N --only accept|reject`（`xtask/src/main.rs:473-498`）
与固定帧 `probe/tests/fixtures/frames/index.tsv`（E-03 已证“9 收 7 拒”）。设计输入见
`docs/design/E10-environment-and-harness.md:232-288`（设计 C）；逐文件改动见
`docs/design/E10-implementation-plan.md:62-74`（§3.2 W3）。
## 决策（一句话 + 3–6 条具体条款，可判定）

一句话：数据面用 C-1（同 Pod 同 netns 的 `veth1a`/`veth1b` 对），造流复用 `xtask send`（D3，
`xtask` 打进 agent 镜像），断言只覆盖“样本入库 + 引用完整性 + 幂等”（D8）。

1. **拓扑 C-1 为门禁形态**：initContainer 在 Pod 网络命名空间内建 veth 对；agent 挂 `veth1a`，
   `load` 容器（同镜像、`sleep infinity`、与 agent 同 netns）从 `veth1b` 发包。C-2（跨 netns
   转发）仅作 spike 演示，C-3（hostNetwork + 节点 veth）留给 Train 1 真机；**不碰节点网络**。
   检查点：Pod 内 `bpftool net` 在 `veth1a` 上有 XDP；发包后 `veth1b` 的 TX 计数增长。
2. **造流器 D3**：复用 `cargo xtask send`，镜像里带 `/usr/local/bin/xtask`，语义与 E-03 同
   （同一份帧、同一份期望）；不引入 tcpreplay。检查点：`kubectl exec -c load -- xtask send
   --iface veth1b --count 100 --only accept` 退出 0。
3. **断言口径 D8**：`chain-check.sh` 五步——等 Pod Ready → 造流 → 30s 轮询三表计数
   （`report_window ≥1`、`report ≥1`、`report_sample ≥1`）→ `report_sample.(window_id,key_hash)`
   ⊆ `report` 的引用完整性 0 行违规 → 再发一批断言“窗口继续递增且不重复旧窗口”。
   **不**断言 `truncated`/`sample_dropped`（归 E8-2/3/5）。检查点：输出
   `PASS report_window=N report=M report_sample=K`。
4. **失败证据落盘**：失败调 `chain-faildump.sh` 落 `out/ci/chain/<ts>/`（describe、agent/cc-control
   日志、三表快照、Pod yaml），CI 的 L3 用 `actions/upload-artifact` 原样收走。
   检查点：人为让断言失败时该目录有证据文件。
5. **先发包再查库**：Pod Ready 不代表已上报（`probe-agent` 启动即 bootstrap → connect →
   `AgentLoop::run`，设计 §4.4），所以禁止只等 Ready 就查库；轮询上限 30s，覆盖窗口关闭 +
   上报延迟（S5 验证）。检查点：空跑 `chain-check.sh` 不产生假 PASS（先发包是固定步骤）。
6. **与 E8 边界验收解耦**：`k3d-agent-check.sh` 的 5 条不动，新增第 6 条“Pod 存在则跑
   `chain-check.sh`，不存在则 SKIP”，让 E8 的边界验收仍可单独跑。检查点：没有 agent Pod 时
   `k3d-agent-check.sh` 仍全绿且打印 SKIP。
## 替代方案与被否原因（≥1 条，写清代价）

- **C-2（`veth1b` 移进 load 进程自有 netns）**：更接近真实链路，但要在 Pod 内建 netns 与转发，
  复杂度高、CI 稳定性下降；作为 spike 演示即可，不做门禁。
- **C-3（hostNetwork + 节点侧 veth）**：最接近真机，但污染节点、与 k3d 网络和 netpol 交互复杂，
  CI 不可重复；留给 Train 1。
- **tcpreplay 回放 pcap**：引入外部依赖与时间不确定性，且与 E-03 的“同一份帧、同一份期望”
  语义脱节。
- **断言 `truncated`/`sample_dropped`**：E10 范围内两者仍恒 false（`agent/src/report.rs:176`），
  断言它们等于给未来 E8 切片埋假失败；D8 明确不做。
## 后果（正面/负面/需要配套的动作）

正面：拓扑与 `probe` 现有 e2e（E-01…E-07）完全同构，帧语义可复用；不依赖节点网络，CI 可行；
断言直指“入库”而非“握手”。

负面：包不出 Pod，“真实性”有限（节点/物理网卡留给 Train 1）；C-1 的 veth 由 initContainer
创建，Pod 重建要重跑 init（幂等）；`report_sample` 的引用完整性依赖 E8-1 已合并。

配套动作：`xtask` 进 agent 镜像（ADR-0013 决策 1）；`chain-check.sh` 成为 C 的唯一入口并进
`verification/TEST-PLAN.md` E10-3；失败证据路径对齐 `.github/workflows/chain.yml` L3 的 artifact。
## 证据（file:line 列表，路径相对仓库根 probe/）

- `docs/design/E10-environment-and-harness.md:232-288`：C-1/C-2/C-3 候选、D3/D4/D8 决策、断言五步。
- `docs/design/E10-implementation-plan.md:62-74`：W3 的 `chain-check.sh`/`chain-faildump.sh` 验收。
- `docs/design/E10-environment-and-harness.md:279-282`：窗口/flush/scan 参数与 30s 轮询上限。
- `xtask/src/main.rs:473-498`：`send` 子命令与 `--iface/--count/--only` 语义。
- `agent/src/bin/probe-agent.rs:51-53`、`:177-181`：窗口参数合法区间（实际注入 1000/200/100/50）。
- `control-center/scripts/k3d-agent-check.sh:82-123`：E8 的 5 条边界断言（第 6 条 SKIP 扩展点）。
## 关联（相关 ADR、计划条目 D#/Q#、DoD 条款）

- ADR-0013（特权 agent 容器与镜像）、ADR-0015（L3 在 CI 里跑本用例）。
- 设计 §8 的 D3、D4、D8；实现计划 W3；DoD G2；spike S1/S5。
