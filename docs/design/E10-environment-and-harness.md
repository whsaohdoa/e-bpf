# E10 环境与真机链路 — 设计草案（v0.2，决策已定稿）

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

> 状态：**v0.2（2026-12-01）**：§8 的 D1–D10 已按建议全部拍板并写回正文；**待设计评审归档**。
> 实现步骤与逐文件改动见 [E10-implementation-plan.md](E10-implementation-plan.md)。
> 依据：计划 `docs/Train0-Plan-6x1.md:61`（“kind/k3d、agent 容器、veth、造流、CI；4 份设计 |
> 一键起环境；设计评审通过”）、G5 `docs/Train0-Plan-6x1.md:34`（“4 份设计/spike 结论通过评审，
> 写明可行/不可行/前置条件”）、台账 `docs/backlog.md:28`、现状 `control-center/README.md:57`、
> `:92`、`:160-176` 与 `docs/STATUS.md:26`、`:34`。
> 本文只定“做什么、为什么、验收口径”，**不含实现代码**；相关 E8 上报方案（E8-2…E8-6）已移入
> [E8-sample-reporting-plan.md](E8-sample-reporting-plan.md)。

## 0. 结论先行（D1–D10 已拍板，决策记录见 §8）

| 设计 | 内容 | 可行性判断 | 前置条件 |
|---|---|---|---|
| A 一键起环境 | compose / k3d 两条轨道的统一入口、幂等启停、就绪与自检 | 可行（纯编排） | 无；入口已定（D9：bash 脚本唯一入口） |
| B 特权 agent 容器 | 带 eBPF 的 agent 镜像 + 特权 Pod + TLS/状态挂载 | 可行，但需 spike 验证 | S1（Pod 内 XDP 挂 veth、bpffs、capability）；machine_id 已定（D6：固定值） |
| C veth 与造流 | 数据面拓扑 + 确定性发包器 + “发包→入库”断言 | 可行，依赖 B | B 落地；造流器已定（D3：复用 `xtask send`） |
| D CI 档位 | 四镜像 + compose 冒烟 + k3d 应用层验收的 CI 分层 | 部分可行：compose 层阻断；k3d 层非阻断 | D5 已定；S2 验证 runner 可行性 |

硬依赖：**C 的验收（真机样本入库）以 E8 已合并为前提**。当前 E8-1 只在分支
`feat/e8-1-sample-reporting`（提交 `e92c4c1`），未合并时 `control.report_sample` 永远 0 行，
C 的断言会假失败——E10 开工前先合并 E8-1。

## 1. 范围

### 1.1 计划原文拆解

E10 一行里其实有 5 个对象 + 1 个验收：

1. **kind/k3d**：集群形态（仓库已选 k3d，理由见 `control-center/README.md:84`：kind 默认 CNI
   不实现 NetworkPolicy，而“拒绝 bob 直连”必须真拒绝）。
2. **agent 容器**：特权、能挂 XDP、持 `agent-tls`、跑 `probe-agent` 的工作负载。
3. **veth**：数据面拓扑，让“造流”的包真的过 XDP。
4. **造流**：确定性发包器 + 触发上报 + 断言入库。
5. **CI**：四镜像 build、compose 冒烟、以及（可选）k3d/eBPF 档位。
6. **4 份设计 + 设计评审**：本文 A–D 即这 4 份设计（D1 已定）；G5 要求评审记录归档（`docs/Train0-Plan-6x1.md:602`、`:648`）。

### 1.2 不在 E10 范围

- E8-2/3/5 的上报语义（`truncated`/`sample_dropped` 恒 false、超窗丢弃、spool）——C 的断言只覆盖
  现有恒 false 路径，不在这里补语义（见 D8）。
- E6 规则执行（现在 `action` 恒 pass、`rule_id=0`）——"拦截面"要到 E6 才有可断言内容。
- 真机（物理网卡/交换机）——留给 Train 1；E10 只承诺 veth + k3d/compose。
- `control.report_sample` 缺 `CHECK (octet_length(key_hash)=32)`（`changelog.sql:146` 只在 `control.report` 有）
  ——E8-5 的活，E10 引用不修。

## 2. 现状盘点（设计输入）

### 2.1 已经有的

| 设施 | 位置 | 对 E10 的用处 |
|---|---|---|
| compose 全栈 + 就绪/冒烟 | `control-center/compose.yaml`、`scripts/up.sh`、`smoke.sh`、`audit-check.sh` | A 的 dev 轨道、D 的 compose 冒烟 |
| k3d 集群/证书/netpol | `scripts/k3d-up.sh`、`k3d-certs.sh`、`deploy/k3d/k8s/05-agents-namespace.yaml`、`75-agent-netpol.yaml`、`70-netpol.yaml` | B/C 的边界已经预留（命名空间、`agent-tls`、只放行 9090） |
| 边界验收（只到 TLS 握手） | `scripts/k3d-agent-check.sh:82-123` | D/C 的扩展点：要加“应用层 `ReportWindows` 落库” |
| 特权 eBPF 环境 + 真机 e2e | `probe/docker-compose.yml:63`（`privileged: ${AYA_DEV_PRIVILEGED:-true}`）、`probe/xtask/src/main.rs:330`（`E2E_CASES`） | B 的容器形态先例、S1 的验证基线 |
| 确定性发包器 | `probe/xtask/src/main.rs:474`（`cargo xtask send --iface IF --count N --only accept|reject`） | C 的造流器候选（D3） |
| E8 上报链 | `agent/src/report.rs`、`agent/src/bin/probe-agent.rs:64-160`（env/flags）、`control-center/.../AgentControlService.java:219` | C 的断言对象 |
| probe 镜像构建 | `probe/Dockerfile.ci:199-224`（`runtime` / `check` / `artifacts`）与 `.github/workflows/image.yml` | B 的镜像先例（glibc 冒烟、`--help` 检查） |

### 2.2 还缺的（E10 的活）

1. 没有任何工作负载在 `cc-agents` 里跑（`05-agents-namespace.yaml:1-6` 注释自述“deliberately empty”）。
2. 没有 agent 镜像，也没有把 `probe-agent` 装进镜像的构建阶段。
3. `kubectl run` 式的临时 pod 只验握手（`k3d-agent-check.sh:100-108`），不验 `ReportWindows` 入库。
4. 没有“发包 → XDP → 窗口关闭 → 上报 → 查库”的一键脚本。
5. CI 不装 Docker（`control-center/README.md:169-176`），四镜像从未在 CI 里 build 过。
6. compose 轨道的 9090 只发布在宿主 `127.0.0.1`（`scripts/smoke.sh:58` 注释），容器内的 agent 连不进去；
   dev 轨道要 agent 必须解决这一点（已定 D10：dev 默认不跑 agent，A-1 为显式逃生口）。

## 3. 设计 A：一键起环境

### 3.1 目标

一台干净机器（Windows + Docker Desktop，或 Linux CI）上：

```bash
bash control-center/scripts/env-up.sh --profile dev   --agent   # compose + 可选 agent
bash control-center/scripts/env-up.sh --profile train0           # k3d 全栈
bash control-center/scripts/env-check.sh --profile dev|train0    # 自检，非 0 退出即失败
bash control-center/scripts/env-down.sh  --profile dev|train0 [--wipe]
```

验收口径就是计划那句“一键起环境”：**一条命令、幂等、失败有明确原因、退出后无残留**。

### 3.2 方案

- 新脚本 `control-center/scripts/env-up.sh` 只做编排，复用现有脚本（`up.sh` / `k3d-up.sh`），
  不复制它们的逻辑；`down.sh` / `k3d-down.sh` 同理被 `env-down.sh` 调用。
- 两条轨道保留，不合并：
  - `dev`（compose）：日开发、PR 级 CI 冒烟，秒级~分钟级；
  - `train0`（k3d）：netpol 真拒绝、证书真 SAN、B/C 验收，分钟级。
  理由：`control-center/README.md:84` 的 netpol 理由决定了 k3d 不能被 compose 替代；而 k3d 每次
  `down.sh` 要停 compose（两栈都占 8080，见 `control-center/README.md:77`），不适合当日常循环。
- `--agent` 是唯一新增开关：`dev` 轨道插入 agent 服务（见 A.4），`train0` 轨道 apply B 的 Pod。
- `env-up.sh` 结束时打印拓扑（端口、命名空间、证书路径、agent 是否就绪），并保证重复执行幂等
  （`docker compose up -d`、`kubectl apply` 都幂等；`k3d cluster create` 已存在则跳过）。
- `env-check.sh` 断言：端口可连、`/actuator/health` 或 readiness、Liquibase 已到最新、
  `cc-agents` 命名空间与两个 secret 存在、（`train0`）Traefik 路由可达。

### 3.3 dev 轨道的 agent 接入（决策 D10）

compose 里 9090 发布为 `127.0.0.1:${CC_CONTROL_GRPC_PORT:-9090}`（`scripts/smoke.sh:58`），
容器里访问不到宿主的 loopback。三个候选：

- A-1：agent 服务 `network_mode: host`（Linux 直接可用；Docker Desktop 4.34+ 支持 host 网络）。
- A-2：给 cc-control 增发一个 `0.0.0.0` 绑定（**不建议**，破坏“仅 loopback”的安全口径，
  `control-center/README.md:41` 明确 control 端口只给宿主/mgmt）。
- A-3：dev 轨道不做 agent，agent 只在 `train0` 轨道验收（最简单、最符合实际部署形态）。

决策（D10）：**A-3 为默认，A-1 作为 `--agent --host-network` 的显式逃生口**，A-2 否决。

### 3.4 已定（D9）

- 入口：bash 脚本为唯一入口，归属 `control-center/scripts/`；`make` 只是别名（Windows 无
  `make`，`AGENTS.md` 已写明）。
- 旗标：`--wipe` 只删数据卷，`--new-certs` 才轮换 PKI；不提供合并的 `--reset`，避免 agent 的
  `machine_id`/证书匹配被打乱（也让“清数据”和“换身份”两件事不被误绑）。

### 3.5 验收

- 干净机器：`env-up.sh --profile dev` 一条命令，就绪 ≤ 3 分钟，`env-check.sh` 全绿；
  重复执行幂等；`env-down.sh` 后 `docker ps` 无 cc-* 容器。
- `train0`：`env-up.sh --profile train0` 后 `kubectl -n cc-train0 get pods` 全 Ready，
  `k3d-agent-check.sh` 仍全绿（回归）。
- 工作量：≈1.5 人日。

## 4. 设计 B：特权 agent 容器

### 4.1 目标

在 `cc-agents` 里跑一个真实 `probe-agent`：特权、挂 XDP、用 `agent-tls` mTLS、只向
`cc-control:9090` 上报，把 `WindowReport` 写进 `control.*` 三表。

### 4.2 镜像

候选归属（决策 D2：选 B-3）：

- B-1：`probe/Dockerfile.ci` 增一个 stage（同一 toolchain，cache 复用最好），CI 用
  `--target agent-artifacts` 导出 `/probe` + `/probe-agent`。缺点：`image.yml` 的 `timeout-minutes: 120`
  要复评（多编一个 agent crate），且 agent 镜像会变成 probe 仓库产物。
- B-2：`control-center/deploy/images/cc-agent/Dockerfile`，`COPY` 预构建的 `probe-agent` 二进制。
  缺点：需要外部先构建二进制，CI 里多一步且 glibc 匹配风险（`image.yml` 的 `check` 就是为这个）。
- B-3：新 `probe/Dockerfile.agent`（多阶段，RUNTIME_BASE 与 `Dockerfile.ci:47` 共享）。

决策（D2）：**B-3**。镜像属于“probe 侧二进制 + agent 运行环境”，不进 control-center 的四镜像家族；
与 `Dockerfile.ci` 复用同一 RUNTIME_BASE/构建参数，新增 `check` 阶段跑
`/usr/local/bin/probe-agent --version` 防 glibc 漂移。镜像名 `probe-agent:<ver>`（`<ver>` 取
`git describe --tags --always`）；由 `env-up.sh --agent` 构建、或 `k3d-up.sh` 前 `k3d image import`。
CI 新增独立 job 构建并冒烟（实现计划 W5），不塞进现有 `control-center.yml`。

### 4.3 Pod 形态

```yaml
# control-center/deploy/k3d/k8s/80-agent-pod.yaml（已定，D2/D6）
apiVersion: v1
kind: Pod
metadata:
  name: probe-agent
  namespace: cc-agents
  labels: { app: probe-agent, cc-train0.io/plane: agents }
spec:
  restartPolicy: Always
  terminationGracePeriodSeconds: 20
  initContainers:
    - name: netns
      image: probe-agent:dev        # 同一镜像，自带 iproute2
      securityContext: { privileged: true }
      command: ["/bin/sh","-c","set -eux; ip link add veth1a type veth peer name veth1b; ip link set veth1a up; ip link set veth1b up; mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf"]
      volumeMounts: [{name: bpffs, mountPath: /sys/fs/bpf}]
  containers:
    - name: agent
      image: probe-agent:dev
      securityContext:
        privileged: true           # 或 capabilities: NET_ADMIN, BPF, PERFMON, SYS_RESOURCE
      env:
        - {name: PROBE_AGENT_IFACE,            value: veth1a}
        - {name: PROBE_AGENT_CONTROL_ENDPOINT, value: "https://cc-control.cc-train0.svc.cluster.local:9090"}
        - {name: PROBE_AGENT_CA,   value: /tls/ca.crt}
        - {name: PROBE_AGENT_CERT, value: /tls/client.crt}
        - {name: PROBE_AGENT_KEY,  value: /tls/client.key}
        - {name: PROBE_AGENT_MACHINE_ID, value: probe-agent}
        - {name: PROBE_AGENT_STATE_DIR,  value: /var/lib/probe-agent}
        - {name: PROBE_AGENT_WINDOW_MS,  value: "200"}
        - {name: PROBE_AGENT_FLUSH_MS,   value: "100"}
        - {name: PROBE_AGENT_SCAN_MS,    value: "50"}
      volumeMounts:
        - {name: agent-tls, mountPath: /tls, readOnly: true}
        - {name: state,     mountPath: /var/lib/probe-agent}
        - {name: bpffs,     mountPath: /sys/fs/bpf}
  volumes:
    - {name: agent-tls, secret: {secretName: agent-tls}}
    - {name: state,     emptyDir: {}}
    - {name: bpffs,     emptyDir: {}}
```

要点（每条都要在 S1 spike 里验证，见 §7）：

- **必须 `privileged` 或精确 caps**：XDP attach 需要 `CAP_NET_ADMIN` + `CAP_BPF`；veth 创建、
  `/sys/fs/bpf` 挂载同理。k3s 默认允许 privileged pod（`k3d` 节点容器本身就是特权）。
- **bpffs 必须真挂载**：`/sys` 在 pod 里是只读的 sysfs，`/sys/fs/bpf` 需要独立 mount；
  aya attach 需要 pin 路径（`probe/src` 的 pin/`bpftool` 断言依赖它，E-01 已证明容器内可行）。
- **machine_id = 固定值 `probe-agent`**（env/ConfigMap 注入；**不是 pod 名**：Deployment 下
  pod 名每次重启都变，会把每次重启变成一台新机器，`control.agent` 膨胀且按 `agent_id` 的验收
  查询不稳定）。`register` 用 machine_id 做机器身份（`AgentControlService.java:96-121`）；
  `emptyDir` 丢 state 后走 `GetConfig` `up_to_date` + 重新 `record_applied` 是可接受的
  （等价新 agent 从 server 取配置）。**S3** 验证“同 machine_id 重启后再 register 不触发
  `agent.machine_conflict`（FAILED_PRECONDITION）”；若冲突则改 StatefulSet 固定 pod 名 + PVC
  持久化 state。
- **不挂 CSV**：`--csv-dir` 在 k3d 里无意义（设计 D9 里明确 dev 轨道才用 CSV）。
- **不发布任何端口**：agent 只出向 9090（`75-agent-netpol.yaml:19-30`），入向默认拒绝
  （`default-deny-ingress`），因此不要 liveness probe 走网络端口；建议 exec 探针或依赖
  `kubectl wait`/日志。
- 证书：`agent-tls` secret 的 keys 是 `client.crt`/`client.key`/`ca.crt`（`k3d-certs.sh:68-72`），
  与 `probe-agent --ca/--cert/--key` 对齐。

### 4.4 启动顺序与就绪

`probe-agent` 启动即 bootstrap 配置 attach（`agent/src/bin/probe-agent.rs:305`）→ `TonicClient::connect`
→ `AgentLoop::run`。Pod Ready 不代表已上报，所以 C/D 的断言必须“先发包，再轮询库”，
不能只等 Ready。

### 4.5 验收

- `kubectl -n cc-agents get pod probe-agent` Ready；
- 容器日志出现 `register`/`GetConfig`/`ReportWindows` 无错误；
- 不发包时 `control.report_window` 无新行（说明只靠发包产生数据）；
- `kubectl -n cc-agents logs` 无 certificate/SAN 错误；`k3d-agent-check.sh` 仍全绿（回归 netpol）。
- 工作量：≈2 人日（含 S1 半天）。

## 5. 设计 C：veth 与造流

### 5.1 拓扑候选

| 方案 | 拓扑 | 优点 | 缺点 |
|---|---|---|---|
| C-1 同 Pod 同 netns | initContainer 建 `veth1a/veth1b`，agent 挂 `veth1a`，load 容器从 `veth1b` 发包 | 与 `probe` 现有 e2e（E-01…E-07）完全同构；不碰节点网络；netpol 无影响 | 包不出 Pod，“真实性”有限 |
| C-2 Pod netns + 独立 netns | `veth1b` 移进 load 进程自有 netns，跨 netns 转发 | 更接近真实链路（路由/转发参与） | 需在 Pod 内建 netns 与转发，复杂度高 |
| C-3 hostNetwork + 节点 dummy/veth | agent 挂节点侧 veth | 最接近真机 | 污染节点、k3d 网络与 netpol 交互复杂，CI 不稳 |

决策（D4）：**C-1 作为门禁与 CI 形态**（计划里“veth”正是此意，`probe` 已验证同 netns veth +
XDP 可用）；C-2 作为可选 spike 演示；C-3 留给 Train 1（真机）。

### 5.2 造流器

候选：

- C-a：复用 `cargo xtask send --iface veth1b --count N --only accept|reject`（`xtask/src/main.rs:474`），
  用测试帧 `probe/tests/fixtures/frames/index.tsv`，确定性 9 收 7 拒（E-03 已证）。
  需要把 `xtask` 二进制也打进镜像（或同一镜像带 `/usr/local/bin/xtask`）。
- C-b：独立小工具（Rust 或 C），只做“按 index.tsv 发包”，镜像更小。
- C-c：`tcpreplay` 回放 pcap——引入外部依赖与非确定性。

决策（D3）：**C-a**。复用测试台，语义与 e2e 一致（“同一份帧、同一份期望”）；把 `xtask` 二进制
一并打进 agent 镜像（`/usr/local/bin/xtask`），镜像体积增量可接受。C-b/C-c 不采用。

### 5.3 端到端断言（chain-check.sh）

```bash
# 1) 起栈 + agent + 等 Ready（env-up.sh --profile train0 --agent）
# 2) 造流：在 agent Pod 的 load 容器里跑
kubectl -n cc-agents exec probe-agent -c load -- \
  /usr/local/bin/xtask send --iface veth1b --count 100 --only accept
# 3) 轮询（窗口 200ms + report 上报延迟，给 30s），断言三表
psql "control" -c "select count(*) from control.report_window where agent_id='probe-agent'"
psql "control" -c "select count(*) from control.report_sample"
psql "control" -c "select five_tuple, ts_offset_ns from control.report_sample limit 5"
# 4) 引用完整性：report_sample 的 (window_id, key_hash) 必须 ⊆ report
# 5) 幂等：重复同一批窗口再报，行数不变（AgentControlService 的 on conflict do nothing）
```

断言建议写成 SQL 文件（`control-center/scripts/chain-check.sh` 内联或 `deploy/sql/chain-check.sql`），
退出码非 0 即失败；失败时 dump `kubectl describe pod` + agent 日志 + 三表快照到 `out/ci/chain/`。

扩展 `k3d-agent-check.sh`：现有 5 条（命名空间/证书/握手/8080 拒绝/9090 拒绝）保留，新增第 6 条
“应用层上报”指向 `chain-check.sh`（保持 E8 的边界验收可单独跑）。

### 5.4 窗口/延迟参数

agent 默认窗口与 flush 由 env 控制；断言脚本显式传 `--window-ms 200 --flush-ms 100 --scan-ms 50`
（等价 e2e 参数），轮询上限 30s，避免“窗口没关就查库”的假失败。

### 5.5 验收

- 一条命令：`bash control-center/scripts/chain-check.sh` 在 `train0` 上全绿；
- 失败可定位：三类证据（Pod 事件、agent 日志、三表 SQL）落到 `out/ci/chain/`；
- 工作量：≈2 人日（含造流器打包）。

## 6. 设计 D：CI 档位与验收门

### 6.1 现状

| 工作流 | 干什么 | 有没有 Docker |
|---|---|---|
| `.github/workflows/ci.yml` | fmt（`scripts/ci/fmt.sh`，nightly rustfmt）、clippy `-D warnings`、`cargo xtask test --layer all`、`cargo xtask bpf` | 无（纯 cargo） |
| `.github/workflows/image.yml` | probe 镜像 glibc 冒烟：`Dockerfile.ci` 的 `check` target 跑 `probe --help`，不推送，`ubuntu-24.04`、`timeout 120` | 有 Docker，但只构建一个镜像、不跑栈 |
| `.github/workflows/control-center.yml` | `mvn package` + `vite build` + compose/kustomize 静态校验 | **无**（`control-center/README.md:169-176`） |

### 6.2 分层方案

| 层 | 触发 | 内容 | 阻断性 | 预算 |
|---|---|---|---|---|
| L1 PR 常规 | 所有 PR | 现有 `ci.yml` + `control-center.yml` 不变 | 阻断 | 现状 |
| L2 PR（路径过滤 `control-center/**`、`probe/**`） | PR | 四镜像 `docker compose build` + `up.sh` + `smoke.sh` + `audit-check.sh`（compose 档） | 阻断（稳定后） | 10–15 min |
| L3 主干/定时 | push main、nightly | k3d 全栈 + `k3d-agent-check.sh` + `chain-check.sh`（真机样本入库）；可选 `cargo xtask e2e`（特权容器） | **非阻断（报告态）**；观察 2 周无 flaky 再评估 | 20–30 min |
| L4 本地门禁 | 评审前 | `env-up.sh --profile train0 --agent && chain-check.sh` | 人工执行并留档 | 手工 |

理由：L2 是“四镜像 build + compose 冒烟”的最小 CI 化；L3 是 G5 需要的“设计评审有真机证据”，
但 k3d-in-CI（k3s 节点容器需要 Privileged）本身有 flaky 风险，不宜当 PR 阻断。

### 6.3 Spike 与档位决策（D5）

- S2：GitHub `ubuntu-24.04` runner 上 k3d + privileged pod 是否稳定（k3s 容器、sysctl、内核 > 5.10）。
  若不行，L3 降级为：runner 上只跑 compose 档 + 真机证据靠本地留档（`docs/runbooks/` 记录）。
- L3 里跑 `cargo xtask e2e`（需要 `--privileged` 容器与 nightly；`image.yml` 已有镜像构建先例），
  与 k3d + `chain-check` 同档、同为非阻断。
- 决策（D5）：L2 稳定后作为 PR 阻断；L3 不阻断，观察 2 周后再定是否升为主干阻断；S2 若证明
  runner 跑不了 k3d，L3 降级为本地门禁 + 证据留档（不影响 A/B/C 的验收）。

### 6.4 验收

- L2 工作流在 PR 上绿，失败日志可定位到具体镜像/服务；
- L3 至少一次 green 运行记录 + 失败重试策略文档化；
- 工作量：≈1.5 人日（不含 S2 spike）。

## 7. Spike 清单（评审前完成，G5 要求“写明可行/不可行/前置条件”）

| 编号 | 问题 | 方法 | 判定 |
|---|---|---|---|
| S1 | Pod 内能否 XDP 挂 veth（k3d 节点内核、privileged、bpffs） | 起一个特权 tool pod，`ip link add veth`+`bpftool net attach xdp` 或直接跑 probe-agent | 可行/需补 caps/不可行 |
| S2 | GitHub runner 能否起 k3d 且 pod 特权 | L3 工作流 PR 试跑 | 可行/降级为本地 |
| S3 | 固定 machine_id 重启后再 register 是否冲突 | 本地 agent 起停两次 + 查 `control.agent` | 可行/需改 register |
| S4 | k3d 证书 SAN 与 Pod 内 endpoint 对齐 | 在 pod 内 `openssl s_client -connect cc-control.cc-train0.svc.cluster.local:9090` | 可行/需改 k3d-certs |
| S5 | agent 上报延迟是否满足轮询上限 | 发包后计时到 `report_window` 行出现 | ≤30s |

## 8. 决策记录（D1–D10，2026-12-01 全部拍板）

| 编号 | 决策 | 说明 |
|---|---|---|
| D1 | A–D 即“4 份设计”的拆分；评审通过后各写一份 ADR，另出一份评审记录 | 见 §10 与实现计划 W6 |
| D2 | agent 镜像走 B-3：`probe/Dockerfile.agent`，镜像名 `probe-agent:<ver>` | 与 `Dockerfile.ci` 共享 RUNTIME_BASE；新增 `--version` 冒烟 |
| D3 | 造流复用 `cargo xtask send`，`xtask` 二进制打进 agent 镜像 | 语义与 E-03 一致，不引入 tcpreplay |
| D4 | 数据面拓扑用 C-1（同 Pod 同 netns 的 veth 对），C-2 仅 spike 演示 | 与 E-01…E-07 同构；不碰节点网络 |
| D5 | L2 稳定后 PR 阻断；L3（k3d + `chain-check` + 可选 `xtask e2e`）非阻断、观察 2 周 | S2 决定 L3 能否在 GitHub runner 跑 |
| D6 | machine_id 用固定值 `probe-agent`（env 注入），不用 pod 名；state 用 emptyDir | S3 验证重启不触发 `agent.machine_conflict` |
| D7 | 不在 E10 补 `report_sample` 的 `CHECK (octet_length(key_hash)=32)` | 标 E8-5 依赖，避免混切片 |
| D8 | C 的断言只覆盖现有恒 false 路径，不覆盖 `truncated`/`sample_dropped` 语义 | 后者属 E8-2/3/5，E10 只证“样本入库”链路 |
| D9 | bash 脚本为唯一入口、归属 `control-center/scripts/`；`make` 仅别名 | Windows 无 make；`--wipe` 与 `--new-certs` 分开 |
| D10 | dev 轨道默认不跑 agent（A-3）；`--agent --host-network` 为显式逃生口（A-1）；A-2 否决 | 不破坏 9090 仅 loopback 的安全口径 |

## 9. 工作量与里程碑

| 里程碑 | 内容 | 人日 |
|---|---|---|
| M1 | S1/S3/S4/S5 spike，评审材料（本草案 + spike 记录） | 0.5–1 |
| M2 | B：镜像 + Pod 清单 + 日志就绪 | 2 |
| M3 | C：造流器打包 + `chain-check.sh` + 三表断言 | 2 |
| M4 | A：`env-up/check/down` 三脚本 + 幂等与清理 | 1.5 |
| M5 | D：L2 工作流 + L3 工作流 + 失败证据落盘 | 1.5 |
| M6 | 文档：`docs/README.md` 索引、backlog E10 行、ADR 0012–0015、`docs/STATUS.md` 合并后更新 | 0.5 |

合计 ≈7–8 人日 + 评审 0.5 人日；按 `docs/Train0-Plan-6x1.md:34` 的 G5，M6 的 ADR 与评审记录
必须在 G5 检查点前归档。逐文件改动、提交顺序与门禁见
[E10-implementation-plan.md](E10-implementation-plan.md)。

## 10. 交付物清单（已定，按实现计划落地）

新增文件（路径已定；实施顺序与验收见 [E10-implementation-plan.md](E10-implementation-plan.md)）：

| 路径 | 用途 |
|---|---|
| `docs/design/E10-environment-and-harness.md` | 本文（v0.2，决策已定稿） |
| `docs/design/E10-implementation-plan.md` | 实现计划书（WBS、逐文件改动、门禁与提交计划） |
| `docs/design/E8-sample-reporting-plan.md` | E8 上报方案（已从外层 `.tmp/` 移入） |
| `docs/design/E10-review.md` | 评审记录（4 份设计逐条结论 + spike 结果） |
| `probe/Dockerfile.agent` | agent 镜像（D2=B-3，含 `/usr/local/bin/xtask`） |
| `.github/workflows/agent-image.yml` | agent 镜像 glibc/`--version` 冒烟 |
| `.github/workflows/chain.yml` | L2/L3 档位 |
| `control-center/deploy/k3d/k8s/80-agent-pod.yaml` | 特权 agent Pod（D6：固定 machine_id） |
| `control-center/scripts/env-up.sh` / `env-check.sh` / `env-down.sh` | A |
| `control-center/scripts/chain-check.sh` | C 的端到端断言 |
| `control-center/scripts/chain-faildump.sh` | 失败证据落盘到 `out/ci/chain/` |
| `verification/TEST-PLAN.md` 新增用例编号 | E10-1 一键起环境 / E10-2 agent 上报 / E10-3 造流入库 / E10-4 CI 档位（用例编号唯一来源） |
| `docs/adr/0012`–`0015` | 评审后：环境编排 / agent 容器 / 数据面与造流 / CI 档位 |

必须同步的既有文档（单一来源原则，见 `docs/README.md` §1–§2）：

- `docs/README.md`：`docs/design/` 类别已登记（2026-12-01）；本文、实现计划、E8 方案归此类别。
- `docs/backlog.md:28`：E10 行补本文与评审记录链接、状态改 `进行中`。
- `docs/STATUS.md`：合并到 main 后按该文件自述的触发条件更新（`docs/STATUS.md:4`）。
- `control-center/README.md:57`、`:92`、`:169-176`：agent 容器落地后把“还没有的”改掉。
- `CONTRIBUTING.md`：新增命令（`env-up`/`chain-check`）的唯一来源。

## 附录 A：评审检查单（决策已定，评审只需确认口径并归档）

D1–D10 已于 2026-12-01 全部采纳（§8），评审不再逐条决策；只需确认四项设计与实现计划的验收口径。

1. 这 4 份拆法是否覆盖“kind/k3d、agent 容器、veth、造流、CI”？有没有漏“设计评审”本身？
2. B 的镜像归属与 CI 预算谁负责（probe 仓库 vs control-center）？
3. C 的断言口径：只断言“样本入库”，还是也要断言“窗口完整性/幂等”？（后者依赖 E8-2/5）
4. D 的阻断性：k3d 层在 CI 里做阻断是否接受 flaky 成本？
5. 一键起环境是否允许“两条轨道”（dev/train0），还是必须一条命令覆盖全部？
