# 覆盖率冷启动验收（Coverage 步骤必须冷跑也绿）

## 背景

`fast (fmt, clippy, L0-L2)` 的 Coverage 步骤曾经依赖
`target/*/build/probe-*/out/probe`：那只是 `probe/build.rs` 的副作用产物，不是契约路径。
2026-11-30 的冷缓存 run（`bfeb45a`，run 46425764229）里该 glob 为空，`cargo build -p probe`
又因为 unit 已 fresh 不会重跑 build script，于是 coverage 直接失败；历史上它一直绿，是因为
缓存里带了整个 `target/`（2.3 GB）把问题盖住了。

修复后 `scripts/ci/coverage.sh` 的取值顺序是：

1. 快路径：`target/debug|release/build/probe-*/out/probe`（前序 clippy/nextest 已经跑过 build script）；
2. 契约路径：上一步不存在时执行 `cargo xtask bpf`，用 `target/bpfel-unknown-none/debug/probe`
   作为 `PROBE_EBPF_PREBUILT`。

`ci.yml` 的 cargo 缓存已不再包含 `target/`，所以每次 push 都是冷缓存；本 runbook 用来证明
“冷缓存 + 热缓存”两种状态都绿，并且这个证明可以重复。

## 前置条件

- 仓库：`whsaohdoa/e-bpf`；本地在 `D:\repos\rust\eBPF\probe`（宿主机）或 `/workspace/probe`（容器 `aya-dev`）。
- 工具：宿主机 `gh`（已登录，能读写 Actions/cache 与 run）；容器里有 nightly + `bpf-linker`。
- 权限：能 `gh cache delete --all`（仓库写权限）。
- 分支状态：待验收的 commit 已 push。

## 影响面

- 只影响 Actions 缓存与覆盖率步骤；不改源码、不改 ABI/CSV、不需要特权。
- `gh cache delete --all` 不可逆：会清掉全部 Actions 缓存，下一次 run 全量冷编译（Rust 侧约 5–10 分钟）。
  这正是本 runbook 想要的“冷”。

## 步骤

### A. 容器内证明脚本本身冷跑可绿

```bash
# 容器 aya-dev（宿主机没有 cargo）
cd /workspace/probe
rm -rf target
bash scripts/ci/coverage.sh
```

### B. 证明 CI 冷缓存绿（主验收）

```bash
cd /d/repos/rust/eBPF/probe        # 宿主机 git 仓库根

# 1) 清空 Actions 缓存，制造真正的冷启动
gh cache delete --all -R whsaohdoa/e-bpf
gh api repos/whsaohdoa/e-bpf/actions/caches --jq '.actions_caches | length'   # 预期 0

# 2) 推一个 commit 触发 ci.yml（也可以 gh workflow run ci.yml -R whsaohdoa/e-bpf --ref <branch>）
git push origin HEAD:<branch>

# 3) 看 run 结果
gh run list -R whsaohdoa/e-bpf --limit 3
```

### C. 热缓存再跑一次（证明不是靠某次巧合）

缓存写完后再触发一次同分支 run（不删缓存）：

```bash
gh workflow run ci.yml -R whsaohdoa/e-bpf --ref <branch>
```

## 验证

冷、热两次 run 都必须满足：

```bash
# 取最新 run id
RID=$(gh run list -R whsaohdoa/e-bpf --limit 1 --json databaseId --jq '.[0].databaseId')

# fast job 必须 success（Coverage 是 continue-on-error 的 report-only 步骤，
# 但它的日志里仍要出现对象来源与 lcov 生成）
gh run view "$RID" -R whsaohdoa/e-bpf --json jobs \
  --jq '.jobs[] | "\(.name)\t\(.conclusion)"' | grep -E '^(fast|bpf object|gate)\b'

# lcov 产物必须上传成功（不是 "No files were found"）
gh run view "$RID" -R whsaohdoa/e-bpf --log 2>/dev/null | grep -E '\[coverage\] eBPF object|Finished report saved' | head -5
```

预期（三条同时成立）：

1. `fast (fmt, clippy, L0-L2)`、`bpf object`、`gate` 三个 job 都是 `success`；
2. coverage 日志出现 `[coverage] eBPF object: <绝对路径>` 与
   `Finished report saved to target/lcov.info`；
3. `upload lcov` 步骤没有 `No files were found with the provided path: target/lcov.info`。

冷跑额外预期：coverage 日志出现
`[coverage] no aya-build eBPF object under target/*/build/probe-*/out/, running \`cargo xtask bpf\``
（说明走的是契约路径），而热跑可以命中快路径、直接打印对象路径。

## 回滚

1. 若 CI 因本改动变红：`git revert <merge-commit>`，push 后在 run 页面 **Re-run all jobs**（不要只重跑 fast，
   否则缓存状态不可信）。
2. 若只是缓存 key 改动导致反复冷编译（可接受但慢）：把 `ci.yml` 的 `key` 退回只 hash
   `**/Cargo.lock` 与 `scripts/ci/install-toolchain.sh`；不要重新把 `target` 加回 `path`。
3. 若怀疑缓存残留：`gh cache delete --all -R whsaohdoa/e-bpf` 后重跑，再按 §验证 复核。

## 是否已执行

`待回填`（执行后写 `已执行 YYYY-MM-DD by <name>`，并附冷/热两次 run id 与 Coverage 日志摘要）。
