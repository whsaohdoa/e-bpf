# ADR-0012 环境编排：dev/train0 双轨 + env-up/env-check/env-down 三脚本

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：已接受
- 日期：2026-12-01
- 决策者：Train0 团队
- 影响面：`control-center/scripts/`、`control-center/Makefile`、`CONTRIBUTING.md`、CI（`.github/workflows/chain.yml`）
## 背景（为什么现在必须有决定）

E10 的验收句是“一键起环境”，但仓库本来就跑着两套互斥的栈：compose（日开发、PR 冒烟）与 k3d
（netpol 真拒绝、证书真 SAN、agent 真机验收）。两者都占宿主 8080，不能同时起
（`control-center/README.md:77`）。此前没有统一入口：起栈是 `scripts/up.sh`，集群是
`scripts/k3d-up.sh`，拆除是 `down.sh` / `k3d-down.sh`，使用者要自己记顺序、端口冲突和清理方式；
而 Windows 宿主没有 `make`（`AGENTS.md` §2），把入口写进 Makefile 等于把 Windows 用户排除。

设计输入与现状盘点见 `docs/design/E10-environment-and-harness.md:72-127`（设计 A）；
逐文件改动见 `docs/design/E10-implementation-plan.md:62-74`（§3.2 W4）。
## 决策（一句话 + 3–6 条具体条款，可判定）

一句话：环境编排保留 dev/train0 两条轨道，由 `control-center/scripts/env-up.sh` /
`env-check.sh` / `env-down.sh` 统一收口；bash 脚本是唯一入口，`make` 只是别名（D9）。

1. **双轨不合并**：`--profile dev` 走 compose（`up.sh` + `down.sh`），`--profile train0` 走 k3d
   （`k3d-up.sh` + `k3d-down.sh`）；`env-up.sh` 只做编排与就绪等待，不复制被调用脚本的逻辑。
   检查点：`bash control-center/scripts/env-up.sh --profile dev` 后 `docker ps` 见 cc-* 容器且
   `env-check.sh` 全绿；`--profile train0` 后 `kubectl -n cc-train0 get pods` 全 Ready。
2. **入口只此一处**：四个新命令（`env-up` / `env-check` / `env-down` / `chain-check`）的语义只在
   `CONTRIBUTING.md` 写一遍，其它文档只链接；`control-center/Makefile` 只加同名薄别名。
   检查点：仓库内 `grep -rn 'env-up.sh' --include='*.md'` 只有一个解释性小节。
3. **旗标语义分开**：`--profile dev|train0` 选轨道；`--agent` 只在 train0 有意义（dev 默认不跑
   agent，见 D10）；`--wipe` 只删数据卷/库，`--new-certs` 才轮换 PKI；**不提供**合并的 `--reset`。
   检查点：`--wipe` 不改变证书指纹（`openssl x509 -fingerprint` 前后一致），`--new-certs` 改变。
4. **幂等**：`env-up.sh` 重复执行无副作用——`docker compose up -d` / `kubectl apply` 天然幂等，
   k3d 集群已存在时跳过创建；`env-up.sh --profile train0` 先停 compose（避免 8080 冲突）。
   检查点：连续执行两次 `env-up.sh --profile dev`，第二次退出码 0 且容器重启次数不增加。
5. **自检只读 + 拆除无残留**：`env-check.sh` 只读断言（端口/health/secret/命名空间/Pod Ready），
   失败打印 `FAIL <check>` 列表并非 0 退出；`env-down.sh` 后 `docker ps` 无 cc-* 且
   `k3d cluster list` 无 `cc-train0`。检查点：`env-down.sh --profile train0` 后两条命令均为空。
6. **dev 轨道的 agent 是逃生口**：`--agent` 在 dev 下需要 `--host-network`（A-1）才能连宿主
   127.0.0.1 的 9090；默认 A-3（dev 不跑 agent），A-2（把 9090 绑 0.0.0.0）否决。
   检查点：不带 `--host-network` 时 `env-up.sh --profile dev --agent` 明确拒绝或直接跳过 agent。
## 替代方案与被否原因（≥1 条，写清代价）

- **单脚本 + 单轨道**：`env-up.sh` 内部按端口/网络自动选 compose 或 k3d。代价是“起的是哪套栈”
  不可预期，CI 与排障都要先探测；且两套栈语义（netpol/证书/端口）不同，合并后 `--profile`
  仍会以参数形式长回来。
- **docker compose profiles + 一个 compose 文件**：k3d 不是 compose 服务，集群创建、secret 发布、
  镜像导入全部在 compose 之外，塞进去只会多一层不可测的 shell。
- **把编排写进 Makefile**：Windows 宿主没有 `make`，直接违反“干净机器一条命令”的验收口径；
  D9 已把它降为别名。
## 后果（正面/负面/需要配套的动作）

正面：一条命令起/停/自检，CI（`.github/workflows/chain.yml` 的 L2/L3）与本地用同一入口；
`--wipe`/`--new-certs` 拆开避免“清数据”顺带换掉 agent 身份；Windows 与 Linux 行为一致。

负面：`env-*.sh` 是新增的一层 shell，仍有“被调脚本改了、编排没跟上”的漂移风险；dev/train0
两轨意味着仍要记住当前处在哪条轨道。缓解：`env-up.sh` 结束打印拓扑（端口、命名空间、证书路径、
agent 是否就绪），`env-check.sh` 可作为轨道判定。

配套动作：`CONTRIBUTING.md` 增加唯一来源小节；`verification/TEST-PLAN.md` 增 E10-1；
CI L2 复用 `up.sh`/`smoke.sh`/`audit-check.sh`，L3 复用 `env-up.sh --profile train0 --agent`。
## 证据（file:line 列表，路径相对仓库根 probe/）

- `docs/design/E10-environment-and-harness.md:72-127`：设计 A 的目标、方案、D10 与验收。
- `docs/design/E10-environment-and-harness.md:337-350`：D9（脚本唯一入口、`--wipe`/`--new-certs` 分开）、
  D10（dev 默认不跑 agent）。
- `docs/design/E10-implementation-plan.md:62-74`：`env-up.sh`/`env-check.sh`/`env-down.sh` 的参数与验收。
- `control-center/README.md:73-74`：现有 `make` 别名与“Windows 没有 make 时直接 `bash scripts/*.sh`”。
- `control-center/README.md:79`：两套栈都占 8080，切档先停 compose。
- `control-center/scripts/up.sh:2`：compose 起栈入口（被 `env-up.sh` 复用，不复制）。
- `control-center/scripts/down.sh:2-3`、`:7-12`：`--wipe` 的现有语义（删 `cc-pgdata` 卷）。
## 关联（相关 ADR、计划条目 D#/Q#、DoD 条款）

- ADR-0013（特权 agent 容器，train0 轨道的 `--agent` 落地）、ADR-0015（CI 档位）。
- 设计 §8 的 D9、D10；实现计划 W4；DoD G1（一键起环境）。
