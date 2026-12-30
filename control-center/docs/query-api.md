# 控制面内部查询 API（O2 / WP2）

本文定义 `/internal/v1/traffic/*` 与 `/internal/v1/agents/*` 只读接口的参数、响应、错误码和分页语义。
实现（`dev.train0.cc.control.query`）与测试（单测 + `CC_IT_PG=1` 的 PG IT）都按本文校验。

- 范围：只在 `cc.role=control` 进程注册（`@ConditionalOnProperty`）；`mgmt` 角色没有这些端点。
- 边界：**没有鉴权**（登录/JWT/RBAC/mTLS 不在本期），只靠部署侧 netpol / loopback 限制。不要把它
  暴露到公网；`X-Request-Id` 只是关联 id，不是凭据。
- 只读：所有查询 `@Transactional(readOnly = true)`，SQL 使用绑定参数，
  不修改 `report` / `report_window` / `report_sample`。
- 数据口径：**源前缀级**（source-prefix level）。只有 `report` 的 v2 维度列
  （`direction/family/action/reason/rule_index/src_prefix/dst_addr/dst_port/protocol`），
  不返回、不过滤、不分组精确 `src_addr` / `src_port`；`five_tuple` 仅原样展示，不反解析。

## 1. 通用参数

| 参数 | 位置 | 必填 | 说明 |
|---|---|---|---|
| `agent_ids` | query | 是 | 逗号分隔；`trim` + 去重后必须 1–50 个。缺失/空/出现空段 → `invalid_range`；去重后 >50 → `too_many_agents`。**不允许省略表示全量 agent**（避免误扫全表）。 |
| `from` / `to` | query | 是 | ISO-8601 且带时区（`Z` 或 `±hh:mm`），服务端归一化为 UTC；语义 `[from, to)`。缺失/不可解析/`from >= to`/跨度 >30 天 → `invalid_range`。跨度恰好 30 天合法。 |
| `X-Request-Id` | header | 否 | 有值则原样使用；缺失/空白则生成 UUIDv4。无论成功失败都回写同名响应头；JSON 里也有 `requestId`（错误体内固定，成功响应体也带）。不做鉴权、不做格式校验。 |

可选过滤参数（只用于**聚合类端点** `summary` / `timeseries` / `topn`；`windows` / `samples` 不接受）：

| 参数 | 取值 | 说明 |
|---|---|---|
| `direction` | `1` / `2` | 原值过滤 |
| `family` | `4` / `6` | 原值过滤 |
| `action` | `0` / `1` | 原值过滤（0=pass，1=drop，保留原值） |
| `reason` | int | 原值过滤 |
| `rule_index` | int | 原值过滤 |
| `dst_port` | `0..65535` | 原值过滤 |
| `protocol` | `0..255` | 原值过滤 |
| `dst_addr` | IPv4/IPv6 字面量 | 归一化为 16 字节后等值过滤，并隐含 `family`（v4 字面量只匹配 family=4） |

过滤条件**不改变** `group_by` / `by` 的允许值。越界或不可解析 → `invalid_range`。
空字符串参数视同“未提供”（`agent_ids`、`from`、`to`、`window_start` 除外，它们缺失即错误）。

## 2. 端点

时间桶一律 UTC 对齐。所有响应都是 JSON，列表空结果返回 `200` + 空数组。

### 2.1 `GET /internal/v1/traffic/summary`

参数：`agent_ids,from,to[,group_by][,limit][,可选过滤]`

- `group_by`：`rule` / `action` / `dst_port` / `src_prefix`，默认 `src_prefix`；其它值 → `invalid_dimension`。
- `limit`：默认 `100`，允许 `1..200`。
- `packets = SUM(report.packets)`；`samples = report_sample 行数`（按同一维度、同一过滤条件单独聚合，
  绝不在 join `report_sample` 后直接 `SUM(packets)`，避免样本行放大 packets）。
- 排序：`packets DESC`，同值按维度稳定升序（`src_prefix` 按 `family, src_prefix, bits`）。
- 响应：

```json
{
  "items": [
    {"group_by": "src_prefix", "src_prefix": "10.1.2.0/24", "packets": 123, "samples": 5}
  ],
  "next_cursor": null,
  "requestId": "b1e2..."
}
```

`group_by=rule` 时维度字段是 `rule_index`；`action` 是 `action`；`dst_port` 是 `dst_port`；
只返回当前 `group_by` 对应的维度字段（其它维度字段不出现）。`summary` 不分页，`next_cursor` 恒为 `null`。

### 2.2 `GET /internal/v1/traffic/timeseries`

参数：`agent_ids,from,to[,interval][,group_by][,可选过滤]`

- `interval`：`1m` / `5m` / `1h`；默认 `1m`；其它值 → `invalid_range`。白名单映射到 SQL，不拼字符串：
  - `1m` → `date_trunc('minute', rw.window_start)`
  - `5m` → `to_timestamp(floor(extract(epoch from rw.window_start) / 300) * 300)`
  - `1h` → `date_trunc('hour', rw.window_start)`
- `group_by` 同 `summary`，默认 `src_prefix`。
- **最多 2000 个点**：先按 `ceil((to-from)/interval) > 2000` 直接 `invalid_range`；再按实际返回行数
  （桶 × 维度）校验，`> 2000` 同样 `invalid_range`（提示缩小范围或增大 interval），**不静默截断**。
- 排序：`bucket_start ASC`，同桶内按维度稳定升序。
- 响应：

```json
{
  "points": [
    {"bucket_start": "2026-11-20T10:05:00Z", "group_by": "src_prefix",
     "src_prefix": "10.1.2.0/24", "packets": 42, "samples": 2}
  ],
  "next_cursor": null,
  "requestId": "b1e2..."
}
```

### 2.3 `GET /internal/v1/traffic/topn`

参数：`agent_ids,from,to[,by][,limit][,可选过滤]`

- `by`：`rule` / `action` / `dst_port` / `src_prefix`，默认 `rule`；其它值 → `invalid_dimension`。
- `limit`：默认 `20`，允许 `1..100`。
- 按 `packets DESC` 排名，同值按维度稳定升序；`rank` 从 `1` 开始。
- 响应：

```json
{
  "items": [
    {"rank": 1, "group_by": "rule", "rule_index": 7, "packets": 900, "samples": 12}
  ],
  "next_cursor": null,
  "requestId": "b1e2..."
}
```

### 2.4 `GET /internal/v1/traffic/windows`

参数：`agent_ids,from,to[,limit][,cursor]`

- 返回窗口事实，不聚合。`window_start IS NULL` 的窗口不返回。
- `limit`：默认 `100`，允许 `1..200`。
- 排序与 keyset 游标：`(window_start DESC, agent_id ASC, window_id DESC)`；游标编码上一页最后一行，
  **禁止 offset**。翻页无重复、无遗漏。
- 响应：

```json
{
  "items": [
    {"agent_id": "agent-1", "window_id": 42, "window_start": "2026-11-20T10:00:00Z",
     "window_ms": 1000, "complete": true, "truncated": false, "row_count": 17,
     "config_version": 3, "src_prefix_v4_bits": 24, "src_prefix_v6_bits": 56}
  ],
  "next_cursor": "eyJ2IjoxLCJ0Ijo...",
  "requestId": "b1e2..."
}
```

`next_cursor` 为 `null` 表示没有下一页；非 null 时原样回传给下一次请求的 `cursor`。

### 2.5 `GET /internal/v1/traffic/samples`

参数：`agent_ids,window_start[,window_id][,limit][,cursor]`

- `window_start`：必填，ISO-8601 带时区，精确匹配 `report_window.window_start`；否则 `invalid_range`。
- `window_id`：可选，0 至有符号 64 位整数上限。与 `agent_ids` 和 `window_start` 一起限定所选窗口。同一 Agent 在同一时刻有多个窗口时，下钻需携带该值，翻页沿用原筛选。
- `limit`：默认 `100`，允许 `1..200`。
- 从 `report_window` → `report_sample`，再按 `(agent_id, window_id, key_hash)` `LEFT JOIN report` 取维度。
  若样本 join 不到 `report`（数据不一致）：**不伪造空维度**，记 WARN 并跳过该行。
- 排序与 keyset 游标：`(agent_id ASC, window_id ASC, key_hash ASC, ts_offset_ns ASC)`；禁止 offset。
- `five_tuple` 仅原样展示，不反解析、不作为过滤/分组条件。
- 响应：

```json
{
  "items": [
    {"agent_id": "agent-1", "window_id": 42, "window_start": "2026-11-20T10:00:00Z",
     "key_hash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
     "five_tuple": "10.1.2.3:1234 -> 10.9.8.7:8080 TCP", "ts_offset_ns": 123456,
     "direction": 1, "family": 4, "action": 0, "reason": 0, "rule_index": 0,
     "src_prefix": "10.1.2.0/24", "dst_addr": "10.9.8.7", "dst_port": 8080, "protocol": 6}
  ],
  "next_cursor": null,
  "requestId": "b1e2..."
}
```

`key_hash` 输出 64 位小写 hex。维度字段全部来自 `report`（非空）；`window_start` 来自 `report_window`。

### 2.6 `GET /internal/v1/agents/config-status?agent_id=agent-m1`

`agent_id` 必填，使用证书 CN 对应的 Agent ID。未知 Agent 返回 `404 agent_not_found`。
对 active Agent，期望版本采用 GetConfig 的规则，取所属组的最高已发布版本。无分组、组内未发布、
pending 或 revoked 时 `desired_version=0`。 `applied_version` 读自 Agent 记录，
从未上报时为 `null`，Agent 上报内建配置时为 `0`。 `capabilities` 是最近注册上报的对象，未注册时为 `null`。
其中 `fragment_config=true` 表示 Agent 声明支持 E6-c。为 `false` 或缺失时视为未确认支持。
Pre-E6-c Agent 会忽略分片字段，版本追平及 `ack.result=applied` 表示它应用了所支持的字段。

| `state` | 含义 |
|---|---|
| `no_config` | 当前没有可下发配置 |
| `awaiting_ack` | 有目标版本，尚未应用且未收到该版本的回执 |
| `applied` | Agent 已确认应用目标版本，心跳也可确认 |
| `rejected` / `failed` | 目标版本尚未应用，目标版本回执为拒绝或失败 |
| `ahead` | 已应用版本高于当前组的目标版本，GetConfig 不回退 |

`ack` 仅对应目标版本，无记录时为 `null`。 `received_at` 是控制面首次写入该回执的时间，
重试会更新结果和诊断。 `applied_at` 是 Agent 报告的时间，可为空。示例中 Agent 仍在用版本 41。
目标版本被拒绝或应用失败时，`applied_version` 仍为最近一次确认的版本。回滚采用重新发布有效文档得到的新版本。

```json
{
  "agent_id": "agent-m1",
  "machine_id": "probe-agent",
  "group_id": "group-a",
  "status": "active",
  "capabilities": {"config_schema": [1], "default_action": [0], "rules_execution": true, "fragment_config": true},
  "desired_version": 42,
  "applied_version": 41,
  "state": "failed",
  "ack": {
    "result": "failed", "applied_at": null, "received_at": "2026-12-30T10:00:05Z",
    "apply_ms": 15, "degraded_features": [], "error_code": "bpf.write_config_failed",
    "error_detail": "map update failed"
  },
  "requestId": "req-config-42"
}
```

### 2.7 `GET /internal/v1/traffic/window-rules`

使用 `windows` 的 `agent_ids`、`from`、`to`、`limit` 和 `cursor`。两端点共用窗口排序和游标，
调用方可用同一组参数与同一游标切换。每项含完整的 `window` 和 `rule_hits`。
同一窗口内按报告的 `rule_index`、`action` 和 `reason` 合计包数。空窗口的 `rule_hits` 为 `[]`。
聚合记录按 `(agent_id, window_id)` 关联窗口，包数与判决来自 `report`，无需样本。

| `attribution` | 含义 |
|---|---|
| `matched` | 从该窗口的历史配置解析出 `rule_id` 与该文档的 `group_id` |
| `default_config` | `config_version=0`，Agent 使用内建配置 |
| `no_rule` | 正版本且 `rule_index=0`，未命中配置中的规则 |
| `unresolved` | 正版本且索引非零，历史文档缺失、无法解码、配置 schema 版本不受支持或索引无法解析 |

未解析到规则时 `rule_id` 和 `group_id` 为 `null`。每条均保留原始版本、索引与判决。
E6-c 未解析非首片被分片策略丢弃时报告 `action=1, reason=0, rule_index=0`。显式 PASS 且没有
命中其他规则时报告 `action=0, reason=0, rule_index=0`。正版本的这两类记录均归为 `no_rule`。
发布新配置后，旧窗口仍按其 `config_version` 关联历史规则和判决。

```json
{
  "items": [{
    "window": {
      "agent_id": "agent-m1", "window_id": 1099511627800, "window_start": "2026-12-30T10:00:00Z",
      "window_ms": 1000, "complete": true, "truncated": false, "row_count": 1,
      "config_version": 41, "src_prefix_v4_bits": 24, "src_prefix_v6_bits": 64
    },
    "rule_hits": [{
      "config_version": 41, "rule_index": 1, "group_id": "group-a", "rule_id": "old-rule",
      "attribution": "matched", "action": 0, "reason": 1, "packets": 20
    }]
  }],
  "next_cursor": null,
  "requestId": "req-window-41"
}
```

### 2.8 `GET /internal/v1/traffic/rule-summary`

使用 `agent_ids`、`from`、`to` 和 `limit`（默认 100，范围 1–200）。按包数降序返回，`next_cursor` 为 `null`。
先按每条报告的历史版本解析，再按 `group_id`、`rule_id`、`action` 和 `reason` 汇总命中。
不同组的同名规则各自汇总。无法解析的记录保留独立的版本和索引。 `versions` 给出每个原始版本和索引的明细。
既有 `summary`、`timeseries`、`topn` 的 `rule` 维度仍按原始索引汇总。

```json
{
  "items": [{
    "group_id": "group-a", "rule_id": "old-rule", "attribution": "matched",
    "action": 0, "reason": 1, "packets": 27,
    "versions": [
      {"config_version": 39, "rule_index": 2, "group_id": "group-a", "rule_id": "old-rule",
       "attribution": "matched", "action": 0, "reason": 1, "packets": 7},
      {"config_version": 41, "rule_index": 1, "group_id": "group-a", "rule_id": "old-rule",
       "attribution": "matched", "action": 0, "reason": 1, "packets": 20}
    ]
  }],
  "next_cursor": null,
  "requestId": "req-rule-summary"
}
```

### 2.9 `GET /internal/v1/agents/directory`

返回按 Agent ID 升序排列的数组，每项包含 `agent_id`、`machine_id` 和 `group_id`。
尚未绑定机器或组的字段为 `null`。S2-7 管理面用机器 ID 与管理库的机器目录关联。

### 2.10 管理面只读入口

`/api/traffic/agents` 映射至 `/internal/v1/agents/directory`，
`/api/traffic/config-status` 映射至 `/internal/v1/agents/config-status`。
`/api/traffic/{summary,timeseries,windows,window-rules,rule-summary,samples}` 保留对应控制面端点的参数、
成功响应和游标。开发开关默认关闭并返回 `403 traffic_access_restricted`，控制面不可达时返回
`503 report_unavailable`。管理面响应使用 `Cache-Control: no-store`。

## 3. 错误

统一响应体：

```json
{"code": "invalid_range", "detail": "range must not exceed 30 days", "requestId": "b1e2..."}
```

同时回写同值 `X-Request-Id` 响应头。`detail` 是给人看的短句，**不包含 SQL、表名、堆栈**。

| code | HTTP | 触发 |
|---|---|---|
| `invalid_range` | 400 | `agent_id`、`from`、`to` 或 `window_start` 缺失或非法、`from >= to`、跨度 >30 天、`limit` 越界、`interval` 非法、时间桶或实际点数 >2000、`cursor` 非法（base64url/JSON/字段不匹配）、过滤参数越界 |
| `too_many_agents` | 400 | `agent_ids` 去重后 >50 |
| `invalid_dimension` | 400 | `group_by` / `by` 不在允许值 |
| `agent_not_found` | 404 | 配置生效查询的 Agent ID 不存在 |
| `report_unavailable` | 503 | 查询存储不可用（连接获取失败/资源故障/超时），可重试语义 |
| `internal_error` | 500 | 未分类异常；`detail` 固定为 `internal server error`，不泄漏异常消息 |

空结果一律 `200` + 空数组。错误一律走 `QueryExceptionHandler`
（`@RestControllerAdvice(assignableTypes = TrafficQueryController.class)`），不影响现有
`ConfigPublishController` 的行为。

## 4. 实现语义（与 plan 的关系 / 偏离记录）

- 契约基线：`plan-capability-completion.md` §7.1/§7.2、§8.2 A3/A4。本文在不冲突的前提下把参数级细节
  冻结下来；与 plan §7 的差异只有：
  1. plan §7.1 写 `X-Request-Id` “必传/回传”，本任务改为“**缺失时生成 UUID 并回传，不做鉴权**”，
     与 `ConfigPublishController` 的现有行为一致（任务书 §1.1 明确要求）。
  2. plan §7.1 未写 `agent_ids` 必填；本文按任务书冻结为**必填 1–50**，禁止隐式全量。
- 与 `plan-proto-v2.md` §5.3 的渲染建议：那里写 `bits=0 时只显示地址`；本文统一渲染为
  `地址/bits`（含 `/0`），原因是分组键与响应字段必须是稳定的 CIDR 文本，避免“只显示地址”后
  v4/v6 与不同 bits 难以机器区分。
- `interval` 缺失时默认 `1m`（plan 未规定默认值；`summary` / `topn` 的默认值在 plan §7.1 已给）。
- `src_prefix` 的字节布局：IPv4 占 16 字节的前 4 字节、其余为 0；IPv6 为完整 16 字节。
  渲染：family=4 → `a.b.c.d/bits`；family=6 → IPv6 文本 + `/bits`。分组键包含
  `family` + 前缀长度（v4 用 `report_window.src_prefix_v4_bits`，v6 用 `src_prefix_v6_bits`），
  避免 v4/v6 或不同前缀长度混组。
- SQL 一律从 `control.report_window rw` 开始，`JOIN control.report r ON r.agent_id = rw.agent_id
  AND r.window_id = rw.window_id`；范围条件只用 `rw.window_start >= :from AND rw.window_start < :to`
  且 `rw.window_start IS NOT NULL`；`agent_ids` 用
  `rw.agent_id = ANY(string_to_array(:agentIds, ','))`（参数绑定，不拼 `IN (...)`）。
- 索引：只使用既有 `report_window_agent_start_idx` 与 `report_agent_{action,rule_index,dst_port,src_prefix}_idx`；
  **本任务不新增/修改 Liquibase changeset**。`control.report` 没有 `window_start` 列，不按它建索引。
- 分页：`LIMIT :limit + 1` 判断下一页；cursor 是 base64url 的紧凑 JSON（`v=1` + 排序键），
  解码失败/版本或字段不匹配 → `invalid_range`。

## 5. 示例 curl

```bash
# summary：最近 30 天、两个 agent、按源前缀、只取 pass
curl -sS "http://127.0.0.1:8082/internal/v1/traffic/summary" \
  -H "X-Request-Id: demo-1" \
  --get --data-urlencode "agent_ids=agent-1,agent-2" \
  --data-urlencode "from=2026-10-21T00:00:00Z" \
  --data-urlencode "to=2026-11-20T00:00:00Z" \
  --data-urlencode "group_by=src_prefix" \
  --data-urlencode "limit=100" \
  --data-urlencode "action=0"

# timeseries：6 小时、5 分钟桶、按 rule
curl -sS "http://127.0.0.1:8082/internal/v1/traffic/timeseries" \
  --get --data-urlencode "agent_ids=agent-1" \
  --data-urlencode "from=2026-11-20T00:00:00Z" \
  --data-urlencode "to=2026-11-20T06:00:00Z" \
  --data-urlencode "interval=5m" --data-urlencode "group_by=rule"

# topn：默认 rule、前 20
curl -sS "http://127.0.0.1:8082/internal/v1/traffic/topn" \
  --get --data-urlencode "agent_ids=agent-1,agent-2" \
  --data-urlencode "from=2026-11-19T00:00:00Z" \
  --data-urlencode "to=2026-11-20T00:00:00Z"

# windows：第一页 + 用 next_cursor 翻第二页
curl -sS "http://127.0.0.1:8082/internal/v1/traffic/windows" \
  --get --data-urlencode "agent_ids=agent-1" \
  --data-urlencode "from=2026-11-19T00:00:00Z" \
  --data-urlencode "to=2026-11-20T00:00:00Z" --data-urlencode "limit=2"

# samples：某个精确 window_start
curl -sS "http://127.0.0.1:8082/internal/v1/traffic/samples" \
  --get --data-urlencode "agent_ids=agent-1" \
  --data-urlencode "window_start=2026-11-20T10:00:00Z" --data-urlencode "limit=100"
```
