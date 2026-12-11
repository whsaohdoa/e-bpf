# k3d 开发集群：kubeconfig server 与 `host.docker.internal`

> 注：`e10-check.sh` / `e10-faildump.sh` / `.github/workflows/e10.yml` 自 2026-12-11 起更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`；本文历史 PASS 数字与运行记录保持原样，路径已同步为新名。

- 状态：**已执行**（2026-12-10，by Lead agent；验证记录见 §6）
- 适用对象：在 Docker Desktop（Windows/macOS）上起 k3d 开发集群，换过网络后 `kubectl` 全部不可用
- 涉及文件：`control-center/deploy/k3d/cluster.yaml`、`control-center/scripts/k3d-up.sh`、
  `control-center/scripts/chain-check.sh`、`control-center/scripts/chain-faildump.sh`
- 一句话结论：kubeconfig 的 `server` 若是 `https://host.docker.internal:6550`，它依赖 Docker Desktop
  一次性写进宿主 hosts 的静态 IP 条目；换网后条目不会更新，名字仍能解析但指向已不存在的旧 IP。
  把 `kubeAPI.host` 固定为 `127.0.0.1`，可让 API 地址与宿主机网络变化解耦。

## 1. 前置条件

```bash
cd /d/repos/rust/eBPF/probe/control-center
```

- 宿主机（Windows）：Docker Desktop 已启动，`kubectl`、`k3d` 可用。
- 当前 kubeconfig 已指向 k3d context：`kubectl config current-context` 预期输出 `k3d-cc-train0`。
- 集群名默认 `cc-train0`（`scripts/k3d-up.sh` 的 `CLUSTER`）；集群名不同时，下文所有
  `cc-train0` / `k3d-cc-train0` 按实际替换。
- 有本机 kubeconfig 的写权限；只读排障（§3.2）不需要。

```bash
kubectl version --client
k3d version
kubectl config current-context
```

## 2. 影响面

- 只改本机 kubeconfig 里的 API 地址（以及重建集群时的证书 SAN），不动集群内工作负载。
- `k3d cluster start` 会重启已停止的节点容器；集群内 Pod 重新调度，短暂中断，
  `probe-agent` 需重新上报。
- `kubectl config set-cluster` 只写本机 kubeconfig，可回滚（把 `--server` 改回原值即可）。
- §3.3 路径 3 是边界说明（“不要做什么”），不产生任何改动。
- 回滚前先备份 kubeconfig（见 §5）。

## 3. 步骤

### 3.1 现象与根因：server 为什么是 `host.docker.internal`

事实链：

1. `cluster.yaml` 的 `kubeAPI.host` 不写时按 `0.0.0.0` 处理。k3d 源码 `pkg/client/cluster.go`
   在 `KubeAPI.Host == "0.0.0.0"` 时用 `runtime.GetHost()` 的返回值替换 host；在 Docker Desktop
   （Windows/macOS）上该返回值是 `host.docker.internal`，于是 kubeconfig 写成
   `https://host.docker.internal:6550`。
2. `pkg/client/node.go` 把同一个值追加为 k3s 的 `--tls-san`，所以服务端证书的 SAN 里也是
   `host.docker.internal`。
3. 宿主机能解析这个名字，靠的是 Docker Desktop 一次性写进宿主 hosts（Windows 为
   `C:\Windows\System32\drivers\etc\hosts`）的静态条目，记录的是当时宿主的 IP。
   这是**一次性写入的静态映射，换网时不会更新**。
4. 换网（换 Wi-Fi / 开热点 / 切 VPN）后，`host.docker.internal` 依然“能解析”，但指向已不存在
   的旧 IP。kubectl 连不上 API，而 `k3d cluster list` 里容器可能仍在跑。解析成功反而掩盖了
   问题——报错通常是连接超时 / `no route to host`，不是 `NXDOMAIN`。

确认 hosts 条目（管理员 cmd/PowerShell）：

```bat
findstr /i host.docker.internal C:\Windows\System32\drivers\etc\hosts
```

条目里的 IP 与本机当前网段不一致，就是本文描述的情况。

### 3.2 换网后自查（原样执行）

```bash
# 1) kubeconfig 里实际使用的 server
kubectl config view -o jsonpath='{.clusters[*].cluster.server}'
```

预期（修复后）：唯一一行 `https://127.0.0.1:6550`。若仍是
`https://host.docker.internal:6550`，走 §3.3 路径 2。

```bash
# 2) API 是否真的可用（10s 超时，不要用默认的无限等待）
kubectl get --raw=/readyz --request-timeout=10s
```

预期：输出 `ok`。超时或 `no route to host` 说明 API 地址不可达。

> Git Bash 注意：MSYS 会把形如 `/readyz`、`/usr/local/bin/xtask` 的参数改写成 Windows 路径，
> 于是 `--raw=/readyz` 报 `NotFound`、`kubectl exec` 报 `no such file or directory`。这是 Git Bash
> 的问题，不是脚本的问题，所以脚本里不做平台特判，只让需要保护的脚本自洽：
> `chain-check.sh`/`chain-faildump.sh` 在脚本内整段 `export MSYS2_ARG_CONV_EXCL='*'`；`dev-certs.sh`/
> `migrate.sh`/`k3d-certs.sh`/`env-up.sh`（dev-agent 容器）只在那个 `docker run` 上命令级关掉转换，
> 并用 `winpath`（`lib.sh`，Windows 上即 `cygpath -m`）预先给出宿主路径。直接 `bash scripts/<name>.sh`
> 即可；手工敲单条命令时用 `MSYS_NO_PATHCONV=1` 前缀。**不要全局 export `MSYS2_ARG_CONV_EXCL`**：
> `docker build <context>` 这类纯宿主绝对路径仍依赖默认转换，关掉后 Docker 会拿到 `/d/repos/...`
> 而失败。Linux/macOS 与容器内不需要这些。

```bash
# 3) 证书 SAN 里是否含 127.0.0.1
openssl s_client -connect 127.0.0.1:6550 </dev/null 2>/dev/null | openssl x509 -noout -text | grep -A1 'Subject Alternative Name'
```

预期：`Subject Alternative Name` 段里能看到 `IP Address:127.0.0.1`。这是路径 2 能生效的前提：
`127.0.0.1` 必须在 SAN 里，否则 kubectl 会因证书主机名不匹配而拒绝连接。

### 3.3 三条恢复路径（按适用场景选一条）

**路径 1：`k3d cluster start <name>`**

适用场景：`k3d cluster list` 显示集群 `stopped`（通常是宿主重启 / Docker Desktop 重启后）。

```bash
k3d cluster list
k3d cluster start cc-train0
kubectl get --raw=/readyz --request-timeout=10s   # 等 API 就绪
```

说明：`scripts/k3d-up.sh` 遇到“集群存在但 stopped”时会自动 `k3d cluster start` 并等 API 就绪，
所以正常流程直接跑 `bash scripts/k3d-up.sh` 即可。start 只启容器，不重建集群；
老集群的 kubeconfig 可能仍是 `host.docker.internal`，若 server 不对，继续走路径 2。

**路径 2：归一化 kubeconfig 的 server（老集群）**

适用场景：集群在跑、本机就是集群宿主，但 context 的 server 不是 `https://127.0.0.1:6550`
（老集群，或 hosts 静态条目的 IP 已失效）。

```bash
kubectl config set-cluster "k3d-cc-train0" --server=https://127.0.0.1:6550
kubectl config view -o jsonpath='{.clusters[*].cluster.server}'   # 应为 https://127.0.0.1:6550
```

说明：k3s 服务端证书默认含 `127.0.0.1` 的 SAN（§3.2 第 3 条可验证），6550 是 k3d 映射到宿主
的固定 API 端口，所以把 server 归一化到 `127.0.0.1:6550` 即可在不重建集群的情况下恢复。
`k3d-up.sh` 已内置这一步：context 的 server 不是 `https://127.0.0.1:6550` 时自动执行
`kubectl config set-cluster "k3d-$CLUSTER" --server=https://127.0.0.1:6550` 归一化——兼容老集群，
且不用 k3d v5.9.0 的 `EXPERIMENTAL cluster edit`。

**路径 3：别的机器 / 容器内——不要用这份 kubeconfig**

适用场景：需要在容器（如 `cc-toolbox`、CI 容器）或另一台机器上访问该集群。

原因：`127.0.0.1` 在容器里指容器自己，在别的机器上指那台机器自己，都不可能连到集群。
做法：容器内用 `host.docker.internal` 或 node IP，并确认所用地址在证书 SAN 里；
本 runbook 的 kubeconfig 只服务于“集群宿主”这一种场景。

### 3.4 永久修复：`kubeAPI.host: "127.0.0.1"`

`control-center/deploy/k3d/cluster.yaml` 的 `kubeAPI` 下新增（保留 `hostPort: "6550"`）：

```yaml
kubeAPI:
  host: "127.0.0.1"
  hostPort: "6550"
```

语义：同一个值既进入 kubeconfig 的 `server`，又作为 k3s 的 `--tls-san` 追加，使 API 地址与
宿主机网络变化（换网、IP 变化、hosts 静态条目过期）解耦。

边界：

- `127.0.0.1` **只在“集群宿主”上有效**；这份 kubeconfig 不能拷进容器或别的机器
  （容器内要用 `host.docker.internal` 或 node IP）。
- 改 `cluster.yaml` 不会改写已存在集群的证书/`--tls-san`；**重建集群才生效**。
  老集群用 §3.3 路径 2 归一化 kubeconfig 即可。

### 3.5 脚本侧的配套行为（本次修复）

- `scripts/k3d-up.sh`：集群存在但 stopped 时自动 `k3d cluster start` 并等 API 就绪；随后若 context
  的 server 不是 `https://127.0.0.1:6550`，用 `kubectl config set-cluster` 归一化；`kubectl apply`
  之前先执行 `kubectl get --raw=/readyz --request-timeout=10s` 探针，失败时打印三条恢复路径。
  探针在 `docker compose build` 之前，坏环境不会先白跑几分钟构建。
- `scripts/chain-check.sh`：context 校验之后加了 `kubectl get pod` 前置探针，避免直接落进 180s 的
  Pod wait 超时，把“API 不可达”和“Pod 没起来”区分开。
- `scripts/chain-faildump.sh`：收集 `kubectl config view --minify` 的 server、`k3d cluster list`、
  `probe-agent` 的 imageID 与容器状态，便于事后确认是地址问题还是镜像/容器问题。

## 4. 验证

按顺序执行，全部满足才算恢复：

```bash
cd /d/repos/rust/eBPF/probe/control-center

kubectl config view -o jsonpath='{.clusters[*].cluster.server}'
# 预期：唯一一行 https://127.0.0.1:6550

kubectl get --raw=/readyz --request-timeout=10s
# 预期：ok

openssl s_client -connect 127.0.0.1:6550 </dev/null 2>/dev/null | openssl x509 -noout -text | grep -A1 'Subject Alternative Name'
# 预期：SAN 段含 IP Address:127.0.0.1

kubectl get nodes
# 预期：节点 Ready，无 Connection refused / no route to host
```

端到端复验（需要集群与 agent 就绪）：`bash scripts/chain-check.sh` 输出 `PASS ...`（Git Bash 下无需前缀，
脚本已自处理 MSYS 参数转换，见 §3.2 注）；失败时运行 `bash scripts/chain-faildump.sh` 留档，
先看它收集的 server 与 `k3d cluster list`。

## 5. 回滚

先备份 kubeconfig（Windows 宿主默认 `%USERPROFILE%\.kube\config`）：

```bash
cp ~/.kube/config ~/.kube/config.bak-$(date +%Y%m%d%H%M%S)
```

- 只回滚 server：`kubectl config set-cluster "k3d-cc-train0" --server=https://host.docker.internal:6550`
  （仅当宿主 hosts 条目重新有效时才可用；否则仍会不可达）。
- 回滚 `cluster.yaml`：删除 `host: "127.0.0.1"` 一行；该改动只在新集群创建时生效，
  已有集群需 `k3d cluster delete cc-train0` 后按原配置重建——删除集群会丢集群内状态，先确认没有
  需要保留的 Pod/数据。
- 证书/`--tls-san` 无法单独回滚，只能重建集群。

## 6. 是否已执行

已执行 2026-12-10 by Lead agent，按 §4 顺序复验（Windows 宿主 + Docker Desktop + k3d v5.9.0）：

- 新集群：`kubeAPI.host: "127.0.0.1"` 被 k3d v5.9.0 接受（未触发 schema `hostname` 校验）；
  kubeconfig server 为 `https://127.0.0.1:6550`；服务端证书 SAN 含 `IP Address:127.0.0.1`，
  不再出现 `host.docker.internal`。
- 停机自愈：`k3d cluster stop` 后直接跑 `bash scripts/k3d-up.sh`，日志出现
  `exists but is stopped (servers 0/1); starting it` → `/readyz` 探针通过 → apply 成功。
- 换网模拟：把 server 手工改回 `https://host.docker.internal:6550` 并停集群，再跑 `k3d-up.sh`，
  日志出现 `normalizing kubeconfig server ...`，随后 apply 成功。
- 端到端：`env-up.sh --profile train0 --agent --build` 先构建 agent 镜像（在 k3d-up 之前），
  Pod `2/2 Running`；`chain-check.sh` 6/6 通过；Pod 的 `imageID` 与
  `docker image inspect --format '{{.Id}}' probe-agent:dev` 一致，证明 `--build` 进了集群。
