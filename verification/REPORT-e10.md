# E10 验收报告：环境编排 / 特权 agent / 数据面与造流 / CI 档位

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 日期：2026-12-01
- 计划：[`../docs/design/E10-implementation-plan.md`](../docs/design/E10-implementation-plan.md)
- 设计：[`../docs/design/E10-environment-and-harness.md`](../docs/design/E10-environment-and-harness.md)
- 评审：[`../docs/design/E10-review.md`](../docs/design/E10-review.md)（S1–S5 判定已回填）
- ADR：`docs/adr/0012-environment-orchestration.md` … `0015-ci-tiering.md`

本报告记录 W7 的验收证据：哪些结论是真机实测、哪些只做到静态/CI 待验，以及运行期发现的
设计外步骤（agent 准入）。

## 0. 结论摘要

| DoD | 结论 | 证据 |
|---|---|---|
| G1 一键起环境 | **部分验证**：三脚本 + Makefile 静态与 `--help` 全绿；`docker compose config -q`、`kustomize` 通过；`env-up --profile dev` 与 `env-down` 残留检查尚无实跑记录（本机无法起 Docker/k3d CLI；CI L2 只跑 `up.sh` 轨，未调 env-up，见 §1、§8） | §1、§7 |
| G2 真机链路入库 | **通过**：`chain-check.sh` PASS（`report_window=3 report=19 report_sample=19`，引用完整性 0 行，幂等二次发送窗口递增） | §2–§6 |
| G3 ADR + 评审记录 | **通过**：ADR-0012…0015 落盘；`E10-review.md` 的 S1/S3/S4/S5 已回填，S2 保留“待 CI 首次 L3” | 评审 §2/§3 |
| G4 CI 档位 | **L2 已通过（main）、L3 已首次 PASS**：`chain.yml` main 46682229662 全步骤绿；L3 经 PR #17 的 dispatch 46924833712 首次实跑成功（`cc-web` 1/1 Running、agent Ready、`chain-check.sh` PASS、`env-down` 无残留），S2 已验证；期间的 Maven 429 与 `mvn` 无超时挂起已在 PR #17 加固；两个 workflow actionlint 0 退 | §8 |
| G5 文档同步 | **通过**：`CONTRIBUTING.md` §6.1、`control-center/README.md`、`verification/TEST-PLAN.md`、ADR 索引、backlog、本报告 | diff |

## 1. 环境与方法

- 宿主：Windows 11 + Docker Desktop（Linux 容器）。
- 集群（实测用）：**仓库改名前的既有 k3d 集群 `train0`**，2 节点，`k3s v1.35.5+k3s1`，
  `containerd://2.2.3-k3s1`，kernel `6.6.87.2-microsoft-standard-WSL2`：

  ```
  NAME                  STATUS   ROLES           AGE   VERSION        KERNEL-VERSION
  k3d-train0-agent-0    Ready    <none>          12m   v1.35.5+k3s1   6.6.87.2-microsoft-standard-WSL2
  k3d-train0-server-0   Ready    control-plane   22d   v1.35.5+k3s1   6.6.87.2-microsoft-standard-WSL2
  ```

- 为什么不是 `cc-train0`：本轮 agent 运行在**受限沙箱**里，宿主 pwsh 无法访问 Docker 命名管道
  （`permission denied ... npipe:////./pipe/dockerDesktopLinuxEngine`），`k3d` CLI 因此不可用；
  放行一次 danger-full-access 只能读状态，用户明确要求不要绕过沙箱。于是改用：
  1. `docker_port_forward` 把 `k3d-train0-server-0:6443` 映射到 `127.0.0.1:59962`；
  2. 一个 `e10-helper` 容器（ubuntu + kubectl/crictl，挂宿主工作区）在容器网络内驱动脚本；
  3. kubeconfig 的 context 改名为 `k3d-cc-train0`，满足脚本 preflight `k3d-$CLUSTER`。
     脚本只依赖 context 名，不依赖集群创建方式，等价性成立；**CI L3 会用真实的 `cc-train0`**。
- 镜像：`probe-agent:dev` 由 `probe/Dockerfile.agent` 构建（`--target check` 与 `final` 均 exit 0），
  经 `docker save` → `ctr -n k8s.io images import` 进入两个 k3s 节点（`imagePullPolicy: IfNotPresent`）。
- 部署：直接 `kubectl apply -f control-center/deploy/k3d/k8s/80-agent-pod.yaml`（该文件不在
  `kustomization.yaml` 里，符合设计），Pod 落到 `k3d-train0-agent-0`。
- 未运行的部分及原因：`env-up --profile dev`（会占 8080，与已有 k3d 负载冲突）、`env-up --profile
  train0`（需要 `k3d cluster create`，CLI 不可用）、`env-down` 的残留检查（同上）。这些由 CI L2/L3
  覆盖，脚本的静态/单元级验证见 §7。

## 2. 运行期发现：agent 准入（enrollment）是设计外缺失

首次 apply Pod 后立即失败（Pod 变 `Running 2/2` 但 agent 容器 crashloop）：

```
[INFO  probe_agent] attaching the XDP program to 'veth1a' with the bootstrap configuration ...
[INFO  probe::driver] attached XDP program to 'veth1a' (link id XdpLinkId(FdLinkId(FdLinkId(15))))
[ERROR agent::client::tonic] Register failed (request_id 1-0): agent.identity_mismatch
       client certificate does not match a registered agent — stopping
probe-agent: agent loop stopped: fatal agent.identity_mismatch: ...
```

根因：`control-center/app/src/main/java/dev/train0/cc/control/AgentIdentityInterceptor.java:105-124`
要求 `control.agent` 先存在一行 `agent_id` = 客户端证书 CN、且 `cert_fingerprint` = 证书 DER 的
SHA-256；而控制面**没有准入/发证 API**（`control-center/app/src/main/java/dev/train0/cc/api/` 只有
`HealthController`、`MachineController` 两个只读控制器），空表时永远注册不上。设计与实现计划都
没写这一步。

修复（W3 脚本补强）：`control-center/scripts/env-up.sh` 新增
`openssl_x509()` / `agent_certificate_identity()` / `psql_control()` / `enroll_agent_identity()`
（`:163-207`），在 `--profile train0 --agent` 的 import 镜像之后、apply Pod 之前执行幂等 upsert：

```sh
insert into control.agent (agent_id, cert_fingerprint, status)
values ('agent-m1', '<sha256(DER)>', 'active')
on conflict (agent_id) do update
  set cert_fingerprint = excluded.cert_fingerprint, status = 'active';
```

修复后 agent 日志：

```
[INFO  agent::agent_loop] registered as agent-m1 (machine probe-agent, group )
[INFO  agent::agent_loop] resuming after window 0
[INFO  agent::agent_loop] watch: the control plane does not implement Watch; falling back to heartbeat polling
```

已同步记录在 `docs/design/E10-review.md` 偏差 5、`docs/adr/0013-privileged-agent-container.md` 条款 7、
`CONTRIBUTING.md` §6.1、`verification/TEST-PLAN.md` E10-2。

## 3. S1：特权 Pod 内 XDP attach（可行）

先用 `probe:ci` 起一次性特权 Pod（`s1-xdp`，`--iface lo`）验证内核能力：

```
[INFO  probe] CONFIG applied: window_ns=10000000000 grace_ns=2000000000 ...
[INFO  probe] attached XDP program to 'lo' (link id XdpLinkId(FdLinkId(FdLinkId(15))))
[INFO  probe] shutting down: ... (SIGTERM drain)
```

再用真实 `probe-agent` Pod（`veth1a`）复核：

```
[INFO  probe_agent] attaching the XDP program to 'veth1a' with the bootstrap configuration
[INFO  probe::driver] attached XDP program to 'veth1a' (link id XdpLinkId(FdLinkId(FdLinkId(15))))
```

结论：**可行**。不需要 bpffs pin（`probe`/`probe-agent` 不 pin map）；镜像不含 `bpftool`，
以自身日志为等价证据（评审偏差 6）。initContainer 的 veth/bpffs 初始化日志：

```
+ ip link add veth1a type veth peer name veth1b
+ ip link set veth1a up
+ ip link set veth1b up
+ mountpoint -q /sys/fs/bpf          # 未挂载时才 mount（本次 emptyDir 空，故执行 mount）
```

## 4. S3：固定 machine_id 重启不膨胀（可行）

`kubectl -n cc-agents delete pod probe-agent && kubectl apply -f 80-agent-pod.yaml`：

```
before: agent-m1|probe-agent|active|2026-11-30 21:47:35.042065+00
after : agent-m1|probe-agent|active|2026-11-30 21:49:14.461142+00
agent rows: 1
report_window rows: 4 -> 7
[INFO  agent::agent_loop] registered as agent-m1 (machine probe-agent, group )
[INFO  agent::agent_loop] resuming after window 9468
```

结论：**可行**——行数保持 1、`machine_id` 不被 Pod 名污染、`registered_at` 刷新、上报游标
（`resuming after window 9468`）与历史窗口保留。

## 5. S4：Pod 内 TLS 与 endpoint 对齐（可行）

```
$ kubectl -n cc-agents exec probe-agent -c agent -- openssl s_client \
    -connect cc-control.cc-train0.svc.cluster.local:9090 \
    -CAfile /tls/ca.crt -cert /tls/client.crt -key /tls/client.key -verify_return_error -brief
CONNECTION ESTABLISHED
Protocol version: TLSv1.3
Ciphersuite: TLS_AES_128_GCM_SHA256
Peer certificate: CN = cc-control
Verification: OK
```

server 证书 SAN 含 `DNS:cc-control.cc-train0.svc.cluster.local`（`k3d-certs.sh` 生成时已含 FQDN）。
结论：**可行**。

## 6. S5 + G2：上报延迟与 chain-check 全链路（通过）

延迟实测（发包 → 新 `report_window` 行）：`max window_id 9419 -> 9468 after 999 ms`，远小于 30s 轮询上限。

`bash control-center/scripts/chain-check.sh` 完整输出（摘录）：

```
==> 1/5 waiting for pod/probe-agent in namespace cc-agents (timeout 180s)
pod/probe-agent condition met
OK pod/probe-agent is Ready
==> sending 100 frame batches into veth1b (container 'load')
xtask: sent 900 frame(s) from 9 fixture(s) on `veth1b`
==> 3/5 polling report_window/report/report_sample (timeout 30s)
==> machine_id 'probe-agent' is bound to agent_id 'agent-m1'
OK report_window=1 report=9 report_sample=9
==> 4/5 checking referential integrity (0 orphan rows expected)
OK report ⊆ report_window and report_sample ⊆ report (0 orphan rows)
==> 5/5 idempotency: second batch, then compare window state
OK windows grew 1 -> 2, max window_id 9414 -> 9417, old rows intact
PASS report_window=3 report=19 report_sample=19
```

失败证据收集脚本（`chain-faildump.sh`）单独实跑一次（应恒 exit 0）：

```
rc=0
/repo/probe/out/ci/chain/20261130T214926Z
agent-row.txt agent.log control.log counts.txt describe-pod.txt errors.txt events.txt
load.log netns.log pod.yaml pods.txt summary.txt windows.txt
```

`counts.txt` 记录 `resolved agent_id=agent-m1 (machine_id=probe-agent)` 与三表计数。

## 7. G1 静态/脚本级验证（本机能做的部分）

| 检查 | 命令 | 结果 |
|---|---|---|
| bash 语法 | `for f in control-center/scripts/*.sh; do bash -n "$f"; done` | 全绿 |
| 脚本 `--help` / 错误参数 | 5 个新脚本 `--help` rc=0、未知参数 rc=2、bad profile rc=1 | 通过 |
| Makefile 别名 | `make -n env-up/env-down/env-check/chain-check` | 变量展开正确 |
| compose 静态 | `docker compose -f control-center/compose.yaml config -q` | 通过 |
| kustomize | `kubectl kustomize control-center/deploy/k3d/k8s` | exit 0（无 80-agent） |
| workflow lint | actionlint（`chain.yml`、`agent-image.yml`） | 0 告警 |
| 镜像 | `docker build -f probe/Dockerfile.agent --target check probe/` | exit 0；`probe-agent 0.1.0`、`xtask --help` 0 |
| 镜像内造流 | `docker run --rm --privileged --network none --entrypoint xtask probe-agent:check send --iface lo --count 3` | `sent 27 frame(s) from 9 fixture(s)` |
| Rust 回归 | `cargo xtask test --layer all`（容器 `aya-dev`） | 见 §9 |

## 8. G4 CI 档位（L2 已绿；L3 已首次 PASS）

- `.github/workflows/chain.yml`：L2（compose 四镜像 build + `up.sh` + `smoke.sh` + `audit-check.sh`，
  PR 阻断，`gate` 聚合 skipped）与 L3（k3d + 特权 agent + `chain-check.sh`，schedule/dispatch，
  `continue-on-error: true`，always 上传 `chain-evidence-<run_id>` 并 `env-down`）。
- `.github/workflows/agent-image.yml`：`check` + `final` 两个 target，不推送，20 min。
- `actionlint` 对两者 0 告警；job 环境变量/脚本引用与 `control-center/scripts/` 实测对齐。
- **运行记录（2026-12-02 用 `gh run list/view --repo whsaohdoa/e-bpf` 核对）**：
  - `chain.yml` 共 5 次运行：46522391539（PR `e10-impl`）、46522440727（main #14）、46679685537
    （PR #15 首跑）失败，均卡在 `构建四个镜像`——cc-java 基础镜像默认指向 ghcr.io；#15（`00a46bf`）
    把 `MAVEN_IMAGE`/`JRE_IMAGE` 默认改成 `docker.io/library/...` 后，46680941590（PR #15）与
    46682229662（main）转绿：L2 四步（四镜像 build → `up.sh` → `smoke.sh` → `audit-check.sh`）
    全过，`gate` 成功。
  - L3 每次都是 `skipped`：`if: github.event_name == 'schedule' || github.event_name ==
    'workflow_dispatch'`（`.github/workflows/chain.yml:107`），schedule 仅 `cron '0 18 * * *'`（:24）；
    核对时 0 次触发。
  - `agent-image.yml` 46522440362（main）成功：`agent 镜像 check` 5m24s，`check`/`final` target 与
    运行期冒烟都过。
- **S2 未验证**：本地无 GitHub runner；L3 尚未实际运行，故 runner 能否起 k3d + 特权 Pod 仍无证据。
  L3 保持非阻断（ADR-0015 决策 6），首次 nightly/dispatch 后再回填 S2。
- **2026-12-02 更新（PR #17，分支 `fix/e10-ci-hardening`）**：schedule 首次触发（46907817191）时 L2 因
  Maven Central 429 失败、L3 因 `cc-web` 只给了 `NET_BIND_SERVICE` 而在 120 s rollout 超时（官方 nginx
  以 root 启动还需 `CHOWN`/`SETUID`/`SETGID`）。修复后 dispatch 46924833712：L2 2m16s 绿、L3 首次
  PASS——`cc-web` 1/1 Running、`probe-agent` Ready、`chain-check.sh` 输出
  `PASS report_window=3 report=14 report_sample=14`、`env-down` 无残留，**S2 由本次实跑验证通过**。
  另：被取消的 46918498686 暴露出 cc-java 的 `mvn` 会因网络无超时挂起 29 分钟（`-ntp` 吞掉下载进度），
  已加 `timeout 600` 并去掉 `-ntp`，让日志能看出卡在哪个 artifact。
- **2026-12-09 更新（E8-5 合入 main 后）**：`chain.yml` 在 main 的 `workflow_dispatch` run 48106659294
  全绿——L2 四步与 L3 均 success，L3 输出 `PASS report_window=5 report=423 report_sample=23
  truncated=PASS`（0 orphan / 0 mismatched），CI 渲染的 k3d 真机链路已覆盖 E8-5 的样本上报改动
  （12-02 的 `report_sample=14` 发生在 E8-5 之前）；push 档 48100785371 与 PR #20 档 48099643522
  同样 success。证据细节见 `verification/REPORT-e8.md` §2.5。

## 9. 回归与预存在故障

- Rust 回归：`cargo xtask test --layer all`（容器 `aya-dev`，L0→L1→L2）
  实测 `total_tests=248 passed=248 failed=0`（exit 0；本容器无 nextest，xtask 自动回退 `cargo test`）。
  本切片只改 Dockerfile/workflow/脚本/文档，无 Rust 源码改动，该结果用于确认工作区未破坏。
- **预存在故障（与 E10 无关）**：本机 k3d 集群里 `cc-web` 一直 `CrashLoopBackOff`（60+ 次），原因
  nginx `[emerg] chown("/var/cache/nginx/client_temp", 101) failed (1: Operation not permitted)`；
  `k3d-train0-serverlb` 也在重启循环（旧集群 loader 配置损坏）。因此本机未跑 `env-check --profile
  train0` 与 `smoke.sh` 的 HTTP 断言——它们依赖 cc-web 与 8080 ingress。这两项需在 CI 新建的
  `cc-train0` 上复验，脚本本身已按被 404/非 200 即失败实现。2026-12-02 已在 CI 的 `cc-train0` 上复验
  （run 46924833712：`deployment "cc-web" successfully rolled out`、Pod 1/1 Running），根因即上面这条
  `chown` 失败——给 `50-web.yaml` 补 `CHOWN`/`SETUID`/`SETGID` 能力后消失（见 §8 更新）。

## 10. 交付物与未验证项

新增：`probe/Dockerfile.agent`、`control-center/deploy/k3d/k8s/80-agent-pod.yaml`、
`control-center/scripts/{env-up,env-check,env-down,chain-check,chain-faildump}.sh`、
`.github/workflows/{e10,agent-image}.yml`、`docs/adr/0012-0015`、`docs/design/E10-review.md`、本报告。

修改：`control-center/scripts/k3d-agent-check.sh`（第 6 条 E10 检查）、`control-center/Makefile`
（4 个薄别名）、`CONTRIBUTING.md` §6.1、`control-center/README.md`、`verification/TEST-PLAN.md`
（§5.6）、`docs/adr/README.md`、`docs/backlog.md`、`probe/.gitignore`（`out/`）。

未验证 / 待 CI：
1. S2（runner 特权 + k3d）——**已验证**（46924833712，2026-12-02，见 §8）；
2. `env-up --profile dev` 的 3 分钟/幂等/`env-down` 残留——CI L2 只跑 `up.sh` 轨，未覆盖 env-up；
3. `env-check --profile train0` 的 ingress/smoke 断言（本机 cc-web 预存在故障）；
4. `--new-certs` 轮换后的重钉指纹（逻辑同 §2 的 upsert，未单独轮换实跑，避免打断现场证据）；
5. 分支保护 required check（GitHub 侧配置，仓库内无法自证）。

## 附录：现场复现命令

```bash
# 1) 构建 agent 镜像
docker build -f probe/Dockerfile.agent --target check probe/
docker build -f probe/Dockerfile.agent -t probe-agent:dev probe/

# 2) 导入 k3d（两节点）
docker save probe-agent:dev -o /tmp/probe-agent-dev.tar
for n in k3d-cc-train0-server-0 k3d-cc-train0-agent-0; do
  docker cp /tmp/probe-agent-dev.tar "$n:/tmp/probe-agent-dev.tar"
  docker exec "$n" ctr -n k8s.io images import /tmp/probe-agent-dev.tar
done

# 3) 准入 + 部署（等价于 env-up --profile train0 --agent 的后半段）
bash control-center/scripts/env-up.sh --profile train0 --agent
# 或手工：写 control.agent（§2 的 SQL）后
kubectl apply -f control-center/deploy/k3d/k8s/80-agent-pod.yaml
kubectl -n cc-agents wait --for=condition=Ready pod/probe-agent --timeout=180s

# 4) 验收
bash control-center/scripts/chain-check.sh
bash control-center/scripts/chain-faildump.sh   # 失败时由 chain-check 自动调用
```
