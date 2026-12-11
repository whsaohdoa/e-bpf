# ADR-0013 特权 agent 容器：独立 Dockerfile.agent + 特权 Pod + 固定 machine_id

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：已接受
- 日期：2026-12-01
- 决策者：Train0 团队
- 影响面：`probe/Dockerfile.agent`、`control-center/deploy/k3d/k8s/80-agent-pod.yaml`、
  `.github/workflows/agent-image.yml`、E10 验收
## 背景（为什么现在必须有决定）

E8 已经把 agent 通道的边界接好：`cc-agents` 命名空间、两个 TLS secret、单向 netpol、
`k3d-agent-check.sh` 只验到“能握手”。但 `cc-agents` 里**没有任何工作负载**——
`control-center/deploy/k3d/k8s/05-agents-namespace.yaml:1-6` 自述“deliberately empty”，
没有 agent 镜像，也没有一个能挂 XDP 的特权容器。于是“agent 上报 → Web 可见”始终没有真机证据，
`control.report_sample` 只会来自测试流量（`control-center/README.md:169-176`）。

设计输入见 `docs/design/E10-environment-and-harness.md:129-230`（设计 B）；
逐文件改动见 `docs/design/E10-implementation-plan.md:52-60`（§3.1 W2）。
## 决策（一句话 + 3–6 条具体条款，可判定）

一句话：新独立镜像 `probe/Dockerfile.agent`（B-3），以特权 Pod 形态跑 `probe-agent`，
machine_id 固定为 `probe-agent` 且不随 Pod 名变化（D2/D6）。

1. **镜像归属 B-3**：`probe/Dockerfile.agent` 多阶段构建，复用 `Dockerfile.ci` 的
   `RUNTIME_BASE`/toolchain 参数；产物 `probe-agent` 与 `xtask` 装到 `/usr/local/bin`；
   新增 `check` stage 跑 `probe-agent --version` 防 glibc 漂移；镜像名 `probe-agent:<ver>`。
   检查点：`docker build -f probe/Dockerfile.agent --target check probe/` 退出 0。
2. **特权 Pod 形态**：initContainer 建 `veth1a`/`veth1b` 并挂 `/sys/fs/bpf`；agent 容器
   `privileged: true`（或精确 `NET_ADMIN`/`BPF`/`PERFMON`/`SYS_RESOURCE`），挂 `agent-tls`
   与 `emptyDir` state，不挂 CSV、不发布端口；另加同镜像 `load` 容器（`sleep infinity`、
   同 netns）供造流 exec。检查点：`kubectl -n cc-agents get pod probe-agent` Ready，
   `kubectl exec -c agent -- bpftool net` 能看到 `veth1a` 上的 XDP（镜像不含 bpftool，故实际检查点
   改为 agent 日志 `[INFO probe::driver] attached XDP program to 'veth1a'`，见评审记录偏差 6）。
3. **身份固定**：`machine_id` 用 env `PROBE_AGENT_MACHINE_ID=probe-agent` 注入，**不用 Pod 名**；
   state 用 `emptyDir`。理由：Deployment/重建会换 Pod 名，等于每次重启多一台机器；
   `control.agent` 按 machine_id 记录身份（`control-center/app/src/main/java/dev/train0/cc/control/AgentControlService.java:94-114`）。
   检查点：S3 起停两次后 `select count(*) from control.agent where machine_id='probe-agent'` 不变。
4. **TLS 走现成 secret**：`cc-agents/agent-tls` 的三个 key `client.crt`/`client.key`/`ca.crt`
   （`control-center/scripts/k3d-certs.sh:9-10`）与 `probe-agent --ca/--cert/--key` 对齐；
   证书 CN 决定 `agent_id`（dev PKI 是 `CN=agent-m1`，`control-center/scripts/dev-certs.sh:72`），
   与 machine_id 是两个字段，验收查询必须先按 machine_id 解析 agent_id。
   检查点：S4 在 Pod 内 `openssl s_client -connect cc-control.cc-train0.svc.cluster.local:9090` 成功。
5. **窗口参数以代码校验为准**：`probe-agent` 要求 `--window-ms ∈ [1000, 60000]` 且
   `grace_ms ≤ window_ms`（`agent/src/bin/probe-agent.rs:51-53`、`:177-181`），设计稿里的
   `WINDOW_MS=200` 会被拒；Pod 实际注入 `WINDOW_MS=1000`、`GRACE_MS=200`、`FLUSH_MS=100`、
   `SCAN_MS=50`（`control-center/deploy/k3d/k8s/80-agent-pod.yaml:92-99`）。检查点：Pod 日志无
   “--window-ms must be between 1000 and 60000” 类错误。
6. **CI 独立冒烟**：`.github/workflows/agent-image.yml` 只构建 + `--version` 冒烟、不推送，
   路径过滤与 `image.yml` 同构；不塞进 `control-center.yml`。检查点：改 `probe/**` 时该
   workflow 触发，改 `control-center/**` 时不触发。
7. **准入写入**：控制面暂无发证/准入 API，`env-up.sh --profile train0 --agent` 会在 import 镜像后、
   apply Pod 前写 `control.agent`（`agent_id` = 证书 CN、`cert_fingerprint` = 证书 DER 的
   SHA-256、`status='active'`，幂等 upsert；`--new-certs` 重跑即重钉指纹）——见
   `control-center/scripts/env-up.sh:163-207` 与评审记录偏差 5。检查点：Pod 日志
   `registered as agent-m1 (machine probe-agent, group )`，`chain-check.sh` PASS。
## 替代方案与被否原因（≥1 条，写清代价）

- **B-1：在 `Dockerfile.ci` 增一个 stage**：同一 toolchain、cache 复用最好，代价是
  `image.yml:44` 的 `timeout-minutes: 120` 要重评（多编一个 agent crate），且 agent 镜像变成
  probe 仓库既有镜像链路的隐式产物，冒烟与导出的边界变模糊。
- **B-2：control-center 侧镜像 + COPY 预构建二进制**：CI 里要先有二进制，且 glibc 匹配风险
  正是 `image.yml` 的 `check` 要防的东西；跨仓库/跨流水线传二进制多一处失败源。
- **Deployment + 持久 PVC**：Pod 名会变，但 machine_id 固定后并非必须；若 S3 证明
  register 仍冲突，再改 StatefulSet 固定 Pod 名 + PVC（设计 §4.3 已写降级口径）。
- **给 cc-control 的 9090 绑 0.0.0.0 让 dev 也能跑 agent**：破坏“9090 仅 loopback/仅 agent
  命名空间可达”的安全口径，A-2 明确否决（ADR-0012 决策 6）。
## 后果（正面/负面/需要配套的动作）

正面：cc-agents 第一次有真实工作负载；镜像可复用于 compose/k3d 两处；固定 machine_id 让
`control.agent` 行数稳定、按 agent 的验收查询可重复。

负面：构建多一个 Rust 镜像（CI 时间与磁盘增加）；Pod `privileged` 扩大攻击面，靠
`75-agent-netpol.yaml` 的单向出向规则与 TLS 客户端证书约束；`emptyDir` 丢 state 后需重新
`record_applied`（可接受，等价新 agent 从 server 取配置）。

配套动作：`agent-image.yml` 进 CI；`env-up.sh --profile train0 --agent` 负责构建/导入镜像并
apply Pod（不进 `kustomization.yaml`，避免普通 `kubectl apply -k` 意外拉起特权容器）；
`docs/design/E10-review.md` 记录设计稿 `window_ms=200` 的偏差。
## 证据（file:line 列表，路径相对仓库根 probe/）

- `docs/design/E10-environment-and-harness.md:136-151`：B-1/B-2/B-3 候选与 D2 决策。
- `docs/design/E10-environment-and-harness.md:153-217`：Pod 清单与要点（bpffs、machine_id、证书）。
- `docs/design/E10-implementation-plan.md:52-60`：W2 的逐文件改动与验收。
- `docs/design/E10-implementation-plan.md:66`：`80-agent-pod.yaml` 的额外交付（`load` 容器）。
- `agent/src/bin/probe-agent.rs:51-53`、`:177-181`：`--window-ms` 合法区间与拒绝逻辑。
- `agent/src/bin/probe-agent.rs:100-101`：`PROBE_AGENT_MACHINE_ID` 环境变量来源。
- `control-center/scripts/k3d-certs.sh:9-10`：`cc-agents/agent-tls` 的三个 key。
- `control-center/scripts/dev-certs.sh:72`：agent 客户端证书 `CN=agent-m1`（决定 `agent_id`）。
- `control-center/app/src/main/java/dev/train0/cc/control/AgentControlService.java:94-114`：register 用 machine_id。
- `probe/Dockerfile.agent:1-30`：多阶段构建与 `--target check`；`control-center/deploy/k3d/k8s/80-agent-pod.yaml:1-20`：Pod 角色分离与 ws 参数。
- `control-center/scripts/env-up.sh:163-207`：准入写入（`agent_certificate_identity` / `enroll_agent_identity`）与 `:323` 调用点。
## 关联（相关 ADR、计划条目 D#/Q#、DoD 条款）

- ADR-0012（env 编排的 `--agent` 开关）、ADR-0014（veth 拓扑与造流）、ADR-0015（CI 档位）。
- 设计 §8 的 D2、D6；实现计划 W2；DoD G2（真机链路入库）与 S1/S3/S4 spike。
