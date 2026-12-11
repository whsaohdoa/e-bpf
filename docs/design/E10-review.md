# E10 设计评审记录（环境编排 / 特权 agent 容器 / 数据面与造流 / CI 档位）

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 评审对象：[E10-environment-and-harness.md](E10-environment-and-harness.md) 四份设计草案（§3–§6）
- 实施计划：[E10-implementation-plan.md](E10-implementation-plan.md)
- 决策记录：ADR-0012…ADR-0015（`docs/adr/`）
- 评审日期：2026-12-01（D1–D10 已于同日全部拍板，见设计 §8；本记录只确认口径并归档）
- 结论：**四份设计全部可行**，无“不可行”项；有 3 条前置条件（S1/S4 的集群侧验证、E8-1 已合并、runner 特权能力）与 2 条明确偏差（见 §3）。
## 1. 四份设计逐条结论
### A. 一键环境编排（设计 §3，`control-center/scripts/env-*.sh`）

- **覆盖范围**：`env-up.sh` / `env-check.sh` / `env-down.sh` 三脚本 + 薄 `Makefile` 别名；
  `--profile dev`（compose 栈）与 `--profile train0`（k3d 栈，可 `--agent` 叠加）双轨。
- **结论：可行**（前置条件：Docker/Compose v2 + k3d v5.9.0，宿主已有；WSL 内存建议 ≥8G 仅
  train0 需要）。
- **关键口径**：bash 是唯一命令实现、`make` 只做别名（D9）；`--wipe` 与 `--new-certs` 分开、
  不提供 `--reset`（避免误删）；dev 默认不跑 agent，需要时显式 `--agent`（D10）；A-1
  （dev 里跑特权 agent 需宿主机 docker + host netns + Linux）是逃生口，A-2（给 cc-control 的
  9090 绑 0.0.0.0 让 dev 直接跑 agent）被否决——破坏“9090 仅 loopback、k3d 内只允许
  cc-agents 访问”的安全口径。
- **落地文档**：ADR-0012（`docs/adr/0012-environment-orchestration.md`）；
  命令唯一来源在仓库根 `CONTRIBUTING.md` 的“E10 环境编排”小节。
### B. 特权 agent 容器（设计 §4，`probe/Dockerfile.agent` + `80-agent-pod.yaml`）

- **覆盖范围**：独立镜像（B-3）+ 角色分离的特权 Pod（initContainer 建 veth、agent 容器跑
  `probe-agent`、同镜像 `load` 容器供造流）+ TLS secret 挂载 + 固定 machine_id（D2/D6）。
- **结论：可行**（前置条件：S1 在 k3d 节点内核上验证 XDP on veth；S4 验证 Pod 内证书 SAN 与
  `cc-control.cc-train0.svc.cluster.local:9090` 对齐；E8 的 `cc-agents` 命名空间与 secret 已就绪）。
- **关键口径**：B-1（并入 `Dockerfile.ci`）、B-2（control-center 侧镜像）被否——前者与
  `image.yml` 的 120 min 预算冲突，后者引入跨流水线二进制与 glibc 风险；`machine_id` 用 env
  固定为 `probe-agent`、不用 Pod 名，state 用 `emptyDir`；两种窗口参数（设计稿 `200`）会被
  `probe-agent` 拒绝，实际注入 `1000/200/100/50`（见 §3）。
- **落地文档**：ADR-0013（`docs/adr/0013-privileged-agent-container.md`）；镜像构建命令进
  `CONTRIBUTING.md`，Pod 清单在 `control-center/deploy/k3d/k8s/80-agent-pod.yaml`。
### C. 数据面与造流（设计 §5，`chain-check.sh` / `chain-faildump.sh`）

- **覆盖范围**：同 Pod 同 netns 的 `veth1a`↔`veth1b` 对（C-1 门禁形态；C-2 仅演示、C-3 留
  Train 1），造流复用 `cargo xtask send`（D3），断言口径为“样本入库 + 引用完整性 + 幂等”（D8）。
- **结论：可行**（前置条件：E8-1 `report_sample` 已合并并落库；`xtask` 能进 agent 镜像；
  Pod 内可 `kubectl exec -c load`）。
- **关键口径**：不做 tcpreplay、不碰节点网络；断言只要求 `report_window/report/report_sample`
  各 ≥1 + 引用完整性 0 行 + 窗口递增，**不**断言 `truncated`/`sample_dropped`（E10 内恒 false，
  归 E8-2/3/5）；失败时 `chain-faildump.sh` 落 `out/ci/chain/<ts>/`。
- **落地文档**：ADR-0014（`docs/adr/0014-datapath-and-traffic.md`）；用例进
  `verification/TEST-PLAN.md` 的 E10-2/E10-3。
### D. CI 档位（设计 §6，`.github/workflows/chain.yml`）

- **覆盖范围**：L1 不动（`ci.yml` + `control-center.yml`）；新增 L2（compose 四镜像 build +
  冒烟，**PR 阻断**）与 L3（k3d + 特权 agent + `chain-check.sh`，nightly/dispatch，**非阻断**）；
  L4 真机 e2e 只在发布前。
- **结论：可行**（前置条件：S2 证明 GitHub runner 能起 k3d + 特权 Pod；否则按降级口径把 L3
  改为“本地门禁 + 证据留档”，L2 仍保留）。
- **关键口径**：L2 用 changes + `gate` 聚合，而不是 workflow 级 `paths:`（被跳过 job 不上报状态，
  required check 会永远 pending，沿用 ADR-0011 的结论）；L3 `continue-on-error: true`，
  失败/成功都上传 `out/ci/chain/` artifact；推行顺序先 L2 后 L3，避免同时引入两处失败源。
- **落地文档**：ADR-0015（`docs/adr/0015-ci-tiering.md`）；用例进 TEST-PLAN 的 E10-4。
## 2. S1–S5 Spike 结果
<!-- SPIKE-RESULTS-START -->

| 编号 | 问题 | 方法 | 判定 | 证据 |
|---|---|---|---|---|
| S1 | Pod 内能否在 veth 上挂 XDP（k3d 节点内核、privileged、bpffs） | 特权 tool pod 内 `ip link add veth` + 直接跑 `probe-agent`，查 `bpftool net` | **可行** | 特权 Pod `s1-xdp`（镜像 `probe:ci`）日志 `attached XDP program to 'lo'`；真机 Pod `probe-agent` 首启即 `[INFO probe::driver] attached XDP program to 'veth1a'`（见 `verification/REPORT-e10.md` §3）。无 pin/bpffs 依赖（agent 不 pin map，bpffs 只对 initContainer 可见）；镜像不含 bpftool，以 probe 自身日志为准（偏差 6）。 |
| S2 | GitHub runner 能否起 k3d 且 Pod 持有特权 | 跑 L3 工作流（nightly 或 `workflow_dispatch`），看 k3d 起集群与 agent Pod Ready | **未验证（待 CI 首次 L3）** | 本地沙箱无法起 GitHub runner/嵌套容器；`chain.yml` L3 已按非阻断落地，首次 nightly/dispatch 运行结果决定去留（ADR-0015 决策 6 降级口径，观察 2 周）。截至 2026-12-02 核对 `gh run list`：`chain.yml` 5 次运行均为 push/PR，L3 全部 `skipped`，尚无首次运行；同批 L2 自 #15 起在 main 绿（run 46682229662，见 `verification/REPORT-e10.md` §8）。 |
| S3 | 固定 machine_id 重启后再 register 是否冲突 | 本地 agent 起停两次 + 查 `control.agent` 行数是否保持 1 | **可行（1 行、machine_id 不变）** | 删 Pod → 重新 apply：`control.agent` 仍 1 行（agent_id=agent-m1、machine_id=probe-agent、status=active、registered_at 21:47:35→21:49:14 刷新），agent 日志 `registered as agent-m1 (machine probe-agent, group )` + `resuming after window 9468`，`report_window` 行数 4→7（REPORT §4）。 |
| S4 | k3d 证书 SAN 与 Pod 内 endpoint 是否对齐 | Pod 内 `openssl s_client -connect cc-control.cc-train0.svc.cluster.local:9090` | **可行（TLS1.3，Verification OK）** | Pod 内实跑 `-verify_return_error`：`CONNECTION ESTABLISHED`、`Protocol version: TLSv1.3`、`Verification: OK`、Peer `CN = cc-control`；server SAN 含 `DNS:cc-control.cc-train0.svc.cluster.local`（REPORT §5）。 |
| S5 | agent 上报延迟是否满足轮询上限 | 发包后计时到 `report_window` 行出现，与 30s 轮询上限比较 | **满足（实测 ~1.0s ≤ 30s）** | `xtask send --iface veth1b --count 20` 后 999 ms 内 `max(window_id)` 前进；`chain-check.sh` 在 30s 轮询内 PASS（`report_window=3 report=19 report_sample=19`，REPORT §6）。 |

<!-- SPIKE-RESULTS-END -->

> 回填说明：S1/S3/S4/S5 于 2026-12-01 在本地 k3d 集群实跑（集群为仓库改名前的 `train0`，
> k3s v1.35.5-k3s1、kernel 6.6.87 WSL2）；S2 因 L3 只在 nightly/手动触发且尚未运行，保留“待 CI
> 首次 L3”（截至 2026-12-02 无 schedule 记录）。完整证据与日志摘录落在 `verification/REPORT-e10.md`。
## 3. 与设计/实现计划的偏差记录

1. **窗口参数（设计稿 `window_ms=200` 被代码拒绝）**
   - 设计稿：`control-center/deploy/k3d/k8s/80-agent-pod.yaml` 草案注入
     `PROBE_AGENT_WINDOW_MS=200`（`docs/design/E10-environment-and-harness.md:185`），断言脚本也写
     `--window-ms 200`（同文件 `:281`）。
   - 实际：`probe-agent` 校验 `--window-ms ∈ [1000, 60000]`，越界直接 `bail!`
     （`agent/src/bin/probe-agent.rs:51-53`、`:177-181`），且 `grace_ms ≤ window_ms`（`:183-189`）。
   - 处置：Pod 实际注入 `WINDOW_MS=1000`、`GRACE_MS=200`、`FLUSH_MS=100`、`SCAN_MS=50`
     （`control-center/deploy/k3d/k8s/80-agent-pod.yaml:92-99`）；200 只作为 grace 周期，不再作为窗口。**代码是唯一权威**，设计文档不回改（历史草案）。
2. **`agent_id='probe-agent'` 是笔误（machine_id ≠ agent_id）**
   - 实现计划 §3.2 的断言 SQL 写 `where agent_id='probe-agent'`
     （`docs/design/E10-implementation-plan.md:67`，设计 §5.3 同问题
     `docs/design/E10-environment-and-harness.md:266`）。
   - 实际：`agent_id` 来自客户端证书 CN（dev PKI 是 `CN=agent-m1`，
     `control-center/scripts/dev-certs.sh:72`），`machine_id` 才是 `probe-agent`
     （`PROBE_AGENT_MACHINE_ID`，`agent/src/bin/probe-agent.rs:100-101`；register 只校验
     machineId 非空：`control-center/app/src/main/java/dev/train0/cc/control/AgentControlService.java:94-114`）。
   - 处置：`chain-check.sh` 先按 `machine_id='probe-agent'` 解析出 agent_id，再断言三表；查询不要
     硬编码 `agent_id`。
3. **幂等口径的措辞差异**：设计 §5.3 写“幂等：再跑一次发送，窗口数仍递增（不重复旧窗口）”，
   而 DoD G1 的“重复执行幂等”指的是 `env-up.sh` 重复执行不报错。两者不冲突，但脚本里分属
   `env-up.sh`（可重入）与 `chain-check.sh` 第 5 步（窗口递增），评审确认按此分工。
4. **实现计划 §5 的提交前缀**：`ci(e10):` 用于 workflow、`docs(e10):` 用于 ADR/评审记录，
   均在 `docs/PROCESS.md` §3 的 type 白名单内（`ci`/`docs`），无需扩表。
5. **agent 准入（enrollment）缺失——运行期补的步骤**
   - 设计/计划未写准入：控制面没有发证/准入 API（`control-center/app/src/main/java/dev/train0/cc/api/`
     只有 `HealthController`/`MachineController` 两个只读控制器），而
     `control-center/app/src/main/java/dev/train0/cc/control/AgentIdentityInterceptor.java:105-124`
     要求 `control.agent` 中先存在 `agent_id`=客户端证书 CN、且 `cert_fingerprint`=证书 DER 的
     SHA-256；空表时首次 `Register` 直接 `agent.identity_mismatch` 并停止（本地实测，见 REPORT §2）。
   - 处置：`control-center/scripts/env-up.sh` 的 `train0 --agent` 分支在 import 镜像之后、apply Pod
     之前新增 `enroll_agent_identity()`：用 `openssl`（宿主没有时回退 `$CERTS_IMAGE` 容器）取 CN +
     `sha256(DER)`，幂等 upsert `control.agent(agent_id, cert_fingerprint, status='active')`；
     `--new-certs` 后重跑即重钉新指纹。ADR-0013 条款 7 与 `CONTRIBUTING.md` §6.1 已同步。
   - 检查点：`env-up.sh --profile train0 --agent` 后 `select count(*) from control.agent
     where agent_id='agent-m1'` = 1，Pod 日志 `registered as agent-m1 (machine probe-agent, group )`。
6. **agent 镜像不含 bpftool**：ADR-0013 条款 2 的检查点原写 `kubectl exec -c agent -- bpftool net`，
   但 `probe/Dockerfile.agent` 的 runtime 只装 `iproute2`/`ca-certificates`/`openssl`。处置：以
   `probe`/`probe-agent` 自身日志 `attached XDP program to '<iface>'` 作为等价证据（S1/S3 据此判定），
   不追加 bpftool 包（保持镜像最小、避免 CI 20 min 预算上升）。
## 4. 未决项

- **S2 的最终判定**：本轮本地只能验证“脚本/workflow 静态正确 + 本地 k3d 全链路 PASS”；runner 的
  特权能力必须等 `chain.yml` 首次 nightly/dispatch（本地无 GitHub runner，无法自证）。在此之前 L3
  保持 `continue-on-error: true`（ADR-0015 决策 6：2 周无 flaky 再评估升级为阻断）。
- **`truncated`/`sample_dropped` 的断言**：E10 内恒 false，等 E8-2/3/5 落地后再补断言（ADR-0014
  决策 3 明确不纳入）。
- **分支保护 required check 的设置**：`e10 / gate` 需要在 GitHub 侧加入 required，仓库内无法
  自证（ADR-0015 后果段已记）。
- **`docs/STATUS.md`**：按约定实现期不改，合并后按触发条件更新。
## 5. 评审检查单结论（设计附录 A 的 5 问）

| # | 问题 | 结论 |
|---|---|---|
| 1 | 4 份拆法是否覆盖 kind/k3d、agent 容器、veth、造流、CI？漏了“设计评审”本身？ | 覆盖完整：A=编排、B=容器、C=veth/造流、D=CI；设计评审本身由本记录 + ADR-0012…0015 归档，不单独成设计。 |
| 2 | B 的镜像归属与 CI 预算谁负责？ | 归 probe 仓库（B-3 独立 Dockerfile.agent + 独立 `agent-image.yml` 冒烟），因为二进制来自 `cargo build`；不在 control-center 侧构建镜像。 |
| 3 | C 的断言口径：只断言“样本入库”，还是也断言窗口完整性/幂等？ | 只做“样本入库 + 引用完整性 + 幂等（窗口递增）”，不碰 `truncated`/`sample_dropped`（后者依赖 E8-2/5，且 E10 内恒 false）。 |
| 4 | D 的阻断性：k3d 层在 CI 里阻断是否接受 flaky 成本？ | 不接受 L3 阻断；L2 阻断、L3 非阻断 + 2 周观察，S2 不过则降级为本地门禁。 |
| 5 | 一键起环境是否允许“两条轨道”（dev/train0），还是必须一条命令覆盖全部？ | 允许双轨：`--profile dev` 默认、`--profile train0 --agent` 覆盖真机链路；一条命令只对应一条轨道，避免默认拉起特权容器。 |
## 6. 参考

- 设计：[E10-environment-and-harness.md](E10-environment-and-harness.md)（§3–§6 设计、§7 spike、§8 决策、附录 A 检查单）
- 实现计划：[E10-implementation-plan.md](E10-implementation-plan.md)（§0 DoD、§3 WBS、§5 提交约定、§6 风险）
- ADR：`docs/adr/0012-environment-orchestration.md`、`0013-privileged-agent-container.md`、
  `0014-datapath-and-traffic.md`、`0015-ci-tiering.md`
- 证据落点：`verification/REPORT-e10.md`（W7 产出）、`out/ci/chain/`（faildump）
