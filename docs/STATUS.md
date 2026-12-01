# 项目状态（STATUS）

更新 2026-12-02（E10 已合并；门禁已按 Actions 实际运行记录核对）｜**本文件是当前进度的唯一权威**；计划文档只写计划，不写状态。
更新触发：每次合并到 main、每次 demo 后 24h 内；其余时间不维护。

## 1. 口径仲裁
| 争议 | 冲突双方 | 裁决 |
|---|---|---|
| E6/E8 是否完成 | `probe/README.md:541-546`：E6 未实现、E8 两端各自实现 ↔ `control-center/README.md` §8：k3d 接线与验收脚本已落地 | E8 两半均已完成（Rust 侧 + k3d 接线，门禁见 `control-center/scripts/k3d-agent-check.sh`）；E6 未实现；以控制面 README 为准 |
| 计划文档能否当进度看 | Train0 全文 0 个复选框；`TEST-PLAN.md:382-392` 进度是带日期的散段，§10 仅 1/6 勾选 | Train0 保持计划性质不改写；TEST-PLAN §10 只作 DoD；进度只看本文件 |

## 2. 计划 vs 实际
| 计划项（Train0 §5.2） | 实际 | 证据 |
|---|---|---|
| S1-3 RBAC3 策略引擎 | 未开始 | `control-center/README.md:120`：登录/会话/JWT 还没有 |
| S1-5 提案/发布 API | 未开始 | `control-center/README.md:121`：`/api/proposals` 未实现 |
| S1-6 控制面版本/注册/通知 | 部分：gRPC 六方法与库表已合并，发布入口未定 | `control-center/README.md:126-131`；PR #10 / `97ea0d8` |
| S1-8b E6 规则匹配 | 未开始 | `probe/README.md:541`：action 恒 pass、rule_id=0 |
| E10 环境与真机链路 | **已实现并合并 main** | PR #14（`158a267`，25 文件）+ #15（`00a46bf`，修 CI 基础镜像）；证据 `verification/REPORT-e10.md`、`docs/design/E10-review.md`、ADR 0012–0015 |

## 3. 进行中
- E10 剩余验证：S2（GitHub runner 能否起 k3d + 特权 Pod）待首次 L3；`env-up --profile dev` 与 `env-down` 残留检查尚无实跑记录（CI L2 只跑 `up.sh` 轨，未调 env-up）。
- E8 样本上报：E8-1 已合并（#13）；E8-2…E8-6 未开始，见 `docs/backlog.md` §2。
- M4 部署与验收：`smoke.sh` 已断言 9090 角色门，`PollingLatencyTest` 已打印 `g1_p95_ms`（`control-center/scripts/smoke.sh:96-106`、`control-center/app/src/test/java/dev/train0/cc/control/PollingLatencyTest.java:96-99`）；通过性未核实。
- 文档基线：本文件、`docs/README.md`、`docs/backlog.md` 与并行的 PROCESS/adr/runbooks 一起落地（入口见 `docs/README.md`）。

## 4. 阻塞
- E10 环境：**已解除**（实现已合并，真机断言 PASS；剩余 S2/L3 观察见 §3、§6）。
- E6 规则匹配：`rules` 只降级不执行（`probe/README.md:541-544`）。
- fail-open：数据面恒 `XDP_PASS`，与计划相反，未决策（`probe/README.md:518`、`Train0-Plan-6x1.md:190`）。
- 6 个负向用例只有 `/api/machines` 一条形状断言（`control-center/README.md:133`、`Train0-Plan-6x1.md:36`）。

## 5. 下周（W3）候选
- 首选三条：E8-2 样本上报缺口、E6 规则匹配、6 个负向用例；另观察 E10 的 L3 首次 nightly/dispatch 结果（ADR-0015 决策 6）。完整候选见 `docs/backlog.md` §2（已完成任务归档在 `docs/backlog-archive.md`）——**未经 Planning 不承诺**。

## 6. 最近门禁
核对方式：`gh run list/view --repo whsaohdoa/e-bpf`（2026-12-02 02:1x +08 核对）。

| 工作流 | 最近 main 运行 | 结论 |
|---|---|---|
| `ci.yml` | 46682229375 | success |
| `control-center.yml` | 46682229208 | success |
| `e10.yml` | 46682229662 | success（L2 全绿；L3 `skipped`） |
| `agent-image.yml`（probe-agent 镜像） | 46522440362 | success（check/final + 运行期冒烟，5m24s） |
| `image.yml`（probe 镜像） | 46516429874 | success |

- `e10.yml` 的 L2 步骤全过：`构建四个镜像` → `起 compose 栈并等就绪` → `冒烟（代理、双角色、种子数据）` → `审计表 append-only`，`gate` 成功。
- `e10.yml` 早期失败：46522391539（PR `e10-impl`）与 46522440727（main #14）都卡在 `构建四个镜像`；根因是 cc-java 基础镜像默认指向 ghcr.io——#15（`00a46bf`）把 `MAVEN_IMAGE`/`JRE_IMAGE` 默认改为 `docker.io/library/...` 后，46680941590（PR #15）与 46682229662（main）转绿。46679685537 是 #15 合入前的 PR 首跑（failure）。
- **L3 至今 0 次运行**：`.github/workflows/e10.yml:107` 的 `if: github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'`，schedule 仅 `cron '0 18 * * *'`（同文件 :24）；核对时没有 schedule 记录。因此 S2 仍待首次 L3。
- 本地门禁（2026-12-01）：`cargo xtask test --layer all` 248 passed、`bash -n control-center/scripts/*.sh` 全绿、actionlint 0 告警、`docker build -f probe/Dockerfile.agent --target check probe/` exit 0（见 `verification/REPORT-e10.md` §7、§9）。

## 7. 待拍板（最急 3 条；D2–D10 全表与契约 §15 Q1–Q7 见 `docs/backlog.md`）
- D2：`control.agent.group_id` 由准入/签发证书时写入（`control-center/docs/plan-control-plane-impl.md:370`）。
- D3：Train 0 发布入口只留 `ConfigPublisher`，HTTP 发布 API 归 S1-3（同上 :371）。
- D5：`pending` agent 可 Register/Heartbeat/GetCursor/ReportWindows，GetConfig 恒 `up_to_date`（同上 :373）。

## 8. 指向
`CONTRIBUTING.md`、`docs/README.md`、`docs/backlog.md`、`docs/PROCESS.md`、`docs/adr/`。
DoD §12.5 要求的四份决策见 `docs/adr/0001`（主体模型）、`0003`（RBAC3）、`0004`（配置下发，状态“提议”）、`0005`（聚合上报，状态“提议”）——后两份随 §7 的 D5、D4 拍板转“已接受”。
