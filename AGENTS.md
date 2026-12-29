# AGENTS.md — 在这个仓库干活的硬性约定

§1–§7 是所有 agent 共用的仓库约束与文档入口，§8 仅适用于 Codex。
dsh 的本机约定由 `AGENTS.local.md` 提供，该文件不纳入版本控制。构建、测试与门禁细节见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 1. 仓库边界

| 路径 | 角色 |
|---|---|
| `D:\repos\rust\eBPF` | 外层目录，**不是** git 仓库；主要是运行产物与临时区（`out/`、`.tmp/`、`diagrams/`、`probe-backup-*.bundle` 等），都不进版本库（`docs/`、`verification/` 已于 2026-11-18 删除，见 `probe/docs/runbooks/outer-workspace-cleanup.md` §9） |
| `D:\repos\rust\eBPF\probe` | **唯一 git 仓库根**，Cargo workspace 根，也是本文件所在目录 |
| `probe/` | 用户态 crate（CLI、attach、ringbuf 消费、CSV） |
| `control-center/` | **独立的 Spring + Postgres + SPA + k3d 子项目**，有自己的 README/Makefile/scripts，见 §6 |

git 事实**不要写死在这里**（分支名、远端分支、commit 都会变）——用命令查：

```bash
git status -sb                 # 当前分支 / ahead-behind
git log --oneline -5           # 最近提交
git branch -a                  # 本地与远端分支
git remote -v                  # origin = https://github.com/whsaohdoa/e-bpf.git
```

不变的事实：

- 提交风格：Conventional Commits，type 白名单 9 种（`feat` / `fix` / `refactor` / `test` / `docs` / `ci` / `chore` / `build` / `perf`），正文中英均可；细则见 `docs/PROCESS.md` §3。
- 功能分支合并后即删；远端只保留长期分支。
- 本机 git 到 `github.com:443` 曾不通（schannel `SEC_E_NO_CREDENTIALS`），只有 `gh api` 可走；推不动时先确认是网络还是凭据，别反复强推。

## 2. 构建环境

- Windows 宿主**没有** `cargo`/`rustup`，所有 Rust 命令都在容器 `aya-dev` 里跑（在仓库根目录执行）：
  `docker compose exec aya-dev bash -lc 'cd /workspace/probe && <cmd>'`。
- 宿主**有** `java`(17) / `mvn` / `node` / `npm` / `kubectl` / `k3d`，**没有** `make`。
- 路径映射：宿主工作区 ↔ 容器 `/workspace`，仓库在容器里是 `/workspace/probe`。

### 2.1 功能分支 worktree：只在容器里创建

- 一律在容器里建 worktree，宿主只当文件系统用：
  `docker compose exec aya-dev bash -lc 'cd /workspace/probe && git worktree add /workspace/.tmp/wt-<name> -b <type>/<name> origin/main'`。
- 宿主看到的是 `D:\repos\rust\eBPF\.tmp\wt-<name>`；**git 命令仍走容器**，因为该 worktree 的 `.git` 写的是容器内绝对路径。
- 不要在宿主 `git worktree add`：gitdir 会写成 `D:/...`，容器内 git 全部失效（反之亦然，实测见手册 §6）。
- 收尾：`git worktree remove /workspace/.tmp/wt-<name>` 后 `git worktree prune`。
- 完整手册见 [`docs/runbooks/agent-worktree.md`](docs/runbooks/agent-worktree.md)。

### 2.2 验证环：一次并行跑完的门禁

改完脚本/YAML/镜像定义后，按 [`docs/runbooks/agent-verify-loop.md`](docs/runbooks/agent-verify-loop.md) 跑：
`bash -n`（容器内）→ shellcheck（`koalaman/shellcheck` 镜像，argv 直传避免宿主 shell 转义）→ YAML（优先 `actionlint`，
不可得时用 pyyaml 断言）→ `kubectl exec` 实时对账（SQL 与 API 数字并列）。只看 exitCode 与命中行。

## 3. 命令速查（细节见 `CONTRIBUTING.md`）

```bash
cargo xtask test --layer l0|l1|l2|agent|all   # 分层测试（默认 all：L0→L1→L2→agent）
cargo xtask bpf                          # 只构建 eBPF 对象（nightly + bpf-linker）
cargo xtask e2e [--case E-0N] [--jobs N]# L3 真机驱动（特权容器），E-01…E-09
cargo xtask e2e --legacy [--script NAME]# 遗留 bash：目前只剩 verification/run_perf.sh 性能对比
cargo xtask send --iface IF [--count N]  # 定帧发送器（与 e2e 共用 testkit）
cargo xtask report                       # 汇总上次 JUnit
cargo xtask soak --minutes N             # 占位，未实现
```

改动 → 最小验证对照表在 `CONTRIBUTING.md#3-测试与门禁`，不要在别处复制一份。

## 4. 不变量（改动前先确认没破坏）

- **语言**：源码注释英文；`README.md`、`CONTRIBUTING.md`、`verification/*.md`、提交说明用中文（可混英文术语）。
- **ABI**：唯一来源 `probe-common/src/lib.rs`。改布局 = 改 `README.md` 的 ABI 表 + 布局单测 + 兼容政策；`SampleEvent` 恒 64 B。
- **CSV**：样本 7 列、聚合 16 列，顺序固定；改动要同步 `README.md` 与 L1（`probe/tests/csv_schema.rs`）/L2（`pipeline.rs`）断言。
- **数据面**：无分配、无 per-packet 日志、解析失败也返回 `XDP_PASS`；CONFIG 缺失时用默认窗口并累加 STATS，绝不因此丢包；AGG 溢出只计数。
- **端口化**：内核交互只留在 `app.rs`/`ports.rs`；可测逻辑进 `pipeline`/`aggregate`，用假 `AggStore`、脚本化 ringbuf、注入时钟。
- **unsafe**：eBPF 侧 unsafe 必须有 `// SAFETY:` 说明。
- **panic handler**：`probe-ebpf` 的 `#[cfg(all(not(test), target_arch = "bpf"))]` 不能删（否则宿主 `cargo check` 报 E0152，见 `CONTRIBUTING.md`）。
- **对象嵌入**：`probe/build.rs` 嵌套构建 `probe-ebpf` 并嵌入二进制；改 `probe-common`/`probe-ebpf` 必须重新 `cargo build`；覆盖率用 `PROBE_EBPF_PREBUILT` 逃生口，指向 `cargo xtask bpf` 的契约产物 `target/bpfel-unknown-none/debug/probe`（`target/*/build/probe-*/out/probe` 只是 build script 的副作用，不是契约路径，不要依赖它）。

### 4.1 页面先设计再实现

- 仓库内每个新增页面，以及实质改变现有页面布局或交互流程的改动，都必须先完成可评审的 Figma 设计稿，再开始实现。已有画板覆盖本次需求时可直接沿用。
- 所有页面统一遵循[仓库级界面风格基准](docs/design/ui-style-guide.md)。设计和实现都应优先复用已有组件与样式约定。
- 交付时附对应 Figma 画板链接。实现页面后用浏览器核对关键布局和状态，并在 PR 说明与设计稿的差异。

## 5. 可展示页面的国际化

- 所有面向用户的页面、控制台和本地 SPA 都提供英语 `en` 与简体中文 `zh-CN` 的基本支持，并按可扩展多语言的方式实现。
- 可展示文本使用稳定的语义键和具名参数。页面标题、导航、按钮、校验、错误、空状态、历史详情、`aria-label` 等辅助技术文本都走统一翻译入口，不能在渲染逻辑中散落不可翻译的完整句子。
- 日期、时间、数字、百分比和复数使用 `Intl` 格式化。新增语言只添加资源并在语言注册表登记，不修改请求字段、枚举值、API 错误码或存储格式。
- 首次访问按浏览器语言和文字体系匹配，无法匹配时回退英语。缺失译文逐键回退英语。语言选择持久化，切换时同步更新 `<html lang>`，并保留当前草稿、预览和所选运行。
- 资源文件必须保持键集合和具名参数一致。页面改动至少补资源一致性测试，并在浏览器检查英语、简体中文、偏好持久化、逐键回退和切换后的状态保留。
- 新增语言时以英语资源为模板，在对应页面的语言资源目录添加文件，在注册表登记 BCP 47 标签和显示名称，并更新资源一致性验证。

## 6. 不要做

- 不要在 Windows 宿主直接 `cargo build/test`（无工具链，且 BPF 构建需要 Linux）。
- 不要跑 `sudo cargo test`：特权只属于 e2e/attach。
- 不要把 `.env`、`target/`、CSV/日志、`out/`、`verification/` 下的运行产物提交进仓库（`probe/verification/.gitignore` 已忽略）。
- 不要绕过 `cargo xtask` 手拼测试命令（分层与 JUnit 输出都依赖它）。
- 不要在 `probe-ebpf` 里用 `std`、动态分配或浮点。
- 不要删除 `probe-backup-*.bundle`、`.git`、`verification/run_perf.sh`。
- 不要在 `control-center/` 里假定宿主 JDK 可用（宿主是 17，项目要 21），也不要在宿主调 `make`（没有）。

## 7. control-center（第二个子系统）

- 入口文档：`control-center/README.md`（四个镜像的边界、拓扑端口、compose/k3d、Liquibase 双库、
  审计表 append-only、“已经有的 / 还没有的”清单）。**先读它再动手**，那里的“还没有的”是刻意声明的范围，不是 TODO 遗漏。
- 构建：`bash control-center/scripts/up.sh` / `smoke.sh` / `k3d-up.sh`，或 `make`（宿主无 make 时用 Git Bash）。
- CI：`.github/workflows/control-center.yml`（`mvn package` + `vite build` + compose/kustomize 静态校验），
  Rust 侧的 `ci.yml` 不会因为改这里而跑。
- 与 Rust 侧的关系：k3d 侧 agent 通道已由 E8 接线（`cc-agents` 命名空间 + 两个 TLS secret + 单向 netpol，验收脚本 `control-center/scripts/k3d-agent-check.sh`）；E8-5 起样本真机上报端到端已验证（`chain-check.sh` 的 `report_sample` 字段对账 + `truncated` 场景，见 `verification/REPORT-e8.md`），特权 agent 容器见 ADR-0013 / E10；`probe` 二进制本身仍只写本地 CSV，上报由 `probe-agent` 承担。

## 8. 文档索引

| 想知道 | 读 |
|---|---|
| 外部用法、架构、map/ABI/CSV 契约、产品级限制 | `README.md` |
| 构建/容器/测试分层/门禁/真机 e2e/代码地图 | `CONTRIBUTING.md` |
| 测试分层设计与用例编号 | `verification/TEST-PLAN.md` |
| S1–S3 分层测试、S4 e2e、聚合验收证据 | `verification/REPORT-layered-tests.md`、`REPORT-e2e.md`、`REPORT-aggregation.md` |
| 控制中心边界、部署、迁移 | `control-center/README.md` |
| 跨切片状态与当前优先级 | `docs/STATUS.md` |
| 协作流程（分支/PR/评审/发布） | `docs/PROCESS.md` |
| 待办与优先级 | `docs/backlog.md` |
| 架构决策记录 | `docs/adr/` |
| 一次性/运维操作手册 | `docs/runbooks/` |
| Train 0 计划 | `docs/Train0-Plan-6x1.md` |

工作区外层的 `AGENTS.md` 只是指向本文件的指针；内容以本文件为准。文档只保留单一来源，不要在工作区外层或其它目录复制一份。

## 9. Codex 运行时约定

从外层工作区启动时，先读本文件。以下路径均以仓库根为准。Codex 不加载 dsh 的 `AGENTS.local.md`。

- **开工与编辑**。先查 `git status -sb` 和 `git worktree list`，保留已有改动。用 `rg` 或 `Select-String` 定位，按需读取上下文，用 `apply_patch` 做局部修改。只暂存本任务的文件或改动块。
- **容器与集群**。Rust 开发按 §2 用 Docker Compose 进入 `aya-dev`。先核对会话实际提供的工具。如果 `MCP_DOCKER` 只提供 Kubernetes 和 Helm 操作，不能用 `exec_in_pod` 进入本地 Compose 服务。排查 k3d 时先用 `get_current_context` 确认集群，再按命名空间查询 Pod、事件和日志。
- **GitHub**。远程操作前，若有 `gh` 技能，先读其说明。优先用 `gh` 的 `--json` 和 `--jq` 选取必要字段。推送失败按 §1 排查，必要时参考[推送手册](docs/runbooks/agent-push-api.md)。不强推。创建 PR 后，若 Codex App 提供 `attach_pull_request`，将 PR 关联到当前会话。
- **协作**。并行写入时每个写者独占一棵工作树，按 §2.1 管理。无法满足隔离条件时串行处理。不要用 `reset`、`clean` 或 `restore` 清除他人的改动。
- **验收**。按 `CONTRIBUTING.md` §3、§6 选择对应检查。纯文档改动核对相对链接和 `git diff --check`，新增文件暂存后再查 `git diff --cached --check`。交付时说明检查结果、未运行项及原因。
