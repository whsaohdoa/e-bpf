# ADR-0017 spool 溢出与配额：先丢样本、再墓碑、默认保旧

> 状态：已接受
> 日期：2026-12-07
> 决策者：Train0 团队
> 影响面：`agent/src/spool.rs`、`agent/src/bin/probe-agent.rs`、`probe-agent` 的 `--spool-*` 参数、计划 §3 D4/D5、§6.3

## 背景

- E8-3 给 agent 加了磁盘 spool（`<spool-dir>/*.smp` + `*.agg`），用于控制面不可达时缓存并补发窗口。spool 必须有界，否则磁盘会被写满；但「有界」一定要回答「先丢什么」。
- 最初的简化设计是「超预算就整窗丢弃」（只保留最近 N 个窗口）。这样会连聚合一起丢，而聚合是比样本更贵的数据：样本可以重采/少几条，聚合丢了这一窗的统计就没了。
- 样本在 E8-2 就引入了 `truncated` / `sample_dropped` 语义，控制面能解释「这一窗样本不全」；因此「丢样本保聚合」是唯一能保住统计正确性、且控制面可解释的降级路径。
- 另一个方向是「空间不够就删最旧的已提交窗口」（保新）。但已提交未发送的窗口是唯一副本，删掉等于静默丢数据；而「新窗口还没价值密度」也说不通——两者取舍必须显式化、给参数、给默认值。

## 决策

**一句话**：spool 有界，压力下按「样本 → 窗口墓碑 → 整窗丢弃」三级降级；默认 **保旧**（`--spool-overflow=drop-newest`，新窗入墓碑或直接丢弃并计数），只有显式 `drop-oldest` 才删最旧未上报窗口；任何样本丢失/窗口丢弃都必须留下可观测计数。

1. **容量单位与默认值**：spool 同时受字节上限、窗口数上限、保留余量三重约束。默认字节 256 MiB、默认窗口 8640（24 小时，按 1 秒窗口）、默认余量 64 MiB（磁盘剩余低于余量即降级）；`--spool-max-bytes` / `--spool-max-windows` / `--spool-reserve-bytes` 可覆盖。默认值取自计划 §3 D1/D2 与 §4.1 的容量估算（单窗 ≤1000 样本、聚合行数按 key 基数），不是拍脑袋的整数量级。
2. **三级降级**：`check_room`（字节上限/窗口数/`statvfs` 余量）不通过时进入统一 `degrade()`：① 先 `free_samples` 回收 `.smp`（按窗口新→旧，直到至少释放所需字节，计 `evicted_samples`；`.agg` 保留，发送时该窗聚合行置 `sample_dropped=true`）；② 仍放不下则写**墓碑**（`truncated=true`、`aggregates=[]`、`samples=[]`，只允许占用 reserve 预算），控制面看到「这窗存在但无数据」；③ 墓碑也写不下（reserve 太小）或落在 1s 降级退避窗口内 → 整窗丢弃并计数（`tombstoned` / `dropped_unrecorded` 均可观测）。
3. **默认保旧**：`Overflow` 策略默认 `DropNewest`——宁可新窗口进墓碑/丢弃，也不删最旧的未上报窗口；`DropOldest` 是显式选项（`--spool-overflow=drop-oldest`）：压力时先 `free_samples` + `drop_oldest(needed)` 再重试正常写入，只有仍无空间才走墓碑/丢弃（不先删旧数据再墓碑新窗，避免两头都丢）。策略只影响「丢哪个窗口」，不影响「先丢样本」这一前序步骤。
4. **样本淘汰顺序**：新窗口优先、旧窗口后淘汰，且**不区分 pass/block**。按 pass/block 分层淘汰需要 `.smp` 文件内重排（文件是整窗原子提交），收益只是多点 pass 样本，却显著增加提交/恢复复杂度与损坏面；控制面通过 `truncated` 可解释「这窗样本被截断」。
5. **提交顺序**：先写 `.smp` 再写 `.agg`（`.agg` 是「窗口存在」的权威，最后落盘才算提交）；恢复时以 `.agg` 为准，缺 `.smp` 视为样本被淘汰/损坏并把该窗所有聚合行置 `sample_dropped=true`，只有 `.smp` 没有 `.agg` 才是残文件清理，避免发出「有聚合无样本」的半窗。
6. **隔离而非删除**：损坏/不可解析的文件、boot epoch 不一致的窗口（见 ADR-0016）不原地覆盖，移入 `<spool-dir>/quarantine/` 或死信区（`deadletter/`，各带上限，超限按最旧清理），保留排障现场。
7. **可观测**：降级、淘汰、墓碑、丢弃分别计数（`Stats` 的 evicted / tombstoned / dropped 及 spool 文件计数），E10 的 `report_window.truncated` 断言依赖于此；不许静默丢。

## 替代方案与被否原因

- **A. spool 无界，写满再说**：最坏情况写满宿主磁盘，影响业务进程，且磁盘满时内核路径的行为不可控。否。
- **B. 超预算整窗丢弃（只留最近 N 窗）**：连聚合一起丢，统计正确性受损，控制面也无法区分「没采到」和「被丢了」。否——这正是本 ADR 要替换的设计。
- **C. 先丢聚合保样本**：聚合是下游统计的唯一来源，样本只是明细；反了。否。
- **D. 默认 `drop-oldest`（保新）**：删除的是唯一副本（已提交未发送的旧窗口），静默丢数据；新窗口的聚合价值并不更高。否，仅保留为显式选项。
- **E. 样本淘汰按 pass/block 分层**：需要 `.smp` 文件内重排，与整窗原子提交冲突，复杂度和损坏面得不偿失。否（见条款 4）。

## 后果

- 正面：磁盘/窗口有硬上限，最坏情况只损失样本明细或个别窗口，且都留计数与墓碑；控制面能读到 `truncated=true` 的窗口并解释统计口径；恢复/隔离策略让残文件不会伪装成完整窗口。
- 负面/代价：默认保旧意味着「新窗口在长时间断网时可能直接墓碑/丢失」，需要运维理解 `--spool-overflow`；墓碑窗口只保证「这一窗存在但无数据」，不能保证所有窗口都完整；参数（字节/窗口/余量/策略）多，误配会提前降级。
- 配套：`--spool=memory` 用于测试/无盘环境，行为一致但无持久化；升级时 `--spool-legacy=claim|quarantine` 决定历史窗口怎么处理；容量评估按计划 §4.1 的 3 个 QPS 档位做，不要拍脑袋调大上限。

## 证据

- 默认值/上限/死信与隔离：`agent/src/spool.rs:60-97`、`:875-966`
- 三级降级与提交：`agent/src/spool.rs:704-815`、`:1062-1130`
- 样本淘汰（新→旧、不区分 pass/block）：`agent/src/spool.rs:704-745`、`:1203-1204`
- CLI 参数与默认值：`agent/src/bin/probe-agent.rs:208-271`
- 布局与统计：`agent/src/spool.rs:180-198`、`:1364`
- 测试：`agent/tests/disk_full.rs`、`agent/tests/restart.rs`、`agent/tests/offline.rs`；`cargo xtask test --layer all`（PR #18 记录 306 passed / 17 suites）
- 合入记录：PR #18（commit `dd746f9`）

## 关联

- 计划：`docs/design/E8-sample-reporting-plan.md` §3 D4/D5、§6.3、§4.1
- 相邻 ADR：ADR-0016（window_id/epoch；墓碑窗口用同一编码）
- 契约：`docs/Control-Agent-API-v1.md` §5.5（`truncated`/`sample_dropped` 语义）
