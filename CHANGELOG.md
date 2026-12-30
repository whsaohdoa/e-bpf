# Changelog

本文件遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/) 的组织方式，版本号声明遵循 [SemVer](https://semver.org/lang/zh-CN/)。
`0.x` 阶段不承诺向后兼容：ABI（`probe-common/src/lib.rs`）、CSV 列序（样本 7 列 / 聚合 16 列）与 proto（`agent/proto/control.proto`）的破坏性改动都记在 `Changed` 下并升 `<major>`。

## 维护规则

1. 每个合并 PR 必须在 `## [Unreleased]` 下加一条，放在 `Added` / `Changed` / `Fixed` / `Docs` 之一，行尾带 PR 号。
2. demo 时把整段 `Unreleased` 落成版本段 `v0.<周>-w<N>`（如 `v0.2-w2`），并打同名 tag（见 `docs/PROCESS.md` §5）。
3. 条目只写“改了什么 + 证据在哪”，不复制 PR 正文；跨 PR 的同类改动合并为一条。
4. demo tag 不是 SemVer 发布：首个正式发布从 `0.1.0` 起，届时把 `v0.<周>-w<N>` 段的条目归并进来。

## [Unreleased]

### Added

- 控制中心校验 E6-c 分片配置并显示 Agent 分片能力，覆盖混合版本下发、ACK 与历史窗口对账。见 [E6 验收报告](verification/REPORT-e6.md#9-e6-c-控制中心发布与混合版本验收)。（#85）

- 控制中心增加 S2-7 只读流量页，支持历史规则归因、窗口和样本下钻、Agent 配置回执及中英文切换。见 [S2-7 验收报告](verification/REPORT-s2-7-traffic.md)。（#84）

- 控制中心可查询 Agent 的配置生效状态并按历史窗口归因规则命中，附真实 Agent 与 PostgreSQL 的端到端对账。见[内部查询 API](control-center/docs/query-api.md)。（#83）

- TCP/UDP 单接口 XDP ingress 流观测，支持按方向统计首次、重复、过期、不可判定和容量回收。见[流观测契约](docs/design/E7-ingress-flow-observation.md)。（#80）

- E6-c C1 增加有界的 IPv4/IPv6 分片与 TCP/UDP 解析元数据，以及首片计数。规则与报表沿用 E6-a 字段口径。（#79）

- Traffic Console 支持英语与简体中文，自动匹配浏览器语言并记住手动选择。切换语言时保留草稿、预览及所选运行，语言资源随本地控制台交付。（#77）

- 新增开发工具 traffic 与离线帧字节验证，见 traffic/src/frame.rs 的 GT-05（#54）。
- 新增 traffic 确定性地址、端口分布与负载模型，见 traffic/src/model.rs（#56）。
- 新增 TOML 场景装载与校验、聚合标签投影示例，见 traffic/src/scenario.rs（#57）。
- 新增 traffic 场景 dry-run 预演与可重复五元组序列摘要（#58）。
- 新增 traffic 可注入毫秒调度器与暂停、恢复、改速率控制状态机（#59）。
- 新增 traffic 逐秒 NDJSON 统计与后端失败计数（#60）。
- 新增本地 UDP 发送、接收队列分批排空和运行控制（#61）。
- 新增严格读取完整聚合 CSV，并用固定帧矩阵交叉验证离线观测键（#62）。
- 新增按聚合键对账并消费相邻窗口计数的验证模块（#63）。
- 新增 traffic verify CSV 对账命令、窗口过滤和差异退出码（#64）。
- 新增 traffic `--raw` AF_PACKET 原始发送（sendmmsg 批量）、`--threads` 独立发送线程与逐线程统计汇总，见 traffic/src/send/（#66）。
- 新增 traffic classic pcap 解析与 `replay` 回放子命令（流式单遍、`--speed`/`--rate` 整数时间换算、`--loop`、非 IP 帧跳过计数、dry-run 与 NDJSON 统计），见 traffic/src/pcap.rs、traffic/src/replay.rs 与 GT-07/GT-08（#67）。
- 新增 traffic 本地只读观测台 `watch` 子命令：SSE 状态推送、viewer/operator token 与 Host/Origin 校验、无写端点，见 traffic/src/web/（#68）。
- E11 W7/W8：完成 veth 造流性能测量与三方对账（traffic 自报 / `ip -s link` / probe 聚合 CSV），新增 [REPORT-e11](verification/REPORT-e11.md)、README 造流器定位段、CONTRIBUTING 造流器命令、TEST-PLAN 与设计文档回链；W7 真机 200k pps×60 s 因无物理 NIC 未验证（仅 veth 数据），见报告（#69）。

- 流程规范 `docs/PROCESS.md`：范围与原则、分支命名、提交、PR 与评审降配、合并发布、Issue、ADR、DoD、反例、责任矩阵、文档关系（本 PR）。
- 状态与索引文档：`docs/STATUS.md`（唯一状态看板）、`docs/backlog.md`（未排期池）、`docs/README.md`（文档索引）、`docs/adr/`（架构决策记录）、`docs/runbooks/`（操作手顺）（本 PR）。
- `.github/PULL_REQUEST_TEMPLATE.md`：自检清单 7 项、拆分理由、风险与回滚（本 PR）。
- `.github/ISSUE_TEMPLATE/task.md` 与 `bug.md`：任务必填验收门（命令 + 期望输出），缺陷必填复现与环境（本 PR）。
- agent 环境加固：容器内 worktree / 验证环（`bash -n` → shellcheck → actionlint → `kubectl exec` 对账）/ API 推分支三篇 runbook 与 `tools/gh-push-branch.sh`；CI 增 actionlint 与 git 依赖、`Dockerfile` 补工具链；`AGENTS.md` 写明「远程仓库操作先加载 `gh` skill，push 失败转容器 / `gh api`」（#30）。
- `probe-common` 冻结 E6 规则执行 ABI（PR1）：`RuleEntry` 72 B、`RuleTable` 2312 B、`ProbeConfig.config_generation@4`、`CONFIG_VERSION` 1→2、`RULE_CAP`/`MAX_RULE_PORTS`/`REASON_*` 常量与纯函数 `evaluate()`；新增 U-ABI-07/08、U-RULE-01..11 布局与语义单测；内核未接线，`generation=0` 行为与之前逐字节一致（#38）。
- 数据面规则执行（E6-a PR2）：内核按 `ProbeConfig.config_generation` 选 `RULES[2]` 双缓冲表执行规则——命中 `BLOCK` 规则即 `XDP_DROP` 但仍聚合/采样（聚合 CSV 落 `action=block, rule_id=1-based`），未命中或 `generation=0` 保持 `pass`/`0` 且与 PR1 逐字节等价；agent 真实下发规则并在 ack 声明 `rules_execution=true`（不再降级）；新增 L1 `agent/tests/rules.rs`（`C-RULE-01..04`）、L2 规则行与 L3 `E-08` 规则拦截 e2e（#39）。
- E6-a 验收新增 E-09 热更新及业务键 A/B 复算，修复小端平台 `key_hash` 目的端口重复转换，记录旧用例耗时增长，详见 [验收报告](verification/REPORT-e6.md)（#52）。

### Changed

- E6-c C2/C3 通过跨 CPU 共享缓存让 IPv4/IPv6 非首片复用首片端口，参与规则匹配和聚合。未解析的非首片默认丢弃，可配置为跳过端口条件并继续匹配规则。内核 CONFIG ABI 从 v2 升至 v3，agent 与控制中心的配置协议同步增加分片策略和缓存 TTL。见 [E6-c 验收报告](verification/REPORT-e6.md)。（#82）

- Traffic Console 支持编辑 DNS 与 UDP Profile、按占比预览包数、校验本地离线样本并在运行详情中查看逐 Profile 证据。草稿必须显式指定 `profile_source` 为 `scenario` 或 `custom`。`scenario` 可指定场景权重，`custom` 必须提供至少一个自定义 Profile 且权重为空。离线异常样本须来自 `custom`。旧预设在读取时补齐来源，见[控制台 HTTP 验收测试](traffic/tests/console_http.rs)（#76）。
- `control-center/scripts/e10-check.sh` / `e10-faildump.sh` 与 `.github/workflows/e10.yml` 更名为 `chain-check.sh` / `chain-faildump.sh` / `chain.yml`（同步 `out/ci/chain/`、`CHAIN_FRAMES_DIR` / `CHAIN_EVIDENCE_ROOT`、artifact `chain-evidence-*`、并发组 `chain-*`）；`chain-check.sh` 新增 step 7 查询 API 对账（summary/windows/samples/timeseries/topn + 3 个负向，PG 作 oracle）并由 L3 覆盖（本 PR）。
- 评审规则从“需要 GitHub approve”降为“≥1 条实质评审 + 自检清单逐条勾”，`reviewDecision` 允许为空（本 PR，理由见 `docs/PROCESS.md` §4）。
- PR 大小门定为 `additions ≤ 400` 且 `changedFiles ≤ 20`，超出需写拆分理由（本 PR，依据 #3/#5/#6 的体量）。
- 控制面报告契约升破坏性 v2：proto 包改 `control.agent.v2`，`WindowReport` 增窗口级 `config_version`/`src_prefix_v4_bits`/`src_prefix_v6_bits`，`Aggregate` 增 9 个查询维度；control 按 v2 整窗校验入库并新增破坏性迁移 `control-015-report-v2`（cutover 前须经 `preflight-report-v2.sh` 清空三表）；agent 改为窗口关闭后再 apply/ACK（#22）。
- 控制面 v2 报告契约允许混合地址族窗口：`WindowReport` 的 `Aggregate` 可按 v4/v6 前缀共存，控制面校验与 `ReportValidationTest` 同步放宽（#26）。

### Fixed

- E10 CI 加固：L2 显式排除 `schedule` 触发、镜像构建整步重试 3 次（Maven Central 429 曾打红门禁）、新增 `bash -n` 脚本语法门；L3 的 `cc-web` 补 `CHOWN/SETUID/SETGID` 能力、rollout 超时提到 300s、`k3d-up.sh` 失败自动落 `out/ci/chain/` 证据（本 PR）。
- Git Bash（MSYS）下脚本路径加固：`chain-check.sh`/`chain-faildump.sh` 自关参数转换、收尾重建 Pod 改用相对路径并重试；`dev-certs.sh`/`migrate.sh`/`k3d-certs.sh`/`env-up.sh` 在命令级关转换并用 `winpath()` 预转宿主路径（#27）。
- k3d 开发集群 kube API 固定 loopback（修代理回环）并加固停机/镜像检出；`chain`/`e10` 脚本按 epoch 重置基线、preflight 清理、faildump 修复后可重复运行（#25、#26）。
- Git Bash 下 `k3d-up.sh` 的 `/readyz` 探针误报“kube API 不可达”：MSYS 把参数改写成 Windows 路径（`/Apps/Git/readyz`）导致 apiserver 404；改为命令级 `MSYS2_ARG_CONV_EXCL='--raw='` 豁免（#34）。

### Docs

- 将所有可展示页面的国际化基线固定为英语与简体中文基本支持，并保留新增语言的资源注册扩展路径。（#77）

- 新增适用于仓库所有页面的 UI 风格基准，并要求页面实现前先完成 Figma 设计（#74）。

- 收录 Traffic Console Figma 工程基线及多协议配置、离线样本校验和运行详情原型，见[原型验收](docs/design/traffic-console/README.md#原型验收)（#75）。
- 新增 E11 实验控制台设计与分阶段实现计划，明确受管实验边界和验收路径（#71）。
- 登记 E11 开发期造流器 ADR-0018 提议与 GT-01…12 验收矩阵，见 verification/TEST-PLAN.md §5.8（#53）。
- 正式采纳 ADR-0018 开发期造流与离线对账决策（#55）。

- 在 `AGENTS.md` 中区分通用约束与 Codex 专属约定，`.gitignore` 排除 dsh 本机配置 `AGENTS.local.md`（#50）。
- 状态只写在 issue 与 `docs/STATUS.md`，计划文档（`docs/Train0-Plan-6x1.md`）只保留目标与验收门（本 PR）。
- 明确 `CONTRIBUTING.md` 管构建与门禁命令、`docs/PROCESS.md` 管协同时序（本 PR）。
- `docs/runbooks/` 新增 agent 侧四篇手顺（worktree、验证环、API 推分支、环境提案）并建 `00-README.md` 索引（#30）。
- 台账同步：#29/#30 合并后的 `STATUS.md` / `backlog.md` 门禁证据、main 分支保护回填（`runbooks/repo-hardening.md` §9），并建 P0-B / P0-C issue 回链（#33）。
- 新增 E6-a 数据面规则执行实现计划书（`probe/docs/design/E6-rule-execution-plan.md` v0.3）：ABI 冻结面（`ProbeConfig` 32 B / `RuleEntry` 64 B / `RuleTable` 2056 B）、`evaluate()` 纯函数执行语义、3 个 PR 拆分与状态检测 forward-compat 挂点（#36）。
- 修正 E6-a 计划书 v0.3 的 `RuleEntry` 与 §4.1 谓词硬冲突（v0.4）：补 `family@64`/`protocol@65`/`pad[6]`，`RuleEntry` 64→72 B、`RuleTable` 2056→2312 B，`align_of` 断言按实际值改为 4；同步 §0/§3.2/§3.3/§3.5/§5.4/§7 与 `U-ABI-07`（#37）。
- 在 `docs/README.md` 收录 E11 开发期造流器与只读观测台的设计草案和实现计划（#51）。

## [0.0.0] - 2026-10-31..2026-11-18

仓库从未打过 tag，本段为按合并顺序（`main` 上 10 次 squash）回填；提交主题取自本地 reflog，若与 PR 页标题不一致以 PR 页为准。

- `#1` CI 从 Gitee 流水线移植到 GitHub Actions（`.github/workflows/ci.yml`、`scripts/ci/`）。
- `#2` 移除 Gitee Go 遗留配置，CI 变量名去掉 `CI_*` 别名（`.workflow/ci.yml` 已不存在于任何分支）。
- `#3` 落地 L0–L2 分层测试：二进制拆库 + 显式端口，新增 `cargo xtask test` 与快速 CI gate（证据：`verification/REPORT-layered-tests.md`）。
- `#4` 解析移入 `probe-common`，新增共享帧夹具与 L0/L1 用例，收紧 CSV 列序断言（证据：`probe/tests/csv_schema.rs`）。
- `#5` 控制中心骨架：Spring 双角色 + Postgres + SPA + k3d，CI 按路径拆成 Rust 与 control-center 两条（证据：`control-center/README.md`）。
- `#6` S4 真机 e2e：E-01…E-07 全部 Rust 化，删除三个 bash 断言脚本，只留 `run_perf.sh` 走 `--legacy`（证据：`verification/REPORT-e2e.md`）。
- `#7` agent 控制面：配置解码、六步校验、mTLS 客户端、进程内假控制面与上报状态机（证据：`verification/REPORT-control-plane.md`）。
- `#8` Spring Boot 升到 4.1.2（`control-center/app/pom.xml`）。
- `#9` 接入 protobuf/gRPC 构建骨架与 proto 同源门禁，固化配置文档字节向量与值域校验器（`control-center/scripts/proto-check.sh`、`control-center/app/src/main/java/dev/train0/cc/control/ConfigDocumentValidator.java`）。
- `#10` 控制面 mTLS gRPC 服务与发布路径：schema 扩到 `control-010` + `db-verify`、`ConfigPublisher` 与 8082 发布接口、agent 身份与 RPC、上报 ingest、k3d TLS 与 smoke 断言（证据：`control-center/docs/plan-control-plane-impl.md`）。
