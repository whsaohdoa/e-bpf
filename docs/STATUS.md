# 项目状态（STATUS）

更新 2026-12-31（代码基线 `690b2a8`）｜**本文件是当前进度的唯一权威**；计划文档只写计划，不写状态。更新规则见 [ADR-0019](adr/0019-status-update-trigger.md)。

E6-c C1 #79（`1c7ff6e`）、C2/C3 #82（`a24d531`）及 E7 #80（`b94ab1e`）均已合入。

## 1. 口径仲裁
| 争议 | 冲突双方 | 裁决 |
|---|---|---|
| E6/E8 是否完成 | `probe/README.md` 已知限制表（E6 行）曾写「E6 未实现」↔ `control-center/README.md` §8：E8 接线与验收脚本已落地（E6 行已随 E6-a PR2 同步） | E8 已完成：E8-1…E8-5 已合并，样本上报端到端已验证（设计 `docs/design/E8-sample-reporting-plan.md` §9、证据 `verification/REPORT-e8.md`；k3d 门禁 `control-center/scripts/k3d-agent-check.sh`）；E6-a 规则执行已合入，热更新验收通过，业务键哈希已修复，旧用例耗时待复核（见 §4） |
| 计划文档能否当进度看 | Train0 全文 0 个复选框；`TEST-PLAN.md:382-392` 进度是带日期的散段，§10 仅 1/6 勾选 | Train0 保持计划性质不改写；TEST-PLAN §10 只作 DoD；进度只看本文件 |

## 2. 计划 vs 实际
| 计划项（Train0 §5.2） | 实际 | 证据 |
|---|---|---|
| S1-3 RBAC3 策略引擎 | 未开始 | `control-center/README.md:120`：登录/会话/JWT 还没有 |
| S1-5 提案/发布 API | 未开始 | `control-center/README.md:121`：`/api/proposals` 未实现 |
| S1-6 控制面版本/注册/通知 | 部分：gRPC 六方法与库表已合并，发布入口未定 | `control-center/README.md:126-131`；PR #10 / `97ea0d8` |
| S1-8b E6 规则匹配 | E6-a 与 E6-c C1–C3 已合入。本分支的 E6-c 控制中心发布校验、Agent 能力标记与混合版本链路已在 k3d / PostgreSQL 通过验收 | [验收矩阵及实测记录](../verification/REPORT-e6.md#9-e6-c-控制中心发布与混合版本验收) · [Issue #31](https://github.com/whsaohdoa/e-bpf/issues/31) |
| E10 环境与真机链路 | **已实现并合并 main** | PR #14（`158a267`，25 文件）+ #15（`00a46bf`，修 CI 基础镜像）；证据 `verification/REPORT-e10.md`、`docs/design/E10-review.md`、ADR 0012–0015 |
| E8 样本上报 | **已完成**（E8-1 #13 `f7d151c`；E8-2/E8-3 #18 `dd746f9`；E8-4 #19 `19fc198`；E8-5 #20 `74394a4`；E8-6 文档收尾 #21，2026-12-08 已合并） | `docs/design/E8-sample-reporting-plan.md` §9、`verification/REPORT-e8.md`、`docs/backlog.md` §2 |
| O2 控制面查询 API | **已落地并合并 main**（#24 `c1fb2c5`，2026-12-09） | `control-center/docs/query-api.md`；`control-center/app/src/main/java/dev/train0/cc/control/query/`；`TrafficQueryIT`（真 PG）；本分支 `chain-check.sh` step 7 + L3 接入 |

## 3. 进行中
- E11 开发期造流与离线对账：W1–W6 已实现并合入，W7/W8 文档已合入（#54–#69）；veth 200k pps × 60 s 与三方对账有实测记录。物理网卡性能验收未验证，4 线程线性度也未证明；完整 DoD 未满足，见 `verification/REPORT-e11.md` §9–10 与 `docs/backlog.md` E11 行。
- E10 剩余验证：L3 已三次实跑 PASS（PR #17 dispatch 46924833712、E8-5 后 main dispatch 48106659294、#30 后 main push 48802574066：L2 阻断档 + L3 `report_window=5 report=423 report_sample=23 truncated=PASS`）；剩余 `env-up --profile dev` 无实跑记录、真机重启导致的 epoch 提升未验收（见 `docs/design/E8-sample-reporting-plan.md` §11，已建 issue #32）。
- O2 查询 API：`/internal/v1/traffic/{summary,timeseries,topn,windows,samples}` 已合并（#24 `c1fb2c5`，2026-12-09，契约 `control-center/docs/query-api.md`，`TrafficQueryIT` 真 PG 覆盖）。`chain-check.sh` step 7 做 PG 对账，L3 已接入。S2-7 只读流量页已合入 #84，运维观测仍为 O5/WP5 余项。
- M4 部署与验收：`smoke.sh` 已断言 9090 角色门，`PollingLatencyTest` 已打印 `g1_p95_ms`（`control-center/scripts/smoke.sh:96-106`、`control-center/app/src/test/java/dev/train0/cc/control/PollingLatencyTest.java:96-99`）；通过性未核实。
- 文档基线：本文件、`docs/README.md`、`docs/backlog.md` 与并行的 PROCESS/adr/runbooks 一起落地（入口见 `docs/README.md`）。

## 4. 阻塞
- TCP/UDP 单接口 ingress 流观测已合入 #80（`b94ab1e`），本轮 E-12 回归通过。确认 TCP 握手、双向 UDP 和状态参与首命中仍需回程可见性与策略决策。见[验收记录](../verification/REPORT-ingress-flow.md)。
- E10 环境：**已解除**（实现已合并，真机断言 PASS；剩余 S2/L3 观察见 §3、§6）。
- E6-a 的 E-01..07 串行耗时中位数增加了 14%，待复核。`key_hash` 端口字节序已修复，契约 §7.3 复算通过。
- 通用默认动作仍固定 PASS，E6-b 原有决策未纳入本任务。E6-c 对未解析非首片默认 DROP，pass 仅由显式分片配置开启。
- 6 个负向用例只有 `/api/machines` 一条形状断言（`control-center/README.md:133`、`Train0-Plan-6x1.md:36`）。

## 5. 当前优先级
- E11 是否安排物理网卡性能验收、以及 veth 上 4 线程 ENOBUFS/线性度证据是否接受，待 PO 决策；具体候选见 `docs/backlog.md` §2 与 `verification/REPORT-e11.md` §10。
- 其余候选见 `docs/backlog.md` §2；**未经 Planning 不承诺**。

## 6. 最近门禁
2026-12-30 aya-dev（WSL2 kernel 6.6.87.2），命令与真实退出码见 `verification/REPORT-e6.md` §8。全部 L0/L1/L2/agent、clippy、doc、fmt、BPF 及 E-01…E-12 通过。

E6-c 已补做 `traffic replay` 性能对照。普通 IPv4 UDP、IPv4 首片/非首片，各对基线/当前版交替三轮，共 12 轮，发送/XDP/聚合逐轮 500000 帧对平。普通 BPF ns/帧中位数增加 11.2%，分片增加 137.1%。详见 [E6 报告 §8.3](../verification/REPORT-e6.md#83-traffic-replay-性能补测)。

| 工作流 | 最近 main 运行 | 结论 |
|---|---|---|
| `ci.yml` | 48802574221（push @ `346f631`） | success |
| `control-center.yml` | 48802574254（push @ `346f631`） | success |
| `chain.yml` | 48802574066（push @ `346f631`） | success：L2 阻断档绿；L3 报告态 **PASS** `report_window=5 report=423 report_sample=23 truncated=PASS`；step 7 查询 API 对账通过 |
| `agent-image.yml`（probe-agent 镜像） | 48802574188（push @ `346f631`） | success |
| `image.yml`（probe 镜像） | 48802574209（push @ `346f631`） | success |

> `chain.yml` 由 `e10.yml` 于 2026-12-11 更名（#29）；2026-12-09 的运行记录发生在旧名 `e10.yml` 下（push 48100785371、dispatch 48106659294、PR #20 48099643522）。

- **E8-5 合入后 CI L3 已实跑并覆盖样本上报**：main 的 push 档（48100785371）与 dispatch 档（48106659294）均 success，PR #20 的 PR 档（旧名 `e10.yml`，48099643522）亦 success，#30 后 main push 档 48802574066（新名 `chain.yml`，含 step 7）亦 success；「E8-5 后 L3 未重跑」的缺口已关闭，剩余缺口是真机重启导致的 boot epoch 提升（见 `docs/design/E8-sample-reporting-plan.md` §11）。
- `chain.yml` 的 L2 步骤：`构建四个镜像` → `起 compose 栈并等就绪` → `冒烟（代理、双角色、种子数据）` → `审计表 append-only`，`gate` 成功。
- 历史失败根因（留档）：46522391539 / 46522440727 卡在 `构建四个镜像`，`#15`（`00a46bf`）把基础镜像默认改为 `docker.io/library/...` 后转绿；PR #17 前 `cc-web` 缺 `CHOWN/SETUID/SETGID` 导致 L3 首发 rollout 超时，修复后 dispatch 46924833712 首跑 PASS。详见 `verification/REPORT-e10.md`。
- 本地门禁：2026-12-09 在 `feat/e8-6-docs` 上 `cargo xtask test --layer all` = **428 passed / 0 failed**（`verification/REPORT-e8.md` §2.3）；历史 2026-12-01 为 248 passed（`REPORT-e10.md` §7、§9）。

## 7. 待拍板（当前最急几条；D2–D10 全表与契约 §15 Q1–Q7 见 `docs/backlog.md`）
- D2：`control.agent.group_id` 由准入/签发证书时写入（`control-center/docs/plan-control-plane-impl.md:370`）。
- D3：Train 0 发布入口只留 `ConfigPublisher`，HTTP 发布 API 归 S1-3（同上 :371）。
- D5：`pending` agent 可 Register/Heartbeat/GetCursor/ReportWindows，GetConfig 恒 `up_to_date`（同上 :373）。
- E8 D7/D8：`report_sample` 保留/清理与生产是否默认开样本；建议口径见 `docs/design/E8-sample-reporting-plan.md` §10.1，待 PO 拍板。

## 8. 指向
`CONTRIBUTING.md`、`docs/README.md`、`docs/backlog.md`、`docs/PROCESS.md`、`docs/adr/`。
DoD §12.5 要求的四份决策见 `docs/adr/0001`（主体模型）、`0003`（RBAC3）、`0004`（配置下发，状态“提议”）、`0005`（聚合上报，状态“提议”）——后两份随 §7 的 D5、D4 拍板转“已接受”。
