# 贡献指南（probe）

面向在本仓库改代码的人和 AI agent：只回答“改哪里、跑什么、哪里会踩坑”。
外部使用说明在 `README.md`，硬性约定与禁区在 `AGENTS.md`。

## 1. 环境

| 事实 | 说明 |
|---|---|
| git 根 = 本目录 | 工作区外层（`D:\repos\rust\eBPF`）不是仓库；文档与 `verification/` 产物都在仓库内，外层只剩 `out/`、`.tmp/` |
| 宿主没有 Rust 工具链 | Windows 宿主没有 `cargo`/`rustup`，所有 Rust 命令都在容器里跑 |
| 开发容器 | `docker compose` 服务名 `aya-dev`，特权 + host 网络 + memlock 无限制，工作目录 `/workspace` |
| 路径映射 | 宿主工作区 ↔ 容器 `/workspace`，因此仓库在容器里是 `/workspace/probe` |

```bash
docker compose exec aya-dev bash -lc 'cd /workspace/probe && <cmd>'
```

`docker-compose.yml` 的默认挂载是 `probe/` 自身；当前开发容器把**外层目录**挂到 `/workspace`
（所以 `/workspace/probe` 就是仓库）。若按默认值只挂 `probe/`，真机脚本依赖的 `/workspace/probe`
不存在，需要用 `AYA_DEV_WORKSPACE_HOST` 指到外层；脚本与产物都在仓库 `probe/verification/` 内，
外层 `verification/` 已于 2026-11-18 删除，不再需要。

### aya-dev 镜像与 actionlint

镜像内置 `actionlint`（1.7.12）：`Dockerfile` 用
`COPY --from=rhysd/actionlint:latest /usr/local/bin/actionlint /usr/local/bin/actionlint`
从官方镜像复制静态二进制，而不是在构建时下载 GitHub release（本机到 GitHub 的下载会超时，该镜像已在本机、离线可用）。
**前置**：构建机上已有该镜像。本机已具备，**不要重复拉取**（直连 Docker Hub 可能超时）；换机器时用
`docker pull`，拉不通就从有镜像的机器导出再导入：

```bash
docker pull rhysd/actionlint:latest
# 离线搬运：有镜像的机器上 docker save rhysd/actionlint:latest -o actionlint.tar，目标机 docker load -i actionlint.tar
```

改了 `Dockerfile` 后重建，并让运行中的容器切到新镜像（仓库根目录执行）：

```bash
docker compose build aya-dev
docker compose up -d          # 重建不会自动切换运行中的容器，旧容器仍跑旧镜像
```

镜像名/标签由 `.env` 的 `AYA_DEV_IMAGE` / `AYA_DEV_IMAGE_TAG` 决定，构建用的 Dockerfile 由 `AYA_DEV_DOCKERFILE` 决定。
agent 侧等价于 `docker build -t aya-dev:ubuntu24.04-llvm23 -f Dockerfile .`，构建参数取 `.env` 的镜像值
（即 `docker-compose.yml` 里 `build.args` 那一组）；dsh 环境用 `docker_*` 工具执行，不要走宿主 shell（宿主没有 docker CLI）。

验证：

```bash
docker compose exec aya-dev bash -lc 'actionlint --version'
# 预期：1.7.12

docker compose exec aya-dev bash -lc 'cd /workspace/probe && actionlint -no-color .github/workflows/*.yml'
# 预期：无输出、退出码 0。当前 5 个 workflow（agent-image / ci / control-center / e10 / image）全部通过
```

不想动运行中的容器时，也可起一次性容器验证：`docker run --rm aya-dev:ubuntu24.04-llvm23 actionlint --version`。

回滚（镜像里不再带 actionlint）：把旧版 Dockerfile 另存为例如 `Dockerfile.legacy`，在 `.env` 写
`AYA_DEV_DOCKERFILE=Dockerfile.legacy`，再 `docker compose build aya-dev`；删掉该行即切回。

CI 注意：`.github/workflows/image.yml` 与 `agent-image.yml` 构建的是 `Dockerfile.ci` / `Dockerfile.agent`，
**不构建**根 `Dockerfile`，所以 CI 不需要 `rhysd/actionlint` 镜像；但这两个 workflow 的 `paths` 含 `Dockerfile`，
改根 Dockerfile 会触发它们各跑一遍。若将来在 CI 里构建 aya-dev，构建机必须先有 `rhysd/actionlint:latest`
（能访问 Docker Hub 或预加载），arm64 构建机还需要对应平台的该镜像。

## 2. 构建与运行

```bash
cargo build --release
sudo -E ./target/release/probe --iface veth0 \
    --sink csv --out /workspace/packets.csv --agg-out /workspace/aggregates.csv \
    --window-ms 10000 --grace-ms 2000 --scan-ms 1000 \
    --src-prefix-v4 24 --src-prefix-v6 64 --flush-ms 200 --append
```

- `probe/build.rs` 会嵌套构建 `probe-ebpf` 并把对象嵌进二进制：改了 `probe-common`/`probe-ebpf`
  之后**必须重新 `cargo build`**，不能只替换二进制里的对象。覆盖率场景由
  `scripts/ci/coverage.sh` 通过 `PROBE_EBPF_PREBUILT` 逃生口跳过嵌套构建，取值是
  `cargo xtask bpf` 的契约产物 `target/bpfel-unknown-none/debug/probe`；
  `target/*/build/probe-*/out/probe` 只是 build script 的副作用，不能当契约路径。
- 加载 XDP 需要特权，`cargo test`/`cargo run` 不需要。`.cargo/config.toml` 里已无全局
  `runner = "sudo -E"`（它曾让单测也依赖密码提示，并掩盖了“只有加载 eBPF 才需要特权”），
  特权只属于 e2e/attach。
- edition 2024；`rustfmt.toml` 开了 `group_imports=StdExternalCrate`、`imports_granularity=Crate`、
  `unstable_features`，只有 nightly rustfmt 生效。`scripts/ci/fmt.sh` 找不到 nightly 时回落
  stable 并打印三条 `unstable features ... only available in nightly` 警告——此时 import 布局
  其实没被检查，改过 import 要人工确认。
- 新依赖加到 `[workspace.dependencies]`，默认 `default-features = false`；不要往 `probe-ebpf`
  引入仅宿主可用的 crate。
- `agent` 的 `build.rs` 编译 `agent/proto/control.proto`。`protoc` **不在** Rust 工具链里，
  但构建脚本用的是 `protoc-bin-vendored` 自带的二进制和 well-known-type include，
  不依赖宿主机装的 protobuf（Ubuntu 上 `protobuf-compiler` 并不带
  `google/protobuf/timestamp.proto`，带它的是 `libprotobuf-dev`）。所以本地和 CI
  都不需要额外 `apt-get install`；首次构建会随 Cargo 依赖下载对应平台的 protoc。

### rust-analyzer 的 E0152

`probe-ebpf` 的 panic handler 只在真正的 BPF 目标上定义：

```rust
#[cfg(all(not(test), target_arch = "bpf"))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! { loop {} }
```

原因是 `probe` 启用了 `probe-common/user` → `aya` → `std`；当 rust-analyzer 或
`cargo check -p probe -p probe-ebpf` 以 host target + workspace 特征统一去分析
`probe-ebpf` 时，std 已经提供 `panic_impl`，再定义一次就会报“found duplicate lang
item `panic_impl`”。真实 eBPF 构建使用 `--target bpfel-unknown-none` +
`-Z build-std=core`，没有 std，仍然需要该 handler。`target_arch = "bpf"` 正好区分这
两种视图，不改变生成的 eBPF 对象。这个 `#[cfg]` 不能删。

### 开发期造流器 `traffic`

`traffic` 是独立的开发/验收期 crate（定位、权限边界见 [README.md](README.md#开发期造流器-traffic)，
场景与字段语义见 [traffic/README.md](traffic/README.md)）。构建与测试：

```bash
cargo build --release -p traffic                        # 二进制在 target/release/traffic
cargo test -p traffic                                   # L0 单测 + CLI 测试，不需要特权
cargo clippy -p traffic --all-targets -- -D warnings
cargo xtask test --layer l0                             # 含 traffic 的分层 L0
```

常用命令（`bin=${CARGO_TARGET_DIR:-target}/release/traffic`；在 `aya-dev` 内、仓库根执行）：

```bash
# 预演 / 回环 UDP 造流（普通用户）
"$bin" send --scenario traffic/examples/local.toml --dry-run
"$bin" send --scenario traffic/examples/local.toml --pps 1000 --secs 1 --stats ndjson
"$bin" send --scenario traffic/examples/local.toml --control-stdin   # 逐行 pause / resume / rate N / stop

# 原始帧发送（AF_PACKET，需要 CAP_NET_RAW；veth 发送端与挂好 XDP 的接收端由调用方准备）
"$bin" send --scenario <scenario.toml> --raw --iface <veth-tx> --pps 10000 --secs 10 --threads 1
"$bin" send --scenario <scenario.toml> --raw --iface <veth-tx> --pps 200000 --secs 60 --threads 4

# classic pcap 回放（默认 --speed 1；--speed 与 --rate 互斥；--dry-run 不需要接口）
"$bin" replay <file.pcap> --speed 1 --iface <veth-tx> --secs 5
"$bin" replay <file.pcap> --rate 5000 --dry-run --stats ndjson

# 离线对账（使用已关闭的 aggregates.csv）
"$bin" verify --scenario <scenario.toml> --csv <aggregates.csv> --window-ms 10000 --iface <iface>

# 只读观测台（只监听 IPv4 回环；token 不落日志、不进 URL）
"$bin" send --scenario traffic/examples/local.toml --pps 1000 --secs 5 --stats ndjson > out/traffic.ndjson
TRAFFIC_WATCH_TOKEN=change-me "$bin" watch --state out/traffic.ndjson --listen 127.0.0.1:0
```

W4/W7 的 veth 测量、200k pps 目标与三方对账、W5/W6 的 GT 用例和 W7 真机未验证项见
[REPORT-e11.md](verification/REPORT-e11.md)；veth 演练需要特权容器，时序/性能阈值不作为 CI 门禁。

## 3. 测试与门禁

全部宿主侧测试不需要特权、不需要内核：

| 层 | 命令 | 内容 |
|---|---|---|
| L0 | `cargo xtask test --layer l0` | agent / probe / probe-common / traffic 的 crate 单测与 ABI 布局；traffic 覆盖 GT 造流、解析、控制台与对账逻辑 |
| L1 | `cargo xtask test --layer l1` | CLI 契约：`probe/tests/csv_schema.rs`（列序、表头、退出码） |
| L2 | `cargo xtask test --layer l2` | 进程内管线 P-01…P-18：假 AGG map、可脚本化 ringbuf、内存 sink、注入时钟 |
| L3 | `cargo xtask e2e` | 特权真机驱动 `probe/tests/e2e.rs`，E-01…E-12 |
| agent | `cargo xtask test --layer agent` | `-p agent --tests`：进程内 TLS 假控制面 + agent 状态机（不需要 root、不碰内核） |

`cargo xtask test`（不带 `--layer`）按 L0→L1→L2→agent 跑全部；优先用 `cargo nextest`
（`--profile ci` 额外写 JUnit），未安装时自动回落 `cargo test`。`cargo xtask report`
汇总上一次 JUnit。`cargo xtask soak` 仍是占位。

改完代码至少跑到对应行：

```bash
bash scripts/ci/run.sh bash scripts/ci/fmt.sh                                   # nightly rustfmt
bash scripts/ci/run.sh cargo clippy --workspace --exclude probe-ebpf --all-targets -- -D warnings
bash scripts/ci/run.sh cargo xtask test --layer all
bash scripts/ci/run.sh cargo test --doc --workspace
bash scripts/ci/run.sh bash scripts/ci/coverage.sh                             # 需要覆盖率时
```

| 改动范围 | 必跑 |
|---|---|
| `aggregate.rs` / `sink.rs` / `ports.rs` 纯逻辑 | `--layer l0` |
| `pipeline.rs` / CSV 语义 / 窗口关闭 | `--layer l2` |
| CLI 参数、退出码、列序契约 | `--layer l1` |
| `probe-common` ABI 或 `probe-ebpf` | `cargo xtask bpf` + `--layer l0` |
| attach / 内核路径 / 性能 | `cargo xtask e2e`（特权容器）；性能对比用 `cargo xtask e2e --legacy` |

L3 用例（`cargo xtask e2e [--case E-0N] [--jobs N]`，默认 `-j 4`，全绿约 10–20 秒）：

| 用例 | 覆盖内容 |
|---|---|
| E-01 | attach 生命周期：`bpftool net` 先无后有、`run_cnt` 增长、SIGTERM 后无残留 |
| E-02 | 100 帧落进单个 200 ms 窗口：`Σcount=100`、`packets_total=100`、无迟到/畸形 |
| E-03 | 16 条固定帧矩阵逐条对照 `tests/fixtures/frames/index.tsv`（9 收 7 拒） |
| E-04 | SIGTERM 打断未关闭窗口：写出 `window_complete=0` 的 partial 行，统计完整 |
| E-05 | `CONFIG` 版本不匹配：`STATS[CONFIG_MISSING]` 累加，仍 `XDP_PASS`、计数不丢 |
| E-06 | `--features small-maps`（AGG=1024）+ 1100 个键：`agg_overflow>0` 且键数守恒 |
| E-07 | 两个 probe 分挂 veth 两端共写一份 CSV（`--append`）：一条 header、两个 iface、无错行 |
| E-08 | 单条 BLOCK 规则与未命中对照，核对 UDP 接收端、聚合和计数 |
| E-09 | 同一流量跨代切换规则，核对 apply 时旧窗落盘、新窗判决及退出统计 |
| E-10 | IPv4/IPv6 分片缓存，端口规则、聚合归并、乱序、TTL 和 ID 复用 |
| E-11 | 未解析分片 drop/pass、伪造首片和 IPv6 原子分片边界 |
| E-12 | TCP/UDP 流观测，核对同流多核、空闲 TTL、容量回收、跨窗口/规则代、BLOCK 和不可判定 L4。两颗可用 CPU；将已存在的流时间写为过去以验证 TTL |

单跑规则回归用 `cargo xtask e2e --case E-08` 或 `cargo xtask e2e --case E-09`。
流观测开关的同环境性能与收包对账用 `PROBE_FLOW_PERF=1 cargo xtask e2e --case E-12 --jobs 1`，
输出到 `target/e2e/e12/flow-perf.tsv`。

发帧器由 `cargo xtask send --iface IF [--count N]` 暴露，与用例共用 `testkit` 的 AF_PACKET 实现。
每个用例自建唯一命名的 veth 对与 `target/e2e/<case>/` 产物目录，`Drop` 负责清理；断言全在
Rust 里，没有固定 `sleep`（需要对齐窗口边界时用 `clock_gettime(CLOCK_MONOTONIC)`）。

已知坑：

- **陈旧 `target/`**：`cargo xtask test` 报 `cannot start cargo: No such file or directory (os error 2)`
  是 `xtask` 二进制里烙进了旧的 `CARGO_MANIFEST_DIR`（曾为 `/host/probe`），`workspace_root()`
  切目录失败。修法：`touch xtask/src/main.rs && cargo build -p xtask` 后重跑。
- **nextest 可选**：容器未装 `cargo-nextest` 时没有分层 JUnit，`cargo xtask report` 为空；
  需要报告先 `cargo install cargo-nextest --locked`。
- **覆盖率不是门禁**：`scripts/ci/coverage.sh` 目前只产 `target/lcov.info` 并上传，
  `COVERAGE_MIN_LINES` 未设，`main.rs`/`app.rs` 被排除。

CI 怎么分工（`.github/workflows/ci.yml`）：`changes` 用 paths-filter 判断这次改动落在哪一半仓库，
`fast`（fmt/clippy/L0–L2/doc/coverage）只在 Rust 相关路径变化时跑，`bpf` 的范围更窄
（`probe-ebpf/**`、`probe-common/**`、`Cargo.*`、`rust-toolchain*`、`xtask/**`），`gate` **恒执行**，
把 skipped 视作通过——分支保护只需要求 `gate` 一个检查。改 `control-center/**` 走
`control-center.yml`，不触发 Rust 侧；`workflow_dispatch` 视为「全部改过」，所有 job 都跑。

## 4. 代码地图

```
probe-common/src/lib.rs   # 唯一 ABI：SampleEvent / AggKey / AggValue / ProbeConfig + 布局单测（no_std）
probe-ebpf/src/main.rs    # XDP 数据面：parse → CONFIG → per-CPU AGG → 首包样本 → STATS
probe/src/main.rs         # 8 行薄壳，调 probe::app::main()
probe/src/app.rs          # CLI 校验、加载/attach、tokio 主循环（不可进程内测）
probe/src/pipeline.rs     # Session：drain → 关窗 → 写 CSV → 统计（L2 主要被测对象）
probe/src/aggregate.rs    # 纯逻辑：窗口水位线、per-CPU 槽位合并、样本去重、时钟格式化
probe/src/ports.rs        # AggStore / SampleSource / TimeSource 端口 + aya 适配
probe/src/sink.rs         # Event / Sink / AggSink + 两个 CSV 后端 + 工厂
probe/tests/csv_schema.rs # L1：CLI/CSV 列序契约
probe/tests/pipeline.rs   # L2：进程内管线用例
probe/tests/e2e.rs        # L3：特权真机用例（L0–L2 不跑）
probe/src/driver.rs       # 可驱动门面：attach/替换配置，`probe` 与 `probe-agent` 共用
agent/proto/control.proto # 控制面 gRPC 契约（proto 是唯一 schema；说明文档在 docs/Control-Agent-API-v2.md）
agent/src/agent_loop.rs   # 状态机：Register→GetCursor→GetConfig→校验→apply→Ack→心跳/上报/Watch
agent/src/client/         # `ControlClient`：mTLS 通道与七个 RPC 的类型化封装
agent/src/mock/           # 进程内假控制面：TLS 服务端、rcgen 证书、HTTP admin（dev-only）
agent/src/bin/            # `probe-agent`（agent 本体）与 `control-mock`（假控制面）
testkit/                  # e2e 共用件：AF_PACKET 发帧、veth/命名空间辅助、CSV 断言
xtask/                    # `cargo xtask`：test / bpf / e2e / send / report / soak / coverage
scripts/ci/               # run.sh（CI 环境变量）、fmt.sh、install-toolchain.sh、coverage.sh
verification/             # TEST-PLAN.md、各阶段 REPORT-*.md、run_perf.sh（CSV/日志忽略）
```

端口化边界：内核交互只留在 `app.rs`/`ports.rs`，可测逻辑进 `pipeline`/`aggregate`，
用假 `AggStore`、脚本化 ringbuf、注入时钟。改 `probe-common` 的布局 = 同步改
`README.md` 的 ABI 表 + 布局单测 + 兼容政策；CSV 列序改动 = 同步改 README 与 L1/L2 断言。

## 5. 本机环境相关的注意事项

- `/workspace` 是 bind mount（Windows 9p/drvfs），只保证 `flush(2)` 级别，不额外 `fsync` 每个批次。
- WSL2 下 attach 用 `XdpMode::default()`：本环境 veth 走 driver 模式、`lo` 走 generic。
  目标网卡不支持 native XDP 时要把 `XdpMode` 改为 `Skb`；native 模式未验证。
- AGG 内存随 CPU 数放大（每键 `32 B × CPU 数`）；容器 CPU 数变化会显著改变占用，
  20 vCPU 全量 131072 键约 95 MiB。

## 6. 控制中心（control-center）

`control-center/` 是独立的 Spring + Postgres + SPA + k3d 子项目，入口是它自己的 README，
约定与“还没有的”清单都在那里。构建入口：

```bash
bash control-center/scripts/up.sh        # 构建 + 起 compose 栈 + 等 readiness
bash control-center/scripts/smoke.sh     # 代理、双角色、种子数据
bash control-center/Makefile             # make up/smoke/p95/audit-check/migrate/psql/k3d-up
```

- **宿主 JDK 是 17，项目要 21**（`app/pom.xml:21`）：直接在宿主 `mvn package` 会因 target 21 失败，
  用 `make test`（内部 `docker run maven:3.9-eclipse-temurin-21`）或 `scripts/*.sh`。
- 宿主没有 `make`，Windows 下用 Git Bash 直接调 `scripts/*.sh`。
- 该目录有自己的 workflow `.github/workflows/control-center.yml`：只改 `control-center/**` 时跑
  `mvn -B -ntp -DskipTests package`、`npm ci && npm run build`、`docker compose config -q`、
  `kubectl kustomize deploy/k3d/k8s` 与 `bash -n scripts/*.sh`；E10 设计起另有两个档位见
  `.github/workflows/chain.yml`（L2 控制面冒烟 PR 阻断、L3 全链路真机验收 nightly 非阻断）。

### 6.1 全链路验收环境（原 E10）：`env-up` / `env-check` / `env-down` / `chain-check`（命令唯一来源）

本小节是这四个命令的**唯一来源**；`control-center/Makefile` 只是同名薄别名（如
`make env-up PROFILE=dev`），别处不再复制命令细节。脚本是 bash，Windows 下用 Git Bash 或
WSL 执行。

前置条件：Docker Desktop + Compose v2；`--profile train0` 另需 k3d v5.9.0、kubectl、
本机 8G 以上空闲内存（k3d 节点 + 四个镜像）；首次 dev 构建要拉 Maven/npm 缓存，时间明显更长。

```bash
bash control-center/scripts/env-up.sh   --profile dev|train0 [--agent] [--host-network] [--build] [--wipe] [--new-certs]
bash control-center/scripts/env-check.sh --profile dev|train0     # 只读自检；非 0 退出即失败
bash control-center/scripts/env-down.sh  --profile dev|train0 [--wipe] [--new-certs]
bash control-center/scripts/chain-check.sh                          # 仅 train0 --agent 之后：造流 + 三表断言 + 查询 API 对账（七步；可选 --timeout 30 --count 100）
```

- `--profile dev`（默认）：`docker compose` 起 cc-pg/cc-mgmt/cc-control/cc-web，等 readiness；
  `--profile train0`：先 `down.sh` 再 `k3d-up.sh` 起 k3d 全栈，`--agent` 额外构建/导入
  `probe-agent` 镜像并 apply `deploy/k3d/k8s/80-agent-pod.yaml`、等 Pod Ready。
- agent 默认不跑（D10/A-3）：`--profile dev` 下 `--agent` 只打印一行说明并跳过（compose 栈
  里没有特权 agent 服务）；只有 `--profile train0 --agent` 才构建/导入 `probe-agent` 镜像并
  apply Pod。`--host-network` 是 A-1 逃生口（dev 里跑特权 agent 需宿主机 Linux docker +
  host netns），需与 `--agent` 同时给出才起 host-network 容器；`--iface` 指定 A-1 容器的抓包
  网卡（默认 `lo`）。A-2（放宽 9090 绑定）明确不做。
- **准入是 env-up 的职责**：`--profile train0 --agent` 与 dev 的 `--agent --host-network`（A-1）
  都会在启动 agent 前自动写 `control.agent`
  （`agent_id`=证书 CN、`cert_fingerprint`=证书 DER 的 sha256、`status='active'`，幂等 upsert），
  因为控制面还没有准入 API；`--new-certs` 轮换后重跑即重钉指纹。没有这一步 `probe-agent` 首启会
  `agent.identity_mismatch` 退出（见 `docs/design/E10-review.md` 偏差 5）。
- `--wipe` 只清数据卷（dev 的 compose volume；train0 拆集群本身即清 PVC），`--new-certs` 才轮换
  PKI；两者分开，**不提供**合并的 `--reset`，避免误删 agent 证书（D9）。`--build` 强制重建镜像。
- 幂等：`env-up.sh` 重复执行不报错（已存在的资源跳过/更新）；`env-check.sh` 只读；`env-down.sh`
  后 `docker ps` 无 `cc-*` 容器、`k3d cluster list` 无 `cc-train0`。
- `chain-check.sh` 只在 `train0 --agent` 环境有意义：先 `kubectl exec -c load -- xtask send` 造流，
  再 30s 内轮询 `control.report_window/report/report_sample` 三表并做引用完整性断言，然后（step 7）
  在 k8s 内 `curl` 打 `/internal/v1/traffic/*`，用 PG 作 oracle 对账 summary/windows/samples/timeseries/topn
  并断言 3 个负向（HTTP 状态码 + 错误码）；失败落
  `out/ci/chain/<ts>/`（`chain-faildump.sh`）。它不替代 `smoke.sh`（后者验 API/双角色/审计）。

agent 镜像可单独本地构建与冒烟（不进 `image.yml` 的产物推送）：

```bash
docker build -f Dockerfile.agent --target check .
```

## 7. 文档索引

| 想知道 | 读 |
|---|---|
| 外部用法、架构、map/ABI/CSV 契约、产品级限制 | `README.md` |
| 测试分层设计与用例编号 | `verification/TEST-PLAN.md` |
| S1–S3 分层测试落地结果 | `verification/REPORT-layered-tests.md` |
| E6-a 规则执行与热更新 | [验收记录](verification/REPORT-e6.md) |
| S4 真机 e2e 证据 | `verification/REPORT-e2e.md` |
| 聚合验收证据（A2–A7） | `verification/REPORT-aggregation.md` |
| 控制中心边界、部署、迁移 | `control-center/README.md` |
| 跨切片状态与当前优先级 | `docs/STATUS.md` |
| 协作流程（分支/PR/评审/发布） | `docs/PROCESS.md` |
| 待办与优先级 | `docs/backlog.md` |
| 架构决策记录 | `docs/adr/` |
| 一次性/运维操作手册 | `docs/runbooks/` |
| Train 0 计划 | `docs/Train0-Plan-6x1.md` |
| CI 与工具链 | `.github/workflows/ci.yml`、`control-center.yml`、`image.yml`、`chain.yml`、`agent-image.yml`、`scripts/ci/*.sh` |

文档只保留单一来源，不要在工作区外层或其它目录复制一份。

## 8. 分支、PR、评审与发布

- 分支：功能分支从 `main` 拉出，命名 `feat/<topic>`、`fix/<topic>`、`docs/<topic>`；合并后立即删除远端分支，`main` 是唯一长期分支。
- PR：小步提交，单个 PR ≤400 行（含测试；生成物与 lockfile 除外）；标题用 Conventional Commits。
- 评审：≥1 人 review；不强制 approve（单人维护时 approve 会阻塞合并），review 意见必须处理或明确回复。
- 门禁：`gate` 必须绿；它恒执行，skipped 视为通过。`fast`/`bpf` 由 paths-filter 决定是否跑，不作为合并条件。
- 合并：squash merge，保持 `main` 线性；合并提交信息沿用 PR 标题。
- 发布：demo 打 tag `v0.<周>-w<N>`（周为两位，N 为该周第 N 次），tag 从 `main` 打。
- 状态：实质状态变化时更新 `docs/STATUS.md`（状态、下一步、阻塞项）；合并本身不触发更新。规则见 `docs/adr/0019-status-update-trigger.md`。PR 描述仍记录验证命令与结果。
- 详细流程与例外以 `docs/PROCESS.md` 为准；CI 分工见本文件 `128-132` 与 `.github/workflows/ci.yml`。
