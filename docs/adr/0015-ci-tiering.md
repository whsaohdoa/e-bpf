# ADR-0015 CI 档位：L2 compose 冒烟阻断，L3 k3d 真机链路报告态

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：已接受
- 日期：2026-12-01
- 决策者：Train0 团队
- 影响面：`.github/workflows/chain.yml`、分支保护（GitHub 侧）、发布前检查、E10 验收留档
## 背景（为什么现在必须有决定）

ADR-0011 定的口径是“Docker/k3d 依赖不进 PR 合并门”：`control-center.yml` 只做
`mvn package` + `vite build` + compose/kustomize 静态校验（`.github/workflows/control-center.yml:6-13`），
四个镜像从未在 CI 里 `docker build` 过，k3d 集群从未在 runner 上起过
（`control-center/README.md:172-177` 的“CI 只做不装 Docker 的校验”段，本 ADR 落地后已改写）。
E10 的 DoD G4 要求“L2 工作流 PR 绿且阻断；L3 至少 1 次
green 记录 + `out/ci/chain/` 证据”，同时 S2 尚未证明 GitHub runner 能稳定跑 k3d + 特权 Pod。
既不能假装有覆盖，也不能让不稳定的 k3d 挡掉所有 PR——必须分档并写明哪一档阻断、降级口径是什么。

设计输入见 `docs/design/E10-environment-and-harness.md:290-325`（设计 D）与 §8 的 D5；
逐文件改动见 `docs/design/E10-implementation-plan.md:75-79`（§3.3 W5）。
## 决策（一句话 + 3–6 条具体条款，可判定）

一句话：新增 `.github/workflows/chain.yml`，L2（compose 四镜像 + 冒烟）在 PR 上阻断，
L3（k3d + 特权 agent + `chain-check.sh`）只在 nightly/手动触发且 `continue-on-error: true`（D5）。

1. **L1 不动**：`ci.yml` 与 `control-center.yml` 保持现状，仍是 PR 常规门。
   检查点：改 Rust 不触发 `chain.yml` 的 L3；改 `control-center/**` 不触发 `ci.yml` 的 Rust job。
2. **L2 阻断**：`pull_request` / `push main` / `workflow_dispatch` 触发；路径过滤
   `control-center/**`、`probe/**`、`.github/workflows/chain.yml`；内容为
   `docker compose build` → `up.sh` → `smoke.sh` → `audit-check.sh`；`timeout-minutes: 30`。
   检查点：PR 上 `e10 / gate` 为绿，改坏 `smoke.sh` 的断言时 L2 变红。
3. **L2 用 changes + gate 而非 workflow 级 `paths:`**：沿用 ADR-0011 的结论（被跳过的 job 不上报
   状态，required check 永远 pending）；`gate` 恒执行、把 skipped 翻译成绿色，分支保护只需要
   required `e10 / gate`。检查点：只改 `docs/**` 的 PR 上 `e10 / gate` 仍有结论且为绿。
4. **L3 非阻断**：`schedule`（UTC 18:00 nightly）+ `workflow_dispatch`；`runs-on: ubuntu-24.04`；
   固定 k3d `v5.9.0`（与本地一致）；`env-up.sh --profile train0 --agent` → `chain-check.sh`；
   job 级 `continue-on-error: true`。检查点：L3 红不影响同一 PR 的合并状态。
5. **证据与拆除**：L3 无论成败都 `upload-artifact`（`out/ci/chain/` 与 `control-center/out/ci/chain/`
   两个候选路径，`if-no-files-found: ignore`，保留 14 天），并 `env-down.sh --profile train0` 拆集群。
   检查点：失败运行能下载到 faildump；成功运行也有证据。
6. **降级口径（S2）**：若 runner 上 k3d + 特权 Pod 不可行或不稳，L3 降级为“本地门禁 + 证据留档”
   （删 L3 job 保留 L2，按 `docs/design/E10-implementation-plan.md:131` 的回退），不影响 A/B/C
   的验收；观察 2 周无 flaky 后再评估是否升级为阻断。检查点：降级后 `chain.yml` 只剩 L2 且 L2 仍绿。
7. **推行顺序**：先把 L2 在 PR 上跑稳，再引入 L3，避免同时引入两处失败源（设计 §6.2 的理由）。
   检查点：W5 的提交序列里 L2 先于 L3 上线。
## 替代方案与被否原因（≥1 条，写清代价）

- **workflow 级 `paths:` 过滤**：`chain.yml` 直接按路径决定是否启动。ADR-0011 已证明这样会让
  required check 永远 pending；且 L2 的“阻断”语义会随 paths 配置失效。
- **L3 当 PR 阻断**：k3d-in-CI 需要 Privileged、sysctl、内核 ≥5.10，flaky 成本高；一次
  runner 抖动就挡掉无关 PR，与 ADR-0011 的“昂贵检查不进合并门”相悖。
- **不建 L2、只保留 L3**：四镜像 build 与 compose 冒烟是 PR 级能稳定跑的最小 CI 化，放弃它等于
  把“镜像/栈起不来”继续留给本地纪律。
- **L3 跑 `cargo xtask e2e`（特权容器）**：可作为 L3 的可选扩展（设计 §6.3），但 e2e 只验
  `probe` 自身，不覆盖“agent 上报 → 三表”；E10 的 G2 仍以 `chain-check.sh` 为准。
## 后果（正面/负面/需要配套的动作）

正面：PR 第一次有“四镜像能 build、栈能起、冒烟过”的阻断证据；L3 给 G5 提供真机证据且不拖累
PR；两档的证据（job 日志 + artifact）都可离线排障。

负面：L2 给每个命中路径的 PR 增加约 10–15 分钟；k3d-in-CI 仍是 flaky 源，只能靠“非阻断 +
重跑 + faildump”控制；`gate` 把 skipped 视绿意味着 paths 过滤规则必须保持准确（ADR-0011 同款
风险）；分支保护 required 设置在 GitHub 侧，仓库内无记录。

配套动作：新增 `.github/workflows/chain.yml`（本 ADR 落地）；`env-up.sh --profile train0 --agent`
与 `chain-check.sh` 必须能在干净 runner 上一条命令跑通；把 L3 的 green 记录写进
`verification/REPORT-e10.md`（W7）；观察 2 周后在 `docs/STATUS.md` 记录是否升级。
## 证据（file:line 列表，路径相对仓库根 probe/）

- `docs/design/E10-environment-and-harness.md:300-310`：L1–L4 分层表与预算。
- `docs/design/E10-environment-and-harness.md:312-320`：S2 与 D5（L2 阻断、L3 非阻断、降级口径）。
- `docs/design/E10-implementation-plan.md:75-79`：W5 的 workflow 内容与验收。
- `.github/workflows/chain.yml:1-20`：档位说明、触发（PR/push/nightly/dispatch）与路径过滤理由。
- `.github/workflows/chain.yml` 的 `l2` job：`docker compose build` + `up.sh` + `smoke.sh` + `audit-check.sh`。
- `.github/workflows/chain.yml` 的 `l3` job：固定 k3d v5.9.0、`env-up.sh --profile train0 --agent`、
  `chain-check.sh`、`continue-on-error: true`、artifact 上传、`env-down.sh`。
- `.github/workflows/control-center.yml:6-13`：现有“不装 Docker 的校验”口径（本 ADR 的起点）。
- `control-center/README.md:172-177`：CI 只做“不装 Docker 的校验”的自述（E10 之后由 L2/L3 取代）。
- `docs/adr/0011-ci-gate-layering.md:18-37`：changes + gate 与“昂贵检查不进合并门”的先例。
## 关联（相关 ADR、计划条目 D#/Q#、DoD 条款）

- ADR-0011（CI 与门禁分层的上位决策）、ADR-0012（L2/L3 复用同一 env 入口）。
- 设计 §8 的 D5；实现计划 W5；DoD G4；spike S2。
