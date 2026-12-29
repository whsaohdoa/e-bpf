# traffic 开发期本地测试

在 aya-dev 内从 workspace 根执行。只构建开发工具，使用普通用户即可运行。
[场景](examples/local.toml) 使用两个源端口和一个配套的回环接收端。

```bash
cargo build --release -p traffic
bin=${CARGO_TARGET_DIR:-target}/release/traffic
s=traffic/examples/local.toml
"$bin" send --scenario "$s" --dry-run
"$bin" send --scenario "$s" --pps 1000 --secs 1 --stats ndjson
"$bin" send --scenario traffic/examples/offline.toml --dry-run
"$bin" send --scenario traffic/examples/invalid.toml --dry-run  # 预期退出 2
```

## 实验控制台

控制台只绑定 IPv4 回环，使用独立的 viewer/operator Bearer 令牌，并将运行记录写入当前用户指定的私有目录。`traffic watch` 仍是只读入口。

```bash
mkdir -p "$HOME/.traffic-console"
TRAFFIC_CONSOLE_VIEWER_TOKEN=viewer \
TRAFFIC_CONSOLE_OPERATOR_TOKEN=operator \
"$bin" console --listen 127.0.0.1:8787 --workspace "$HOME/.traffic-console"
```

页面支持场景预演、回环实发、暂停、恢复、改速率、停止、批次急停、历史查询、CSV verify、证据清单和 classic pcap 时间线。浏览器上传 CSV/pcap 内容时受 16 MiB 上限约束，服务端不接受路径参数。

Windows 宿主无法直接访问容器端口时，可使用 `traffic console-relay --port <container-port>` 配合 `traffic/scripts/console-forward.ps1`，转发器只连接 `127.0.0.1`，不改写 Host/Origin。

控制台支持英语和简体中文。首次打开时按浏览器首选语言顺序匹配语言与文字体系，未匹配时使用英语。页面右上角的语言选择按浏览器来源保存。语言资源内嵌在本地页面中，缺失的译文逐键使用英语。

新增语言时，以 [英语资源](src/console/locales/en.json) 为模板在 `src/console/locales/` 添加语言文件，并在 [HTTP 页面注册表](src/console/http.rs) 登记 BCP 47 标签、自称和资源路径。沿用语义键和 `{参数名}`。需要复数的译文按目标语言规则填写，并提供 `other`。`cargo test -p traffic --test console_http` 会检查该目录下各语言资源的键和参数。

## 场景与复现

- TOML 必填 seed、rate_pps（1…1,000,000）与 1…256 个 profile。单发送线程，
  默认运行 1 秒。可用 `--seed`、`--pps`、`--secs` 覆盖。单独指定 `--count` 时按速率
  计算时限，最长 3600 秒。预演逐包计算哈希，耗时随计划包数增长。
- 按正整数权重平滑轮转。各 profile 的源地址和端口按 roundrobin、uniform
  或 zipf（指数 1）选择，目的地址轮转。payload 默认 64 字节的 A，另支持 zeros、
  random 和 seq（前 4 字节为从 0 开始的全局序号，大端）。IP 层 MTU 上限 1500。
- 源前缀默认 IPv4 /24、IPv6 /64，可用 `--src-prefix-v4`、`--src-prefix-v6`
  调整到与 probe 一致。标签还包含目的地址、目的端口和协议。重叠标签默认拒绝，
  演示可用 `--strict-labels=false`，对账要求严格标签。
- [离线示例](examples/offline.toml) 覆盖 TCP、UDP、IPv6、VLAN、QinQ 和负向夹具。
  外层标签用 outer_vlan。fixtures 按仓库 index.tsv 中的文件名装载，需要构建时的
  夹具目录可读。被拒绝的帧不产生五元组或期望聚合行。
- 预演不创建 socket。每个 profile 的 tuple_hash 是按尝试顺序对地址、端口、协议
  的网络序字节计算的 FNV-1a 64，便于与实际运行的末条统计核对。

## 实际发送与控制

仅限固定回环源和目的地址、UDP、无 VLAN。发送端和接收端先同时绑定，
每侧最多 256 个互不冲突的 socket，退出自动释放。自定义 MAC 只在离线构帧生效。
默认首个发送错误即停，`--no-fail-fast` 继续累计，结束仍返回 1。

加 `--control-stdin` 可逐行输入 `pause`、`rate 2000`、`resume`、`stop`。
暂停冻结有效时长，恢复不补发。输入结束也会停止。统计每秒及结束时写 stdout，
诊断走 stderr。查看 `final=true` 的记录，planned 是初始计划，attempted 是实际尝试，
sent 为成功发送，failed 为 send_err 与 would_block 之和。received 是本地实际读到的数量，
不保证等于 sent。pps_1s 按采样间隔计算，pps_avg 按包含暂停的总用时计算。
改速、提前停止及发送失败可能导致静态场景计划与实发量不同。

## pcap 回放

只读 classic pcap（µs/ns × 小端/大端 4 种 magic，linktype 仅 EN10MB）；pcapng 与其他
linktype 明确报错。默认流式单遍读取，`--preload` 先全量装载再回放，默认内存上限
64 MiB，可用 `--preload-max-bytes` 调整，超限报错退出。坏文件报记录号与字节偏移。

```bash
f=/path/to/capture.pcap
"$bin" replay "$f" --dry-run --speed 2        # 离线：虚拟时钟，不 sleep，不开 socket
"$bin" replay "$f" --dry-run --rate 1000 --loop --count 5
"$bin" replay "$f" --raw --iface lo --rate 1000   # 真发：复用 send 的 AF_PACKET 发送器
```

- `--speed X`（默认 1）按 `原间隔 / X` 调度，X>1 加速，首帧为基准、不等待历史；
  `--rate N` 忽略原时间戳按每秒 N 帧均匀调度；两者互斥。时间换算为整数算术，按轮次
  累积、逐帧四舍五入到纳秒，无浮点漂移。
- `--loop` 在 EOF 回到文件头重建时间基准（零间隙：下一轮首帧沿用上一轮末帧的截止
  时间），必须同时给 `--secs` 或 `--count`。`--count` 限制交给发送器的帧数（跳过帧
  不计），`--secs` 限制回放时间；非 IP 帧默认跳过并计数原因，`--send-non-ip` 原样
  发送。截断帧（incl_len < orig_len）按捕获内容原样发送并计入 `truncated`，不补齐。
- 帧按 1 ms 窗口合并批量提交（每批最多 32 帧，批内首帧截止时间对齐），发送失败
  沿用带 1 ms 退避的重试，阻塞/可重试错误预算 1 秒，Fatal 立即结束并写入
  `runtime_error`。
- 统计走 NDJSON（stdout），结束时 stderr 另打印一行 `replay: planned=… sent=… skipped=…`。
  `run.mode="replay"`、`run.pcap` 为文件路径、`run.speed`/`run.target_pps` 按模式填
  一个；`replay` 字段含 `sent`、`skipped`、`loops`、`eof`、`truncated`、`records`、
  `count_hit`、`secs_hit`、`skipped_reasons`。`eof` 仅在最后一轮读到文件尾且未再循环
  时为 true；被 `--count`/`--secs` 停止时为 false。退出码：0 成功；1 文件 I/O、发送
  或重试超时；2 参数错误、坏 pcap 或 preload 超限。

## 离线对账

使用已关闭的 aggregates.csv，列序见 [sink.rs](../probe/src/sink.rs)。以下用临时文件
演示一个完整窗口，实际使用时替换路径、接口和参数。样本 CSV 不参与计数。

```bash
csv=$(mktemp)
cat > "$csv" <<'CSV'
window_start_ms,window_end_ms,iface,direction,src_prefix,dst_addr,dst_port,protocol,action,rule_id,count,first_seen_ms,last_seen_ms,sample_dropped,degraded,window_complete
1000,2000,lo,ingress,127.0.0.0/24,127.0.0.2,5300,17,pass,0,1000,1000,1999,0,0,1
CSV
"$bin" verify --scenario "$s" --csv "$csv" --iface lo --window-ms 1000 --strict
"$bin" verify --scenario "$s" --csv "$csv" --window-ms 1000 --count 999 --json  # 预期退出 3
rm -- "$csv"
```

- 时间为 Unix 毫秒。用 `--start-ms` 指定首个计划窗口的起点，否则依次采用
  `--from-ms`、所选首窗。按窗口起点筛选半开区间 `[--from-ms, --to-ms)`。
  有前导缺窗或只查中段时应显式提供原始起点。窗口宽度默认 10000 ms。
- 同一键允许相邻一窗偏移，计数只消费一次。差异显示匹配后仍有余缺的窗口，
  原始行逐窗比较用 `--strict`。离线工具无法推断真实发送相位，严格模式要求调用方
  对齐发送计划与采集窗口。默认忽略 action 和 rule_id，可显式指定 `--ignore-action`
  或对全部键指定 `--assert-action pass:0` 等固定组合。
- 跳过末尾不完整窗口。多个接口需指定 `--iface`。重复完整键、损坏行、计数溢出、
  时间戳越界均报错。probe 把纳秒截断为毫秒，末包时间可能与窗口终点显示为同一毫秒。
  窗口归属以 window_start_ms 为准。
- 不完整中间窗按数据错误处理。退出 0 表示命令成功或一致，1 表示文件、数据或运行错误，
  2 表示参数或场景错误，3 表示差异或未选中任何完整记录。
- `--json` 返回 profiles 和 differences。按 profile 查看 expected、counted 和 delta
  （实计减期望），再按 missing、extra、count 定位窗口与聚合键。无法归属的多余键
  标为 `<unmatched>`。sent 为静态计划包数，实际发送成功量见发送端统计。

[设计](../docs/design/traffic-generator-plan.md) · [工作包](../docs/design/E11-implementation-plan.md)
