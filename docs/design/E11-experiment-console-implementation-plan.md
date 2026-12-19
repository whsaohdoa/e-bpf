# E11 实验控制台实现计划

> 执行时使用 `superpowers:executing-plans` 逐项实现和验收。每个工作包独立验证后提交。

**目标**　交付 `traffic console`，使操作者能在浏览器中预演、运行和控制受管回环实验，随后编排批次、复核对账结果和导出证据。

**架构**　在 `traffic` 内新增控制台模块，由单写者运行管理器接收 HTTP 操作、管理受管 UDP 子进程并持久化运行快照。复用现有场景、调度、对账和 pcap 解析逻辑，以及 W6 的页面组件和 SSE 重连规则。

**技术栈**　Rust、Clap、Serde、内嵌 HTML/CSS/JavaScript、HTTP/SSE、本机文件工作区。Linux 运行服务，Windows 经 `aya-dev` 回环转发访问。

**设计依据**　[E11 实验控制台设计 v0.1](E11-experiment-console.md) · [E11 原实现计划](E11-implementation-plan.md) · [traffic 现有契约](../../traffic/README.md)

## 实施顺序与边界

| 阶段 | 工作包与依赖 | 可验收交付 |
|---|---|---|
| A · 单次实验 | A1 与 A2 定义基础契约 → A3 接入管理器 → A4 完成浏览器与宿主验收 | 预演、单次回环实发、实时观察、暂停、恢复、改速、停止 |
| B · 批次与预设 | A → B1 安全收尾与恢复 → B2 批次、预设与历史 | 有限批次、阶段调速、紧急停止、历史、预设、中断恢复 |
| C · 对账与离线工具 | A 的快照契约 → C1 对账；B 与 C1 → C2 历史对比、导出；C3 可独立实现，随 C 验收 | CSV/JSON 对账、证据复核与导出、离线 pcap 时间线 |

- 实发入口采用固定 `traffic` 子命令和受管协议，普通用户运行。A 只登记配对回环环境，校验每个 profile 的完整地址和端口范围。后续测试夹具提供有修订号的隔离环境、端点及配额，再单独接入。浏览器字段不承载进程参数、服务器文件路径或任意目标地址。
- `traffic watch` 对外保留 GET-only、现有 NDJSON 行与 GT-11/12 契约。受管确认使用单独的事件类型，`send --control-stdin` 继续接收原有文本指令。CSV、`verify --json` 和既有性能证据沿用当前契约。
- 工作区和工具位置由宿主启动时指定。在 L0 使用注入时钟、假进程、临时目录、内存 HTTP 请求。真实验收使用独占工作区、回环端口和低速有限预算，门禁、分层及证据登记沿用仓库入口。 [CONTRIBUTING §3](../../CONTRIBUTING.md#3-测试与门禁) · [现有测试计划](../../verification/TEST-PLAN.md#58-e11-开发期造流器)
- 设计中的未定数值集中到本机 `Limits`。建议默认值为单次 `10_000 pps`、`120 s` 有效时长、`180 s` 墙钟、`1_000_000` 次发送尝试，预演有效期 `5 min`，待运行项含展开的重复最多 `32`，批次最多 `5_000_000` 次尝试和 `900 s`；每文件 `16 MiB`、CSV `100_000` 行、pcap `100_000` 条记录、单运行 `32 MiB`、工作区 `512 MiB`。在 catalog 显示本机与环境上限中的较小值。测试注入小额上限，逐项覆盖边界、超限和算术溢出。

## 文件与接口

| 位置 | 责任 |
|---|---|
| `traffic/src/main.rs`、`traffic/src/lib.rs` | 注册控制台入口及固定受管发送入口，保留已有 CLI 返回语义 |
| `traffic/src/console/{mod,model,preview,store}.rs` | 控制台装配、请求与快照类型、预演、工作区和配额 |
| `traffic/src/console/{manager,child,batch}.rs` | 持有运行状态、控制任务、监护进程和推进阶段/批次 |
| `traffic/src/{udp,stats,schedule}.rs` | UDP 双端就绪、受管模式确认、调度和发送统计 |
| `traffic/src/console/{http,events}.rs`、`traffic/src/web/` | 控制台 HTTP/SSE、离线页面与 W6 共用视图组件 |
| `traffic/src/console/{verification,export,pcap_index}.rs` | 有界文件任务、证据封装与离线索引 |
| `traffic/scripts/console-forward.ps1`、`traffic/README.md` | Windows 回环转发、Linux/Windows 启动与验收步骤 |
| `traffic/tests/{console_http,console_process,console_evidence}.rs` | HTTP 契约、真实受管进程和离线输入夹具；纯状态机测试与源码同行 |

以下为计划采用的接口。设计 §5 的路由逐项落地，额外路由随对应工作包记录在使用文档。

| 提供方 | 类型或协议 | 消费方 |
|---|---|---|
| A1 | `Draft { scenario_id, environment_id, seed, weights, target_pps, active_secs, wall_secs, max_attempts }`；`Preview { preview_id, expires_at, config_digest, environment_revision, limits_revision, planned, profiles }`；`RunSnapshot` 保存 `run_id`、版本、规范配置及解析所需的场景快照 | A3、A4、B2、C1/C2 |
| A2 | `ManagedCommand { command_id, action }`，`Action = Pause / Resume / SetRate { pps } / Stop / EmergencyStop`；受管行类型 `ready`、`state`、`ack`，`state` 包装原有统计行，`ack` 携带 `command_id`、应用结果、生效时刻和实际状态 | A3、B1/B2 |
| A3 | `StartRequest { request_id, preview_id }`；`CommandRequest { command_id, control_revision, action }`；运行 ID 由路由提供。`Receipt { command_id, status, control_revision, reason }`，`status` 为 `accepted / applied / rejected / unknown` | A4、B1/B2、C2 |
| A3 | SSE `snapshot / state / receipt / control`。快照包含运行状态、最近样本、最近回执与连续的事件序号；后续附带 `run_id` 的事件按序递增 | A4、B2、C2 |
| B2 | `BatchRequest { request_id, preview_id }`，批次预演冻结独立运行、各阶段有效时长/速率和重复次数；`Phase { active_secs, target_pps }`；actions 为 `reorder / remove / skip / cancel_remaining / continue` | B2 UI、C2 |
| C1 | `VerificationRecord` 记录 `run_id`、`verification_id`、`config_digest`、输入摘要和来源、选窗条件、原始报告及可比性 | C2 |

控制协议往返示例。子进程确认状态生效后，管理器才能推进控制修订。需无损跨浏览器边界的 `u64` 值使用十进制字符串，覆盖大于 `2^53-1` 的 seed 回填及摘要复算测试。

```text
POST /api/runs/r1/commands
{"command_id":"c1","control_revision":2,"action":{"kind":"set_rate","pps":500}}

stdin  {"command_id":"c1","action":{"kind":"set_rate","pps":500}}
stdout {"kind":"ack","command_id":"c1","result":"applied","effective_ms":2100,"active_ms":2100,"attempted":2100,"state":"running","target_pps":500}

GET /api/runs/r1/commands/c1
{"command_id":"c1","status":"applied","control_revision":3,"reason":null}
```

## A · 单次实验

### A1　场景目录、预演和运行快照

**文件**　新增 `console/{mod,model,preview,store}.rs`。复用 `scenario.rs`、`plan.rs::Sequence` 与 `main.rs::preview` 的计数逻辑。仅提取可复用的计算，现有 CLI 渲染仍走原入口。摘要复用 workspace `sha2`。

- [ ] 先写夹具，用 `traffic/examples/local.toml` 验证同 seed 与权重产生同一计划计数及摘要。单独改变 seed、权重、速率、包数、场景字节、环境修订或策略修订，断言原预演引用失效。覆盖重复 profile、全零/非法权重、越界端口、地址跨出预设与未登记的场景 ID。运行 `cargo test -p traffic console::preview`，确认新增断言命中待实现行为。
- [ ] 以 catalog 的 `scenario_id` 解析内置或宿主登记的场景。实发限定单线程、固定回环地址和受管 UDP，校验完整端点区间与 socket 角色不重叠，并以 `Profile::udp()` 做兼容性检查。登记内容与其依赖在受控目录内解析并按大小上限读取；预演只对规范化快照执行有尝试次数和时长上限的 `Sequence`，不打开发送 socket。无发送环境时允许离线预演，结果不可用于实发。
- [ ] `POST /api/previews` 返回快照摘要、来源、环境/策略修订、预算和各 profile 预计包数/占比。启动只引用 `preview_id`，服务端检查有效期和当前修订，重新检查资源可用性后固化 `RunSnapshot`；UI 编辑实发参数时立即清除旧预演。预演缓存用容量和 TTL 回收；活跃或终态运行保有自己的不可变快照。
- [ ] 实现工作区单实例锁、仅限当前用户读写的目录、服务端生成的运行 ID 和带版本的记录。发进程前落盘运行清单和幂等键，状态/回执写入原子替换或可恢复的定长受限日志。测试写入一半、重复打开、空间不足、终态记录预留。终态与回执先于普通诊断保留，限额内记下省略的诊断数量。预留停止/终态写入额度，普通控制用完额度时拒绝新操作。
- [ ] 目标测试变绿，复跑 `cargo test -p traffic`，核对 dry-run 的既有 stdout。提交 `feat: add console previews and run snapshots`。

### A2　受管 UDP 协议与有界发送

**文件**　修改 `main.rs`、`udp.rs`、`stats.rs`、`schedule.rs`；新增 `console/child.rs` 和 `traffic/tests/console_process.rs`。

- [ ] 编写假时钟测试和子进程握手测试。断言占用接收端口时从未发出 `ready`，`pause` 生效后覆盖完整采样区间的 `sent` 增量和 `pps_1s` 均为 `0`，`resume` 不补发暂停期间的包，`SetRate` 与回执的 `command_id` 对应，stdin EOF 导致退出。用墙钟达到上限时保持暂停的用例区分有效时长和墙钟。真实进程用动态端口和事件驱动截止时间，避免按固定睡眠推断已生效。
- [ ] 使用当前二进制的绝对路径及固定受管发送入口，以启动后的受限 stdin 协议传入不可变快照。复用 `udp::Local::open` 同时绑定发送和接收 socket。输入验证与双端绑定成功后发 `ready`，收到管理器放行后进入调度，放行前 EOF 或超时直接退出。stdout 逐行传 `ready/state/ack` 并刷新，stderr 限量收集。管道同时消费，长行或坏帧触发留痕并收尾。
- [ ] 在 `Run::execute` 既有控制处理点应用动作，再附上 `command_id`、实际控制状态、有效运行时刻和累计尝试数写确认；拒绝动作也输出带 ID 的结果。墙钟截止在暂停和调度时均生效，子进程独立执行尝试预算；普通 CLI 沿用原调度和文本 stdin 协议。管理器另有截止与退出收尾，避免依赖统计采样来限额。
- [ ] 执行 `cargo test -p traffic --test console_process` 与 `cargo test -p traffic`，对比受管 `state` 内层与 CLI NDJSON 的字段。提交 `feat: add managed UDP sender protocol`。

### A3　单次运行管理器、HTTP 与 SSE

**文件**　新增 `console/{manager,http,events}.rs` 和 `traffic/tests/console_http.rs`；从 `web/mod.rs` 提取可共用的鉴权及 SSE 基础逻辑。

- [ ] 写并发与故障测试。相同启动 ID 和载荷返回同一 `run_id`，换载荷返回 `409`，不同 ID 同时提交最多一个进入 `starting`。相同命令 ID 重试查原结果，抢用过期 `control_revision` 返回 `409`；两次相同修订的不同命令只应用先提交者。覆盖就绪失败、回执丢失、停止超时、终态后迟到的回执和进程未确认退出。接口测试同时断言 viewer 写入、错误/缺失/重复 Origin、错误 Host、非法长度和超额 JSON 不产生副作用。
- [ ] 管理器以单写者处理 `queued → starting → running ↔ paused → stopping → 终态`；记录 `completed / stopped / failed / interrupted / canceled` 与原因。持有活动槽位直至确认退出；写 stdin 只能产生 `accepted`，匹配子进程回执才能确认应用，超时记录 `unknown` 并提供查询。普通控制在实际投递前再比对修订与当前状态，控制状态变化推进修订。结束证据按退出状态、最终帧和强制终止原因合并；缺最终统计明确标记。相同 ID 与相同规范载荷返回旧记录，优先于过期检查；幂等键与请求载荷摘要随状态持久化。
- [ ] 实现停止顺序。停止指令优先于等待中的普通控制，向受管进程发停信号后持续读取最终帧和退出结果。超时终止持有的进程组并等待回收。仍无法确认退出时保留占用并返回待回收原因。服务退出处理同一路径，持有 stdin 的管理器退出后，子进程因 EOF 停止。A 阶段若启动时发现未确认终态的记录，保留读取入口并阻止该环境实发，B1 补上身份核验与恢复。审计事件记录运行 ID、动作、角色、时间和结果，用注入时间和拒绝请求对账。
- [ ] 上线 `GET /api/catalog`、`GET /api/runs`、`GET /api/runs/{id}`、`GET /api/runs/{id}/commands/{command_id}`、`GET /events`、`POST /api/previews`、`POST /api/runs`、`POST /api/runs/{id}/commands`。先认证再读取写入正文。绑定 `127.0.0.1`，使用精确 `Host` 与同源 `Origin`、不同 viewer/operator Bearer 凭证、严格枚举及 JSON 校验。建议 `400` 表示协议错误、`401/403` 表示凭证或来源问题、`409` 表示过期/并发冲突、`413` 表示超额，错误包括稳定原因码及可选字段名。单个合法 `Content-Length`、连接/正文/订阅限额与读写期限在 socket 入口执行，拒绝歧义 framing。
- [ ] 从 W6 复用 SSE 顺序补播逻辑。连接提供最近的合法序号时重播之后的事件，序号缺失或超出缓冲时发最新快照及最近回执。独立限制缓冲条数、字节数和订阅量，慢客户端可从快照恢复。测试首次连接、断线补播、缓冲溢出回退及跨运行隔离。独立运行 `cargo test -p traffic --test console_http`、`cargo test -p traffic --test web` 和 `cargo test -p traffic --test watch_cli`。提交 `feat: add single-run console service`。

### A4　浏览器流程与 Windows 回环转发

**文件**　新增 `console/index.html` 及 `traffic/scripts/console-forward.ps1`；从 `web/index.html` 提取共用 SSE 解码、图表/表格渲染；修改 `main.rs` 和 `traffic/README.md`。

- [ ] 实现新建与运行页。catalog 驱动场景和预设环境表单，显示参数来源、有效上限、字段错误、摘要版本与预计 profile 分布。运行页首屏常驻状态、目标/实测 pps、停止和确认弹窗。曲线支持缩放及暂停跟随，标记暂停、恢复、改速、停止；断线显示最后状态时间，快照回退在图上留空。详情显示可用的发送/接收/错误/线程字段，并注明实发占比以本次成功发送总数为分母，以及 `pps_1s` 与含暂停的 `pps_avg` 口径。
- [ ] 复用 W6 的 `fetch` SSE 解码，控制台凭证只放页面内存，使用纯文本 DOM 渲染诊断并隐去本机路径。按钮、停止确认和回执支持键盘及可见焦点。请求超时先查回执与快照；断线重试复用原操作 ID。测试刷新后重输 token、viewer 仅可读、失效预演不能启动，以及生产页未出现 token 或绝对路径。
- [ ] Windows 优先验证现有宿主回环映射能否保留同端口和原始 HTTP 字节。需要显式转发时，PowerShell 监听 `127.0.0.1:P`，每条连接由无 TTY 的 `docker compose exec -T` 双向转发至容器 `127.0.0.1:P`。可在 `main.rs` 注册仅连接固定回环端口的 stdio relay，避免依赖镜像中未确认可用的工具。固定空闲端口，两端同号，按字节传输并即时送达 SSE，连接关闭时回收转发进程。禁止通配监听或改写 Host/Origin。记录如何预备普通用户可写的工作区并以显式 `--user <uid>:<gid>` 启动，检查控制台与子进程的有效 UID 和能力；当前镜像默认用户为 root。
- [ ] 进行 Linux 与 Windows 实验。使用低速预设启动，读到 `ready` 后暂停到获得两条连续且完整的暂停采样，恢复、改速、普通停止。按 `command_id` 对账回执，核对 NDJSON 的计数和速率，查看退出与 PID 回收；重复一次错误 Origin、viewer 写操作、预演过期和未登记端点，并验证宿主与容器监听均为 IPv4 回环。保存命令退出码、浏览器与 Docker 环境、监听地址以及关键状态行。两平台通过后提交 `feat: add console experiment page and loopback forwarding`。

## B · 批次与预设

### B1　紧急停止与重启恢复

**文件**　扩展 `console/{manager,child,store,events}.rs` 和 `traffic/tests/console_process.rs`。

- [ ] 先用假进程覆盖出队、阶段变更和暂停三处插入紧急停止的竞争；覆盖服务退出、进程已退出但未写终态、PID 被复用、存在存活但归属不明的进程、强制终止和迟到控制回执。断言重启后无自动实发，归属/退出不明期间环境无法启动。
- [ ] 将指令优先级落实为紧急停止、普通停止、其他控制、阶段切换。紧急停止按当前 `run_id` 校验，跳过陈旧修订判断，先持久化取消本批次剩余项，再停当前进程；终态拒绝控制。紧急停止与阶段切换同轮就绪时不得写出阶段调速，正在处理的迟到回执不能恢复已取消状态。
- [ ] 记录 boot ID、进程启动标识及归属信息。A2 的放行在进程身份和快照持久化后发出，保留进程句柄直到退出。重启扫描非终态记录，标记 `interrupted`，只对身份得到核验且能通过稳定句柄操作的旧进程执行回收；身份或退出无法确认时记录原因并隔离该环境。运行时管理进程组须在身份有效期间完成终止与回收。恢复后待运行项请求重新预演和确认。
- [ ] 用普通用户执行一次 Linux 进程退出与重启演练，核对活跃槽位、终态缺口与孤儿进程证据。复跑 `cargo test -p traffic --test console_process` 与 `cargo test -p traffic`。提交 `feat: add console emergency stop and recovery`。

### B2　批次、阶段、预设与历史

**文件**　新增 `console/batch.rs`；扩展 `console/{manager,model,preview,store,http}.rs`、页面与 `traffic/tests/console_http.rs`。

- [ ] 先测试展开后队列越界、整数溢出、并发批次与单次启动、重复提交、阶段贴边暂停、最后一阶段用完尝试预算、手动调速后的下一阶段、并发删除或重排、普通停止与紧急停止的队列结果。用断线夹具验证发起 operator 失联只让当前任务在有限预算内收尾，后续等待控制连接恢复；viewer 连接不续期。
- [ ] 实现批次预演，分别以阶段 pps 与时长计算计划量，以运行墙钟及尝试预算求批次上限；重复先检查展开量，再入队。`POST /api/batches` 消费尚有效的批次预演并冻结已确认的队列。每项启动前复核环境、政策、阶段与剩余额度。以确认的有效运行时间推进阶段，暂停冻结该时间且继续消耗墙钟；手动改速仅覆盖当前阶段，变更时检查当前尝试数、剩余墙钟和有效时段，子进程仍执行硬上限。绑定批次发起的 operator 会话，使用受鉴权的同源续期及有界超时判定失联，重连恢复控制前维持待确认状态。
- [ ] `POST /api/batches/{id}/actions` 对指定还未开始的项重排、移除或跳过，并支持取消剩余及继续；失败、紧急停止、环境失效取消后续。普通停止等待操作者确认。页面展示当前项、阶段、阶段目标与当前有效速率、剩余项和总量/总时限，停止确认框列出受影响范围，紧急停止单次触发。
- [ ] `POST /api/presets` 保存验证过的配置草稿与修订，catalog 返回预设。选择预设、复制实验或导入预设进入可编辑草稿，显示和原配置的差异并重新预演，重跑建立新的 `run_id`。历史按场景、环境、运行结果和可用对账结论分页。补充 operator 的 `POST /api/runs/{id}/actions` 清理终态历史，需要确认且拒绝清理活动或在用证据。模拟满盘断言拒绝启动并指出可释放空间。
- [ ] 执行 `cargo test -p traffic console::batch`、`cargo test -p traffic --test console_http`。在真实回环做两项批次，核对暂停期间阶段不推进、阶段切换恢复原计划速率、紧急停止后次项没有进程；执行一次普通停止后人工继续。提交 `feat: add bounded console batches and history`。

## C · 对账与离线工具

### C1　CSV 与 verify JSON 对账

**文件**　新增 `console/verification.rs` 和 `traffic/tests/console_evidence.rs`；复用 `verify.rs::compare`、`observed.rs`、`testkit/src/csv.rs::CsvTable::read_strict`。

- [ ] 建立五类夹具，逐项断言通过、有差异、无完整窗、坏输入、总量相同但逐窗不同。用 `traffic/examples/local.toml` 和 `1000 ms` 固定窗口构造严格模式样例。两完整窗期望分别为 `1000/1000`，实计 `900/1100`，应同时出现 `-100/+100` 且退出码为 `3`；空窗同为 `3`，应由原始 `empty` 区分。再测首窗锚点、`[from_ms,to_ms)`、尾窗跳过、输入文件超额、错误格式及临时文件回收。
- [ ] `POST /api/runs/{id}/verifications` 接收严格的接口、窗口宽度、范围、首窗锚点及 strict 参数，以及由浏览器选定的 CSV 内容；用有界读取写入私有临时文件，校验行数后复用严格解析。工作任务有独立并发、时长、解析/输出和 `Sequence` 迭代上限，完成、失败或取消时清理输入。`GET /api/runs/{id}/verifications` 返回来源、范围和状态。自然完成且已交付关闭 CSV、选窗条件和预设时，以运行 ID 和证据摘要为幂等键执行一次自动对账，允许自然完成后交齐证据。发送终态独立于对账任务结果。
- [ ] 面板分别显示实际 `sent`、本地接收量、选窗 probe 聚合量和 verify 期望，标注数据来源、完整窗口数、跳过的尾窗及匹配方式。使用原始报告的 `empty` 和 `differences` 渲染结论，支持 profile、窗口及 `missing / extra / count` 筛选。对暂停、改速、提前停止和发送错误保留实际时间线；没有可按窗对齐的执行证据时，只展示静态计划的对账及原始计数，差值标为不可直接比较。现有 1 秒 NDJSON 采样粒度本身不能证明逐窗对齐。
- [ ] 允许浏览器本地打开限额内的 verify JSON，先独立展示；绑定前显示文件摘要、来源与所选范围，显式确认后用同一验证接口保存为外部证据，检查结构、类别、行数和值域。核对坏文件展示记录号、字段或原因，页面与导出只显示清理过的路径信息。执行 `cargo test -p traffic --test console_evidence`、`cargo test -p traffic` 并以 CLI `verify --json` 复算五类夹具。提交 `feat: add offline console reconciliation`。

### C2　历史对比与证据导出

**文件**　新增 `console/export.rs`；扩展 `console/{http,store}.rs`、页面及 `traffic/tests/console_evidence.rs`。

- [ ] 先构造两条运行 ID、不同环境修订和相同总量的记录。断言对比展示各自配置版本、环境、阶段、预算、实际时长、速率、错误及对账接口和窗口，并在选窗或环境不同时标记比较条件。测试混用另一条运行的 verification ID 被拒绝，清理后的证据返回明确错误。
- [ ] 提供 viewer 可读的 `GET /api/runs/{id}/export`，按运行 ID 及查询中选择的对账 ID 一致读取清单、状态 NDJSON、时间线和回执。生成带版本的证据清单，写出文件大小、摘要、来源和留档缺口；导出前核验关联记录的运行 ID 及配置摘要。原始 CSV/pcap 由浏览器另选后按同一容量策略加入下载包，文件名和来源标记为用户附带，取消附件选择时输出仅含结构化证据。
- [ ] 浏览器对比后导出，重新打开证据包，以清单摘要核对选中运行、配置与 verify JSON，并扫描凭证、绝对路径、临时文件引用。复跑 `cargo test -p traffic --test console_evidence`。提交 `feat: add console history comparison and evidence export`。

### C3　离线 pcap 时间线

**文件**　新增 `console/pcap_index.rs`；扩展 `console/http.rs`、页面及 `traffic/tests/console_evidence.rs`；复用 `pcap.rs::{PcapReader, Pace, Timeline, classify}`。

- [ ] 建立经典 pcap 的四种 magic、同时间戳、截断、默认跳过的非 IP 帧、空捕获、坏记录、pcapng、字节和索引条目超额夹具。对相同输入，核对 `traffic replay --dry-run` 的记录总量、截断和跳过原因，以及原速、倍速与固定速率时间换算。
- [ ] 增加 operator 的 `POST /api/pcap/preview`，用同样的有界输入队列运行 `PcapReader`，返回元数据、按相对时间查找的有限索引和每条记录的显示状态。复用既有分类及换算口径，精确纳秒值以十进制字符串跨 JSON 边界，坏文件定位到记录号及字节偏移。浏览器播放用单调时钟驱动虚拟进度，暂停固定游标，单步处理下一条索引项，拖动以二分查找定位，EOF 保持终态；倍速与固定速率互斥。页面和后端均不用发送路径。
- [ ] 执行 `cargo test -p traffic --test console_evidence`。浏览器对同一份 pcap 实测播放、暂停、单步、两方向拖动、EOF 和换速，记录索引位置与虚拟时间；打开坏文件和超额输入检查反馈与文件资源释放。提交 `feat: add offline pcap timeline to console`。

## 合并与验收证据

- [ ] 每个工作包在 `aya-dev` 内用对应目标测试走一次失败到通过，再在阶段分支执行 `cargo test -p traffic`、`cargo clippy -p traffic --all-targets -- -D warnings` 和 `cargo xtask test --layer l0`。Windows 从仓库根用 `docker compose exec aya-dev bash -lc 'cd /workspace/probe && cargo xtask test --layer l0'`。阶段定稿按 `CONTRIBUTING.md` §3 执行对应的格式、workspace Clippy、分层和文档测试门禁，记录退出码与首个失败摘要。
- [ ] A 证据包括两平台的回环监听、viewer/Origin/端点拦截、预演过期、暂停零速、恢复无补发、带 ID 改速及停止回收。B 证据包括并发、重复与过期操作、暂停期间墙钟停止、尝试上限、急停、普通停止待确认和重启不自动运行。C 证据包括五类 verify 夹具计数、导出关联校验及 pcap 浏览器操作。
- [ ] C 阶段走完一次浏览器预演、回环实发、暂停/恢复/改速/停止、对账和导出。另由已有测试夹具独立启动 probe 在 `lo` 采集，挑选固定速率的完整关闭窗口，按接口、首窗锚点和选窗范围逐项核对同次 NDJSON、聚合 CSV 与 verify JSON。控制台及其发送进程仍以普通用户运行。平台若无法在回环采集，使用关闭的受控 CSV 夹具验证浏览器和 verify 路径，记录同次采集对账的阻塞及待验证条件。
- [ ] 随实现更新 `traffic/README.md`、E11 测试计划和验收报告，附 PR/提交、条件、输入摘要、实际结果和未完成项。复核 GT-11/12 原断言、既有 CSV/NDJSON/verify 输出与文档链接。E11 物理网卡性能与多线程线性度沿用原验收记录。 [测试计划](../../verification/TEST-PLAN.md#58-e11-开发期造流器) · [原性能验收待决项](../../verification/REPORT-e11.md#10-未验证项阻塞与待-po-决策)

本计划根据现有源码制定。当前 Windows 会话的 Docker daemon 不可达，容器用户配置、回环转发、进程回收和浏览器端行为由 A4/B1 的实测确认。策略数值、额外路由和受管行协议是计划给出的首版实现取值。
