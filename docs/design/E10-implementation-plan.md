# E10 实现计划书（v0.1）

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

> 状态：v0.1（2026-12-01），对应设计草案 v0.2（D1–D10 已拍板）。评审通过后按本计划执行。
> 设计依据：[E10-environment-and-harness.md](E10-environment-and-harness.md)（下称“设计”）；
> 上报侧方案：[E8-sample-reporting-plan.md](E8-sample-reporting-plan.md)（E10 验收依赖 E8-1 已合并）。
> 范围声明：本计划只落地设计里的 A（一键起环境）、B（特权 agent 容器）、C（veth 与造流）、D（CI 档位）
> 与文档归档；**不改** `AgentControlService`/proto/表结构，不补 E8-2/3/5 语义（设计 D7/D8）。

## 0. 验收目标（DoD）

| 编号 | 目标 | 判定命令/证据 | 对应计划 |
|---|---|---|---|
| G1 | 一键起环境 | `control-center/scripts/env-up.sh --profile dev`（或 `--profile train0 --agent`）一条命令就绪 ≤3 min；`env-check.sh` 全绿；重复执行幂等；`env-down.sh` 后无残留 | Train0-Plan §1.1 E10 “一键起环境” |
| G2 | 真机链路入库 | `chain-check.sh` 输出三表计数：`report_window ≥1`、`report ≥1`、`report_sample ≥1`，引用完整性查询 0 行违规 | E10 “agent 容器/veth/造流” |
| G3 | 4 份设计评审 | ADR 0012–0015 + `docs/design/E10-review.md`（含 S1–S5 结论）归档 | G5（`docs/Train0-Plan-6x1.md:34`） |
| G4 | CI 档位 | L2 工作流 PR 绿且阻断；L3 至少 1 次 green 记录 + `out/ci/chain/` 证据 | 设计 D5 |
| G5 | 文档同步 | `docs/README.md`、`docs/backlog.md`、`docs/STATUS.md`（合并后）、`control-center/README.md`、`CONTRIBUTING.md` 按单一来源更新 | 设计 §10 |

**前置条件**：① E8-1 已合并进 main（否则 `control.report_sample` 恒 0 行，G2 假失败）；② D1–D10 已定（设计 §8）。

## 1. 实施顺序

```
W0 合并 E8-1
   └─▶ S1 spike ─┐
       S3 spike ──┤
       S4 spike ──┴─▶ W2 镜像 B + Pod 清单 ─▶ W3 造流 + chain-check ─▶ W5 CI 档位
                                            └─▶ W4 env 脚本（W2 后可并行）
S2 spike ─────────────────────────────────────────────────────────▶ W5 CI 档位（决定 L3 形态）
W3 ─▶ W6 文档/ADR/评审 ─▶ W7 验收留档（G5 检查点前）
```

硬依赖：W0 必须最先（否则 W3 断言假失败）；S1/S3/S4 不通过则 W2 需改方案（设计 §7 已写降级口径）。

## 2. WBS

| ID | 任务 | 依赖 | 交付物 | 验证 | 人日 |
|---|---|---|---|---|---|
| W0 | 合并 E8-1（`feat/e8-1-sample-reporting` → main，squash） | — | 已合并提交 | `cargo xtask test --layer all` 248 passed（分支已有记录） | 0.2 |
| W1 | S1–S5 spike，写进 `E10-review.md` | W0 | spike 结论表（可行/不可行/前置条件） | S1 Pod 内 `bpftool net` 看到 veth XDP；S3 重启后 `control.agent` 不新增机器；S4 `openssl s_client` 通；S5 延迟 ≤30s；S2 runner 起 k3d | 1.0 |
| W2 | agent 镜像 + 特权 Pod 清单 | W1(S1/S3/S4) | `probe/Dockerfile.agent`、`deploy/k3d/k8s/80-agent-pod.yaml`、`agent-image.yml` | 镜像 `--version` 冒烟；Pod Ready 且 agent 日志连上 9090；`reports` 入 spool/上报 | 2.0 |
| W3 | 造流 + 端到端断言 | W2 | `control-center/scripts/chain-check.sh`、`chain-faildump.sh` | 发 100 帧后 30s 内三表满足 G2；失败时自动落证据 | 2.0 |
| W4 | 一键环境三脚本 | W2 | `env-up.sh` / `env-check.sh` / `env-down.sh`、`Makefile` 别名 | dev 幂等两次；train0 幂等；down 无残留；`--wipe`/`--new-certs` 语义 | 1.5 |
| W5 | CI 档位 | W3(S2 决定 L3) | `.github/workflows/chain.yml` | L2 PR 绿且阻断；L3 手动/nightly 绿 + artifact | 1.5 |
| W6 | 文档与 ADR | W3 | `E10-review.md`、`docs/adr/0012–0015`、README/backlog/STATUS/CONTRIBUTING/control-center README | `docs/adr/README.md` 索引表编号连续；链接全部可达 | 0.5 |
| W7 | 验收留档 | W4/W5/W6 | `verification/REPORT-e10.md`（spike + G1/G2/G4 证据） | G5 检查点前可出示 | 0.5 |

合计 ≈8.7 人日 + 评审 0.5 人日（设计 §9 估算 7–8 + 0.5；本表把 W0 与 W7 显式化）。

## 3. 逐文件改动清单

### 3.1 probe 侧（B：镜像）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `probe/Dockerfile.agent`（新） | 多阶段：builder 复用 `Dockerfile.ci` 的 `RUNTIME_BASE`/toolchain 参数；产物 `probe-agent` + `xtask` 装到 `/usr/local/bin`；runtime 层装 iproute2、ca-certificates、openssl（spike 用） | 新增 `check` stage 跑 `probe-agent --version`；`docker build --target check` 必须绿（glibc 漂移防线） |
| `probe/Dockerfile.ci` | 不改 | 现有 `image.yml` 继续只冒烟 probe |
| `.github/workflows/agent-image.yml`（新） | 构建 `Dockerfile.agent`（check + final），**不推送**；`timeout-minutes: 20`；触发路径同 `image.yml` + 本文件 | 与 `image.yml` 同构，失败即阻断 L2 前置 |
| `probe/xtask/src/main.rs` | 不改（`send` 已具备 `--iface/--count/--only`，`xtask/src/main.rs:474`） | 若需 `--wait-ready` 之类再议，默认不改 |
| `probe/CONTRIBUTING.md` | 加一行：agent 镜像本地构建命令 | 命令唯一来源原则：新命令只写这里 |

### 3.2 control-center 侧（B/C/A）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `control-center/deploy/k3d/k8s/80-agent-pod.yaml`（新） | 按设计 §4.3：initContainer 建 `veth1a/veth1b` + 挂 `/sys/fs/bpf`；agent 容器 privileged、挂 `agent-tls`、env `PROBE_AGENT_*`；`machine_id` 固定 `probe-agent`（D6）；另加 `load` 容器（同镜像，`command: ["sleep","infinity"]`，与 agent 同 netns，供 W3 进去跑 `xtask send`） | 应用后 `kubectl -n cc-agents get pod probe-agent` Ready；`kubectl exec -c agent` 能看到 `bpftool net` 有 veth1a XDP |
| `control-center/scripts/chain-check.sh`（新） | 5 步：① 等 Pod Ready（`kubectl wait`）② `kubectl exec -c load -- xtask send --iface veth1b --count 100 --only accept` ③ 轮询 30s：`psql control -c "select count(*) from control.report_window where agent_id='probe-agent'"`、`report`、`report_sample` ④ 引用完整性 SQL（`report_sample` 的 `(window_id,key_hash)` ⊆ `report`，0 行）⑤ 幂等：再跑一次发送，断言窗口数仍递增（不重复旧窗口） | 输出 `PASS report_window=N report=M report_sample=K`；任何 SQL 空结果即 fail 并调 faildump |
| `control-center/scripts/chain-faildump.sh`（新） | 失败时落 `out/ci/chain/<ts>/`：kubectl describe/logs（agent、cc-control）、三表计数、agent 最近错误日志、`kubectl get pod -o yaml` | 证据可离线排障；不引入新依赖 |
| `control-center/scripts/env-up.sh`（新） | 参数 `--profile dev|train0`、`--agent`、`--host-network`、`--build`、`--wipe`、`--new-certs`；dev=compose build+up+等 readiness；train0=先 `down.sh`（端口冲突）→ `k3d-up.sh` → 构建/导入 agent 镜像 → apply `80-agent-pod.yaml` → `kubectl wait`；幂等（已存在则跳过/更新） | G1：dev 就绪 ≤3 min；重复执行无副作用；`--agent` 只在 train0 有意义（dev 走 D10 的 A-3/A-1） |
| `control-center/scripts/env-check.sh`（新） | dev：容器 health + 端口（8081/8082/9090/55432）+ `smoke.sh` 关键断言；train0：Pod Ready + `k3d-agent-check.sh` + `chain-check.sh` | 只读；失败打印 `FAIL <check>` 列表 |
| `control-center/scripts/env-down.sh`（新） | `--profile`；`--wipe` 只清数据卷/库；`--new-certs` 才轮换 PKI（D9）；dev=compose down；train0=`k3d-down.sh` + 删 `cc-agents` 遗留 | down 后 `docker ps` 无 cc-*、`k3d cluster list` 无 `cc-train0` |
| `control-center/Makefile` | 加 `env-up/env-down/env-check/chain-check` 薄别名 | 仅别名，不在 make 里写逻辑（D9） |
| `control-center/deploy/k3d/k8s/75-agent-netpol.yaml` | 不改（已有入向 deny，足够） | 若 `load` 容器需出向 DNS，再评估补 egress |

### 3.3 CI（D：档位）

| 路径 | 改动 | 关键点 / 验收 |
|---|---|---|
| `.github/workflows/chain.yml`（新） | L2 job：`docker compose build` + `up.sh` + `smoke.sh` + `audit-check.sh`（路径过滤 `control-center/**`、`probe/**`、本文件）；L3 job：`schedule`（nightly）+ `workflow_dispatch`，`runs-on: ubuntu-24.04`，起 k3d + `env-up.sh --profile train0 --agent` + `chain-check.sh`，`continue-on-error: true`（D5），失败上传 `out/ci/chain/` artifact | L2 绿=阻断；L3 绿=报告态；两者都先测 L2 再上 L3，避免同时引入两处失败源 |

### 3.4 文档（W6）

| 路径 | 改动 |
|---|---|
| `docs/design/E10-review.md`（新） | 4 份设计逐条结论 + S1–S5 表（可行/不可行/前置条件）+ 未决项；引用本计划 W 编号 |
| `docs/adr/0012-environment-orchestration.md` 等 4 份（新，评审后） | `0012` 一键环境（A）、`0013` 特权 agent 容器（B）、`0014` 数据面与造流（C）、`0015` CI 档位（D）；状态写“已接受”，并同步 `docs/adr/README.md` 索引表（编号连续、文件名 kebab、README §67-77 格式） |
| `docs/backlog.md:28` | E10 行：状态 `进行中`、证据链到本计划与 review、备注删/改“4 份设计待核实” |
| `docs/STATUS.md` | 合并到 main 后 24h 内按 `docs/STATUS.md:4` 触发条件更新（不在实现期改） |
| `docs/README.md` | `docs/design/` 类别已登记；本次不新增类别 |
| `control-center/README.md:57`、`:92`、`:169-176` | agent 容器落地后把“还没有的”改掉（特权容器/真机上报） |
| `CONTRIBUTING.md` | 新增 `env-up`/`env-check`/`env-down`/`chain-check` 命令唯一来源小节（含 `--profile` 语义） |
| `verification/TEST-PLAN.md` | 新增用例编号 E10-1（一键起环境）/E10-2（agent 上报）/E10-3（造流入库）/E10-4（CI 档位） |
| `verification/REPORT-e10.md`（新） | 验收记录：spike 结论、G1/G2/G4 命令与输出、时长 |
| `probe/.gitignore` / `verification/.gitignore` | 确认 `out/ci/chain/`、`verification/e10/` 运行产物已被忽略（不提交证据大文件） |

## 4. 验证矩阵

| 层 | 命令 | 期望 | 证据 |
|---|---|---|---|
| Rust L0–L2 | `cargo xtask test --layer all`（容器 aya-dev） | 248 passed、0 failed（维持现状） | CI 日志 |
| Rust 门禁 | `bash scripts/ci/fmt.sh`、`cargo clippy --exclude probe-ebpf --all-targets -- -D warnings` | 全绿 | CI 日志 |
| agent 镜像 | `docker build -f probe/Dockerfile.agent --target check probe/` | exit 0 | `agent-image.yml` |
| Pod 形态 | S1 spike + `kubectl exec -c agent -- bpftool net` | veth1a 上有 xdp | `E10-review.md` |
| 真机链路 | `bash control-center/scripts/chain-check.sh` | `PASS report_window… report_sample…` | `verification/REPORT-e10.md` |
| 一键环境 | `env-up.sh` ×2、`env-check.sh`、`env-down.sh` | 幂等、全绿、无残留 | `REPORT-e10.md` |
| CI | L2 PR / L3 nightly | 绿 / 绿或降级留档 | Actions + artifact |
| 静态校验 | `docker compose -f control-center/compose.yaml config -q`、`kubectl kustomize control-center/deploy/k3d/k8s`、`bash -n control-center/scripts/*.sh` | 无错误 | CI L2 |

## 5. 分支、提交与合并

按 `docs/adr/0008-branch-and-merge-policy.md`（短分支 + squash + 合并删分支 + demo tag）：

| 分支 | 内容 | 提交前缀 |
|---|---|---|
| `feat/e10-image-and-pod` | W2：`Dockerfile.agent`、Pod 清单、`agent-image.yml` | `feat(e10):` |
| `feat/e10-traffic-and-checks` | W3：`chain-check.sh`、`chain-faildump.sh` | `feat(e10):` |
| `feat/e10-env-scripts` | W4：`env-up/check/down`、Makefile 别名 | `feat(e10):` |
| `ci/e10-tiers` | W5：`chain.yml` | `ci(e10):` |
| `docs/e10-adr-and-review` | W6：评审记录 + ADR 0012–0015 + 文档同步 | `docs(e10):` |

约定：
- 基线统一在 E8-1 合并后的 main 上起，前序分支合并后后续 rebase；每个分支 PR 需绿 L1+L2。
- 提交信息中文正文可（示例）：`feat(e10): 增加特权 agent 镜像与 Pod 清单`，正文写“为什么 + 验证命令 + 期望输出”。
- 不在实现期改 `docs/STATUS.md`（合并后按触发条件更新）。

## 6. 风险与回退

| 风险 | 触发 | 影响 | 缓解 | 回退 |
|---|---|---|---|---|
| S1 失败：k3s 节点内核/权限不允许 Pod 内挂 XDP | spike | B 不可行 → G2 无真机证据 | 先 spike 再动 W2；备选：compose 特权容器（aya-dev）留真机证据，k3d 只跑应用层 | 设计 §7 降级口径：B 标“不可行/前置条件”，C 改 dev 轨道 |
| S2 失败：GitHub runner 起不了 k3d | spike | L3 无法在 CI | L3 降级为本地门禁 + `docs/runbooks/` 记录（D5 已授权） | 删 `chain.yml` 的 L3 job，保留 L2 |
| k3d CI flaky | L3 | 绿灯不可信 | 非阻断 + rerun + faildump artifact | L3 保持 report-only |
| Docker Desktop 崩溃（本会话已发生） | 本地 | W4 冒烟中断 | env-check 只读、脚本可重入；CI 用 Linux runner | 重跑 `env-down --wipe` 后 `env-up` |
| 端口冲突 8080（compose 与 k3d Traefik） | 切档 | env-up 失败 | train0 先 `down.sh`；env-up 检测占用并提示 | 手工 `env-down` 后重试 |
| E8-2/5 未合并时断言口径歧义 | W3 | chain-check 误断言 `truncated`/`sample_dropped` | 按 D8 只断言“样本入库 + 引用完整性 + 幂等” | 断言降级为只查三表计数 |
| 镜像体积/glibc 漂移 | W2 | 镜像不可用 | 复用 RUNTIME_BASE + `check` stage | 回 B-1（`Dockerfile.ci` 新 stage） |

## 7. 与 E8/E6 的接口边界

- **依赖**：E8-1（`WindowReport.samples` 填充）已合并；E10 只消费，不改上报逻辑。
- **不依赖**：E8-2/3/5 的 `truncated`/`sample_dropped`/spool 语义；E10 断言不覆盖它们（D8）。
- **不补**：`report_sample` 的 `CHECK (octet_length(key_hash)=32)`（D7，归 E8-5）。
- **E6**：规则不执行（action 恒 pass、rule_id=0）不影响“样本入库”链路；`five_tuple` 断言只校验格式（`a.b.c.d:p -> e.f.g.h:q tcp`）。

## 8. 里程碑对照（设计 §9）

| 设计里程碑 | 本计划 | 人日 |
|---|---|---|
| M1 spike | W1 | 1.0 |
| M2 B | W2 | 2.0 |
| M3 C | W3 | 2.0 |
| M4 A | W4 | 1.5 |
| M5 D | W5 | 1.5 |
| M6 文档 | W6+W7 | 1.0 |

## 9. 开放项（评审时确认）

1. S1/S2/S3/S4/S5 结果回填设计 §7 与本计划 §6（若失败，降级方案已在表里，无需再拍板）。
2. ADR 编号 0012–0015 与 `docs/adr/README.md` 索引同步（ADR-0010 单一入口，提交前自查编号连续）。
3. 镜像是否需要推 registry：当前 `k3d image import` 足够（dev 无网也可）；若 CI 与部署分离再补。
4. 是否把 `chain-check.sh` 接进 `make smoke`：建议独立，不混入现有 smoke 的语义。
