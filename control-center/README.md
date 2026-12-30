# Train 0 控制中心骨架（control-center）

`Train0-Plan-6x1.md` 里控制中心的**可运行投影**：管理面 + 控制面 + Postgres + SPA，
一套 compose 就能起，一套 k3d 清单就能上集群。目标不是把 S1–S3 的功能写完，而是先把
**镜像边界、数据库边界、网络边界**三件事定死——后面的功能都长在这三条边界上。

> 下文引用的 `Train0-Plan-6x1.md` 指仓库内 `docs/Train0-Plan-6x1.md`。

本目录属于 `probe` 仓库，但是一个独立可运行的子项目：只改 `control-center/` 时不需要跑
Rust 的分层测试，反之亦然。两者的接线状态见 `probe/README.md` 顶部两个项目的导航表。

## 1. 四个镜像，各装什么

| 镜像 | 基础镜像 | 装了什么 | 为什么是这些 |
|---|---|---|---|
| `cc-java:dev` | `maven:3.9-eclipse-temurin-21` → `eclipse-temurin:21-jre` | JDK 21（构建阶段）、Maven、JRE 21、curl | 构建与运行分离：运行镜像没有编译器/包管理器，攻击面和体积都小；curl 是 healthcheck 和排障的唯一依赖 |
| `cc-pg:17` | `postgres:17-bookworm` | `psql`/`pg_dump`/`pg_restore`/`pg_isready`/`pgbench`、contrib（pgcrypto、pg_stat_statements、pg_trgm、uuid-ossp） | 官方镜像已自带，不额外装；客户端大版本与服务器一致，`\d` 输出才可对照 |
| `cc-web:dev` | `node:22-alpine` → `nginx:1.27-alpine` | Node（构建期）、npm、nginx、wget | 构建期需要 Node，运行期只需要静态文件 + 反向代理；`wget` 是 alpine 自带，用于 `/healthz` |
| `cc-toolbox:dev` | `postgres:17-bookworm` | psql 17、`curl`、`jq`、`openssl`、`jose`、`make`、`git`、`dig`、`ip` | **唯一**同时具备"造负向 token + 查库 + 算时间"的镜像；基础选 postgres 是为了 psql 17 与服务端同版本 |

关键取舍（第一轮问答的结论，已落到 Dockerfile）：

- **不放 docker CLI / docker.sock 进服务镜像**。Testcontainers 在 k8s 里本来就没有 daemon，
  放进去只会让"集成测试通过"变成假象；集成测试连 compose 的真 Postgres。
- **不放 Redis / Kafka / ELK**。计划明确"不做缓存回退"（`Train0-Plan-6x1.md:41`）、
  outbox 是**表**（`:174-179`）、防重放用**进程内存**（`:139`）。
- **JRE 里没有 keytool 之外的 PKCS12 工具也无所谓**：Spring SSL bundle 用 keytool 生成的
  keystore 即可；需要 PEM ↔ PKCS12 互转时用 cc-toolbox 的 openssl。
- **`jose` 只进 toolbox**：它是造"过期 token / 错 aud / 重放 jti"这些负向用例的工具，
  服务端只需要公钥验签，不需要签发 CLI。
- **uid 事实**：`postgres:17-bookworm` 是 `uid=999`（alpine 版才是 70），k8s 清单里的
  `runAsUser/fsGroup` 按 999 写；`cc-java` 自建 `uid=10001` 非 root 用户。

## 2. 拓扑与端口

```
浏览器 ──:8080──> cc-web (nginx)
                    ├── /            → SPA 静态文件
                    └── /api/        → cc-mgmt:8080
cc-mgmt    :8081──> 管理面（会话、机器、提案、审计查询）
cc-control :8082──> 控制面（PEP、版本、管理面查询）   ← 仅 host loopback / 仅 mgmt 可达
cc-control :9090──> agent 通道（gRPC + mTLS）        ← cc.role=control 独占，clientAuth=REQUIRE
cc-pg      :55432─> mgmt 库 + control 库（同实例，不同库、不同角色）
```

k3d 下同样的名字走 Traefik Ingress，`/api` → `cc-mgmt`，`/` → `cc-web`；
**`/internal/` 与 `/agent/` 不在 Ingress 里**，8080 上控制面只接受 `app=cc-mgmt` 的入站流量
（`deploy/k3d/k8s/70-netpol.yaml`），对应验收步骤 15「bob 不能直连控制中心」。

9090 走独立策略 `allow-control-grpc-from-agents`：k3d 下只放行 `cc-agents` 命名空间
（标签 `cc-train0.io/plane=agents`）里的 agent pod，其余来源一律拒绝，客户端证书仍是第二道门
（mTLS，`clientAuth=REQUIRE`）；**8080 那条没有放宽**。compose 下 cc-control 发布
`127.0.0.1:${CC_CONTROL_GRPC_PORT:-9090}`、k3d 的 Service 有 `grpc/9090` 端口；`cc.role=control`
在该端口上提供原生 gRPC，`cc.role=mgmt` 不注册任何 `BindableService`，所以不监听 9090 ——
`scripts/smoke.sh` 的两条断言分别盯这两个事实。k3d 侧的 agent 命名空间、TLS secret 与 netpol
接线已由 E8 落地（`scripts/k3d-certs.sh`，清单见 `deploy/k3d/k8s/05-agents-namespace.yaml`、
`75-agent-netpol.yaml`）；特权 agent 容器与真机造流由 E10 落地（`probe/Dockerfile.agent` 镜像 +
`deploy/k3d/k8s/80-agent-pod.yaml`，`scripts/env-up.sh --profile train0 --agent` 拉起，
`scripts/chain-check.sh` 断言入库）。

## 3. 快速开始（compose）

```bash
cp .env.example .env          # 可选，默认值即可跑
bash scripts/up.sh            # 构建 + 起栈 + 等 readiness
bash scripts/smoke.sh         # 代理、双角色、种子数据
bash scripts/audit-check.sh   # 审计表 append-only 证据
bash scripts/p95.sh 50        # 顺序采样，G1 预算 3s
bash scripts/migrate.sh mgmt 1   # 迁移 down 演示（回滚 1 个 changeset）
bash scripts/down.sh --wipe   # 停栈并删数据卷（重跑 initdb 的唯一方式）
```

`make up / smoke / p95 / audit-check / migrate DB=mgmt N=1 / psql DB=mgmt / k3d-up` 是同一批脚本
的别名；Windows 没有 make 时直接用 `bash scripts/*.sh`。

### 流量页（S2-7）

在隔离的本地 Compose 开发环境中，于启动前设置 `CC_TRAFFIC_DEV_ENABLED=true`，打开
[`/#traffic`](http://127.0.0.1:8080/#traffic)。浏览器通过管理面的 `/api/traffic/*` 发起只读查询，
管理面通过部署内的 `http://cc-control:8080` 调用控制面。机器名称来自管理库，Agent 与机器的绑定来自
控制库的 `control.agent.machine_id`，用机器 ID 精确关联。仅控制库有绑定记录时仍显示该机器 ID。
窗口事实和实际判决来自上报，历史规则用上报版本解析，样本五元组按上报值展示。

Compose 和 k3d 默认关闭流量查询，管理面返回 `403 traffic_access_restricted`。共享部署启用前需接入
管理面会话认证及组读取权限，按调用者权限生成可见的机器和 Agent 列表，并在服务端对目录、配置状态、
所有聚合、窗口与样本请求逐次校验 Agent 范围。Agent mTLS 用于上报身份；管理面调用者权限由管理面会话提供。
查询字段与分页规则见[查询契约](docs/query-api.md)，画板及差异见[S2-7 设计记录](../docs/design/s2-7-traffic/README.md)。

## 4. k3d

```bash
bash scripts/down.sh              # 两个栈都占 8080，先停 compose
bash scripts/k3d-up.sh            # 建集群 + 发布 TLS secret + 导入镜像 + apply + 等 rollout
bash scripts/k3d-agent-check.sh   # E8 验收：mTLS 握手、8080/9090 跨命名空间拒绝
bash scripts/k3d-down.sh
```

集群名 `cc-train0`，`deploy/k3d/cluster.yaml` 把 8080/8443 映射到 Traefik。
选 k3d 而不是 kind 的原因：k3s 自带 NetworkPolicy 控制器，kind 默认 CNI 不实现 netpol，
而"拒绝 bob 直连控制中心"这条验收必须真的能拒绝。

`k3d-up.sh` 现在会先跑 `k3d-certs.sh`：它把 `dev-certs.sh` 生成的 PKI 发布成两个 secret
（`cc-train0/control-plane-tls` 给服务端、`cc-agents/agent-tls` 给 agent 客户端），证书含
集群内 SAN `cc-control.cc-train0.svc.cluster.local`；旧证书缺这个 SAN 时会自动轮换。
`cc-agents` 命名空间与单向 netpol 在 `deploy/k3d/k8s/05-agents-namespace.yaml`、
`75-agent-netpol.yaml` 里（agent 只能出向 9090，别的都拒）；k3d 下的 agent 容器（特权、挂载
`agent-tls`、同 Pod 内 `veth1a`/`veth1b` 数据面）由 E10 的 `80-agent-pod.yaml` 落地，
`env-up.sh --profile train0 --agent` 负责构建并导入镜像后 apply 它。

## 5. 数据库与迁移

`deploy/images/cc-pg/initdb/` 只做**一次**、且只做**权限形状**的事（superuser 才能做）：

| 文件 | 内容 |
|---|---|
| `00-roles.sh` | `cc_migrator` / `cc_app` / `cc_audit` / `cc_ro` 四个登录角色，密码来自环境变量 |
| `10-databases.sql` | `mgmt`、`control` 两个库，owner 都是 `cc_migrator` |
| `20-schemas.sql` | 两个库各自的 schema、`DEFAULT PRIVILEGES`（建表即授权）、pgcrypto |

因此 **Liquibase 永远不需要 superuser**：迁移用 `cc_migrator`，运行用 `cc_app`。

- 迁移 **up**：服务启动时自动执行（`spring.liquibase.*`）；也可 `scripts/migrate.sh <db> up`。
- 迁移 **down**：`scripts/migrate.sh <db> <n>`，用同一个 changelog 的 `--rollback` 段，
  在一次性 Maven 容器里跑 `liquibase:rollback`，Liquibase 版本由 Boot BOM 管，与运行期一致。
  实测回滚 1 个 changeset 后 `databasechangelog` 4→3、种子行 5→0，再 `up` 回到 4→5。
  两个必须显式给的参数：`-Dliquibase.defaultSchemaName=<db>`（否则 Liquibase 在 `public`
  里找 `DATABASECHANGELOG`，判定“0 changesets rolled back”却仍以 0 退出）与 changelog 头部的
  `logicalFilePath`（让服务走 classpath、脚本走文件系统时记录同一个 changeset 身份）。
- 审计表 `mgmt.audit` 双保险：`BEFORE UPDATE OR DELETE` 触发器 + 对 `cc_app`
  `REVOKE UPDATE, DELETE, TRUNCATE`。`scripts/audit-check.sh` 对 UPDATE/DELETE/TRUNCATE 三条都断言失败。
  触发器的 plpgsql 函数体放在 initdb（`20-schemas.sql`），因为 Liquibase 的 formatted SQL
  切分器会把 `$$ ... $$` 截断成 "Unterminated dollar quote"；changelog 里只留单条
  `CREATE TRIGGER`，不含内嵌分号。
- 上报幂等键 `(agent_id, window_id, key_hash)` 已建在 `control.report` 上；防重放按计划留在内存，
  不建表。

## 6. 已经有的 vs 还没有的

本节按“已有/还没有”陈述边界；逐项当前状态的唯一权威是 `docs/STATUS.md`。

已有：两个角色共用一个 jar（`CC_ROLE=mgmt|control`）、健康/就绪探针、SPA 只读视图、
种子数据（admin/aud/alice/bob/carol、g1/g2、m1/m2）、审计只追加、outbox 表结构、
两库物理隔离、compose + k3d 两套部署、全程 UTC、`control.agent.v2.AgentControl` gRPC
服务端（9090，mTLS `clientAuth=REQUIRE`；Watch 仍 `UNIMPLEMENTED`）、k3d 的 `cc-agents`
命名空间 + 两个 TLS secret + 9090 单向放行（E8，`scripts/k3d-agent-check.sh` 验收）+
特权 `probe-agent` Pod（E10：固定 machine_id、Pod 内 veth 对、`chain-check.sh` 断言三表入库 + 查询 API 对账）、
一键环境编排（E10：`scripts/env-up.sh`/`env-check.sh`/`env-down.sh`）、CI 档位
（`.github/workflows/chain.yml`：L2 控制面冒烟 PR 阻断、L3 全链路真机验收 nightly 非阻断）、
**只读流量查询 API**（`/internal/v1/traffic/{summary,timeseries,topn,windows,samples}`，
按源前缀级口径查询 `control.report`/`report_window`/`report_sample`，契约见 `docs/query-api.md`；
无鉴权、靠 netpol/loopback 限制；不返回精确 `src_addr/src_port`，`five_tuple` 仅展示；
实测 1000 窗口/30 天 `summary` P95≈90ms）。
Agent 配置生效状态与目标版本回执可通过 `/internal/v1/agents/config-status` 查询。
历史判决与规则身份可通过 `/internal/v1/traffic/window-rules` 和 `/internal/v1/traffic/rule-summary` 查询，
见 [内部查询 API](docs/query-api.md)。

配置发布支持 E6-c 的 `frag_policy`（0=DROP，1=PASS）和 `frag_ttl_ms`（显式 1–4294967295 ms）。
支持 E6-c 的 Agent 在字段省略时使用 DROP 和 2000 ms。字段非法返回 HTTP 400 /
`config.invalid_document`，schema 不支持返回 HTTP 400 / `config.schema_unsupported`。
分片能力以 `capabilities.fragment_config=true` 为准，Pre-E6-c Agent 可忽略这些字段并正常 ACK。
回滚时将先前有效文档重新发布成新版本，对照目标版本、已应用版本和 ACK 确认结果。

还没有（对应计划后续切片，不假装完成）：

- 登录/会话/JWT 签发与校验、jti 内存防重放（S1-2）
- `/api/proposals`、`/internal/v1/audit/events` 的实际实现（S1-3）；发布路径已有
  `ConfigPublisher`（编码一次 + 校验 + 审计同事务）和**未鉴权**的
  `POST /internal/v1/config-versions`（只在 `cc.role=control` 注册，靠 netpol 与 loopback 限制，
  是计划 §12-D3 的备选分支）；`/agent/v1/*` 这个
  REST 形态不会再做，agent 通道已改为 gRPC（见下一行）
- gRPC `control.agent.v2.AgentControl`：六个方法已实现（Register / Heartbeat / GetConfig /
  AckConfig / ReportWindows / GetCursor；契约见 `docs/Control-Agent-API-v2.md`，proto 在
  `probe/agent/proto/control.proto`），**还缺 `Watch`**（仍返回 `UNIMPLEMENTED`）；9090 已要求
  TLS `clientAuth=REQUIRE`（单一 CA，无吊销列表），**还缺**设备证书签发与 CN 绑定（S2）。
  配套 schema 已就位（`control-006…011`：agent 侧列、`config_version.document` 改 `bytea`；`control-011` 给 `report_sample.key_hash` 加 32 字节 `CHECK`；
  report/report_window/report_sample/config_ack），结构断言在 `scripts/db-verify.sql`
- 6 个负向验收用例（`Train0-Plan-6x1.md:36`）目前只有 `/api/machines` 一条形状断言
- 流量查询 API 的配套运维观测与 CI 验收（O5/WP5）：**CI 验收已做（本分支）**——`chain-check.sh` step 7 做 API/PG 对账、L3 已接入；运维观测仍缺，样本分区保留（O4/WP4）、Watch（O3/WP3）仍未做；
  查询 API 本身无鉴权（与现有 `/internal/v1/*` 一致），只在 `cc.role=control` 注册
- 种子里的 `password_hash` 是 `!pending` 占位，S1-2 换 Argon2id，不允许手写 hash

## 7. 目录

```
app/                     Maven 单模块 cc-service（Boot 4.1.2 / Java 21）
  src/main/resources/db/{mgmt,control}/changelog.sql   Liquibase formatted SQL
web/                     Vite + React SPA（dev 代理 /api → 127.0.0.1:8081）
deploy/images/           四个镜像的 Dockerfile + cc-pg initdb + nginx.conf
deploy/k3d/              cluster.yaml + k8s/ 清单（kustomize；含 05-agents-namespace.yaml、75-agent-netpol.yaml、80-agent-pod.yaml）
scripts/                 up/down/smoke/p95/audit-check/migrate/psql/k3d-up/k3d-down/k3d-certs/k3d-agent-check，以及全链路验收的 env-up/env-check/env-down/chain-check/chain-faildump（原 E10）
compose.yaml             cc-pg / cc-mgmt / cc-control / cc-web / cc-toolbox(profile tools)
```

## 8. 已知限制

- 控制面在 compose 下暴露 `127.0.0.1:8082`，只为本地排障；k3d 下没有任何对外路径。
- 单实例假设原样保留（内存防重放、单副本 StatefulSet），这是计划明确的范围。
- `cc-toolbox` 需要 `--profile tools` 才起，且不挂 docker.sock：它查库、造 token，不编排容器。
- 首次 `migrate.sh` 会在容器里下载 Liquibase 插件，几分钟；之后有 Maven 缓存则很快。
- **CI 分两档（E10 设计，现全链路验收）**：`.github/workflows/control-center.yml` 仍只跑「不装 Docker 的校验」
  （`mvn package`、`npm ci && npm run build`、compose/kustomize 清单与脚本语法）；E10 新增
  `.github/workflows/chain.yml`——L2 控制面冒烟在 PR 上**阻断**，跑 `docker compose build` 四镜像 +
  `scripts/up.sh`/`smoke.sh`/`audit-check.sh`；L3 只在 nightly/手动触发、`continue-on-error`
  **非阻断**，起 k3d + 特权 agent 并跑 `chain-check.sh`（七步，末步对账查询 API），把 `out/ci/chain/` 作为 artifact 留档。
  所以 CI 绿只代表 compose 栈能起；k3d 真机链路仍是报告态（S2 观察期，见 ADR-0015）。截至
  2026-12-09 核对：L2 已在 main 绿（push 48100785371、PR #20 档均 success，四镜像 build → up →
  smoke → audit 全过）；L3 经 PR #17 的 `workflow_dispatch`（run 46924833712）首次实跑 PASS，
  E8-5 合入后 main 的 dispatch 档（run 48106659294）再次 PASS 并覆盖样本上报：
  `PASS report_window=5 report=423 report_sample=23 truncated=PASS`。真机重启导致的 boot epoch
  提升仍未验收（见 `verification/REPORT-e8.md` §4）。
- **E8 样本上报 + E10 特权 agent 容器（现全链路验收）**：`probe-agent` 会说 gRPC 并上报窗口聚合与样本
  （E8，见 `probe/README.md` 的「控制面通信」），`AgentControl` 服务端已就绪；k3d 侧有
  `cc-agents` 命名空间（`deploy/k3d/k8s/05-agents-namespace.yaml`）、两个 TLS secret
  （`scripts/k3d-certs.sh` 把 `dev-certs.sh` 的 PKI 发布为 `cc-train0/control-plane-tls` 与
  `cc-agents/agent-tls`，含集群内 SAN）、单向 netpol（`deploy/k3d/k8s/75-agent-netpol.yaml`）
  与特权 Pod（`deploy/k3d/k8s/80-agent-pod.yaml`：固定 `machine_id=probe-agent`、`veth1a` 挂
  XDP、同 Pod 的 `load` 容器从 `veth1b` 造流）；`scripts/env-up.sh --profile train0 --agent`
  一条命令拉起。样本经 `control-011` 的 32 B `key_hash` CHECK 落 `report_sample` 表；
  `scripts/chain-check.sh` 七步断言：Pod Ready → 第一批上报 → 三表有行 → 引用完整性 0 orphan →
  `report_sample` 与 `report` 字段级对账 0 mismatched → `truncated` 端到端（短命第二实例、
  不同 `machine_id`、`--iface lo`、`--max-samples-per-window 1`）→ 查询 API 与 PG 对账
  （summary/windows/samples/timeseries/topn + 3 个负向）。汇总输出
  `PASS report_window=N report=M report_sample=K truncated=PASS|SKIP query=ok`；Pod 不可用时 step6
  输出 `truncated=SKIP`（SKIP 不伪造 PASS）。**E8-5 本地 k3d 实跑
  `PASS report_window=8 report=433 report_sample=33 truncated=PASS` 且 0 mismatched**，
  证据见 `verification/REPORT-e8.md` 与 `verification/REPORT-e10.md`，`Watch` 仍
  `UNIMPLEMENTED`（流式订阅留到后续迭代）。
- **配置与规则归因对账**：在独立测试环境用旧 Agent 运行 `bash scripts/chain-config-check.sh --legacy`，
  用新版 Agent 运行 `bash scripts/chain-config-check.sh`。脚本通过 TCP/80 和未解析 UDP 非首片
  对账 PostgreSQL 与查询 API 的版本、规则索引、判决和包数。新版脚本还注入非法测试文档，
  验证 `REJECTED` 后继续按已应用版本上报，再以更高版本重新发布有效配置。专用组、版本和窗口留在测试库中。
  命令及结果见 [E6 验收报告](../verification/REPORT-e6.md#9-e6-c-控制中心发布与混合版本验收)。
- **k3d 开发集群换网后 kubectl 不可用**：kubeconfig 的 server 若为
  `https://host.docker.internal:6550`，它依赖 Docker Desktop 一次性写入的宿主 hosts 静态条目，
  换网后不会更新；自查命令与三条恢复路径见 [`docs/runbooks/k3d-dev-env.md`](../docs/runbooks/k3d-dev-env.md)。
