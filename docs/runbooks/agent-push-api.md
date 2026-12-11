# 无 push/SSH 时的分支重建（GitHub Git Data API）

## 背景与使用场景

本机现状（2026-12-11 更新）：宿主 `origin` 是 HTTPS URL，`git push/fetch origin` 仍不通（schannel
`SEC_E_NO_CREDENTIALS`）；但 **SSH over 443 已打通**（见下节），`git push git@github.com:…` 可用；
容器 `aya-dev` 能走 HTTPS `git fetch`，但没有 push 凭据/SSH key。

推送优先级：**`git push`（SSH URL）→ `tools/gh-push-branch.sh`**。脚本仍是必要的兜底：两者都不可用、
或需要把本地链以「非 Fast-forward」方式重建成远端分支（例如本仓库早期 API 链，其 commit sha 因日期归一化
与本地不同）时，只能用它。它是 push 的替代通道，不是 push 的加速通道。

## SSH 通道（2026-12-11 起可用）

```bash
ssh -T git@github.com        # Hi whsaohdoa! You've successfully authenticated, but GitHub does not provide shell access.
git push -u git@github.com:whsaohdoa/e-bpf.git HEAD:refs/heads/<branch>
```

- 依赖 `~/.ssh/config` 的 `Host github.com → HostName ssh.github.com, Port 443, IdentityFile ~/.ssh/id_ed25519_dsh`；
  **不要**直接 `ssh -T git@ssh.github.com`（主机名不匹配 config，会退回默认 key 并 Permission denied）。
- `git push` 保留原始 commit sha（不像 API 重建会被归一化日期），验收直接比对 `git rev-parse HEAD` 与
  `git ls-remote … refs/heads/<branch>`；临时分支已实测 51aedf0d… == 51aedf0d…。
- 已存在的 API 链分支与本地链 sha 不同，直接 push 是 non-fast-forward；本项目禁 force，
  要么用脚本 `--expect-head` 更新，要么开新分支。

## 前置条件

- 工具：`bash 4+`、`git`、`gh`（容器内 `apt-get install gh` 可装，实测 2.45.0 可用）。
- 凭据：`GH_TOKEN` 或 `GITHUB_TOKEN`（repo 写权限）；脚本不读取、不打印、不把 token 写进 git URL。
- 基线：`--base` 指定的 ref（默认 `origin/main`）必须是**远端已存在**的提交；它的 tree 会在创建第一个
  远端 tree 时作为 `base_tree` 使用。
- 历史：`base..HEAD` 必须是**线性**链（每个提交的父提交就是链上前一个），不支持 merge/乱序；
  不支持子模块条目（`160000`）。
- 远端目标分支默认必须**不存在**：脚本只 `POST /git/refs` 创建 `refs/heads/<new>`，绝不 force/update-ref。
  确需重建已有分支（例如 rebase 到新 main 之后）时，显式传 `--expect-head <远端当前 head sha>`：
  脚本先校验远端 head 仍等于该 sha，才 `PATCH /git/refs/heads/<branch>`（`force:true`）；
  远端已前进则非零退出，**绝不盲 force**。

## 影响面

- 远端：只新增 `refs/heads/<new>` 及其 blob/tree/commit 对象；失败时对象可能已创建但无 ref 指向
  （GitHub 侧不可达、会被回收，不影响任何分支）。
- 本地：只读 git 对象，不改工作树、不改索引、不改任何 ref。
- 不可逆点：如果分支名拼错且远端已存在，脚本直接失败退出，不会覆盖；创建成功后需人工按“回滚”删 ref。
- 副作用：commit sha 与本地不同（见下节），依赖本地 sha 的脚本/记录不能直接引用远端 sha。

### sha 归一化限制（必读）

GitHub 在服务端创建 commit 时会把 author/committer 日期**归一化到 UTC**，因此远端 commit sha
**必然**与本地不同；即使 api 接受我们传入的 `+08:00` 偏移，落库后仍是 UTC。等价性只能由
**内容 sha** 证明，脚本已逐项校验：

- 每个 blob：远端返回 sha == 本地 `git hash-object`（脚本还会先自校验 blob 可重新哈希）；
- 每个 commit：远端返回 tree sha == 本地 `git rev-parse <commit>^{tree}`，不一致立即失败退出；
- 远端 parent 链 == 本地 parent 映射（localSha → remoteSha）。

空提交（diff 为空）时 GitHub 拒绝 `base_tree` + 空 tree 数组（HTTP 422），脚本复用父提交的远端
tree，并断言本地 tree 与父 tree 相同。

## 步骤

工作目录：容器内任意 git 工作树（脚本自动 `cd` 到 `git rev-parse --show-toplevel`）。

1. 准备凭据（容器内；不要 echo token，用完删除）：

   ```bash
   # 宿主（不在终端回显）：gh auth token > .tmp/push-test/gh-token
   # 容器内读取（工作区挂载，路径等同）
   export GH_TOKEN="$(cat /workspace/.tmp/push-test/gh-token)"
   ```

2. 确认基线、历史线性、目标分支不存在（脚本会再查一次）：

   ```bash
   git log --oneline origin/main..HEAD
   git rev-list --count origin/main..HEAD
   gh api repos/whsaohdoa/e-bpf/git/ref/heads/<new-branch>   # 期望 HTTP 404
   ```

3. 执行（分支名必填；`--base` 默认 `origin/main`；`REPO=owner/repo` 可覆盖推导结果）：

   ```bash
   tools/gh-push-branch.sh test/gh-push-$(date +%s) --base origin/main

   # 更新已有分支（rebase 后）：--expect-head 是旧远端 head 的 lease 校验值
   tools/gh-push-branch.sh chore/agent-env-hardening --base origin/main \
     --expect-head <旧远端 head sha>
   ```

   成功时 stdout 输出 `branch` / `remote` / `local` / `url`，以及逐个提交的
   `local sha -> remote sha` 映射；stderr 是 `[gh-push]` 日志（blob/tree 的 local/remote sha 对比）。

4. 用脚本输出的 remote head sha 开 PR 或做后续验证（不要用本地 sha 当远端 sha）。

## 验证

```bash
BR=<new-branch>; API=repos/whsaohdoa/e-bpf
git ls-remote origin "refs/heads/$BR"                       # 远端 head
gh api "$API/git/ref/heads/$BR" --jq .object.sha            # 应与上一行一致
gh api "$API/git/commits/<remote-head>" --jq .tree.sha      # 与本地 HEAD^{tree} 比较，必须相等
# 中间提交：对脚本映射里的每个 local->remote，比较
gh api "$API/git/commits/<remote>" --jq .tree.sha           # == git rev-parse <local>^{tree}
git rev-parse 'HEAD^{tree}'
```

预期：每个远端 commit 的 tree sha 与本地对应 commit 的 tree sha 相等；远端 parent 链与映射一致；
重复执行同一分支名且**不传** `--expect-head` 必须非零退出（`已存在；拒绝覆盖`），且远端 ref sha 不变。
租约模式下：传 stale 的 `--expect-head` 必须非零退出（`远端分支已前进`）；只有当远端 head 仍等于
`--expect-head` 时才允许 `force:true` 更新，并在更新后复查远端 ref sha == 新 head。

### 本次执行记录（2026-12-11，容器 aya-dev）

- 测试 worktree：`/workspace/.tmp/wt-push-test`，基线 `origin/main` = `6e7a355`，4 个本地提交
  （新增嵌套文件/修改/删除/空提交）。
- 一次性远端分支：`test/gh-push-branch-1796995091`，remote head `2524e390bcc8ba9271f6005d2364e27d7b12afa0`。
- 4 个提交的远端 tree sha 全部 == 本地 tree sha；远端 head tree
  `c14ead27b1ff915800d9cd75d26f3bcf83a1c0ea` == 本地 `HEAD^{tree}`；parent 链全部匹配。
- 重复推同名分支：exit 1，远端 ref sha 前后均为 `2524e39…`（未覆盖）。
- 测试结束已 `DELETE /git/refs/heads/test/...` 并删除 worktree，`git ls-remote` 已无该分支。

### 租约更新记录（2026-12-11，rebase 后重建既有分支）

- 场景：`chore/agent-env-hardening` 因远端 main 前进（`6e7a355` → `48fd3166`，PR #29）需要 rebase；
  旧远端 head `96fd15c0c3aee9d04c81deb8856aafafa775a54b`。
- 命令：
  ```bash
  tools/gh-push-branch.sh chore/agent-env-hardening --base origin/main \
    --expect-head 96fd15c0c3aee9d04c81deb8856aafafa775a54b
  ```
- 第一次跑因容器网络抖动失败：`Post ".../git/blobs": EOF` 被吞成 422 BadObjectState（旧实现的
  命令替换吞掉了 `die`）；修复为上传失败立即中止后重跑一次成功（见 `0dd2af8`）。
- 结果：8 个提交的远端 tree sha 全部等于本地（8/8）；该次租约更新后的远端 head
  `54ad835de906984a9b73fc87f85fb37c15040797`，其 tree `7a92a7c3af9a67ae5e1bd274a6737b7a39ea3f3a`
  == 本地 `HEAD^{tree}`；首提交 parent = `48fd3166…`（main），远端链上每个 commit 的 parent 指向映射里的
  前一个远端 sha；旧 head 未被他人改动，lease 校验通过。
- 未删除任何 ref：旧链对象仍在远端，如需回退可用 `--expect-head 54ad835d…` 再指回。
- 注意：写完本条记录本身又是一次提交 + 租约推送（head 会再前进一次），所以上面的 sha 只是当次重建的
  证据点，不等于当前 head；当前 head 用
  `gh api repos/whsaohdoa/e-bpf/git/ref/heads/<branch> --jq .object.sha` 查。

## 回滚

1. 本脚本只新建分支，回滚就是删掉它（确认分支名是本次新建的，不要删长期分支）：

   ```bash
   gh api -X DELETE "repos/whsaohdoa/e-bpf/git/refs/heads/$BR"
   git ls-remote origin "refs/heads/$BR"    # 期望空输出、非零退出
   ```

2. 若脚本中途失败（未创建 ref）：远端可能残留无引用的 blob/tree/commit 对象，不影响仓库状态，
   无需操作；修复原因后换一个分支名重跑即可（同名分支仍不存在，可以直接重跑）。
3. 若误推了错误内容：删 ref 即可，不会影响 main 或其它分支；**不要**用 force push 修。

## 失败处置

| 现象（stderr） | 原因 | 处置 |
|---|---|---|
| `远端分支 refs/heads/<b> 已存在；拒绝覆盖` | 分支名重复 | 换名字；不要手动 update-ref |
| `检查远端分支失败（非 404）：HTTP 401/403` | token 缺失/权限不足/scopes 不含 `repo` | 重新生成 token，确认 `gh auth status`；不要改用 git push 硬试 |
| `基线 commit 不在远端或查询失败` | `--base` 指向未推送的本地提交 | 先把基线推到远端，或改用已存在的远端 ref |
| `tree sha 不一致（commit …）` | 生成树与本地不一致（路径/mode/删除处理有误，或服务端规范化） | 脚本已中止且未建 ref；保留日志中的 tree 对与 entry 数，按 commit 定位；修复后重跑 |
| `远端 blob sha 不一致` | 上传内容被改写 / base64 处理错误 | 同上，中止后排查该 path |
| `提交链非线性（merge/乱序）` | `base..HEAD` 含 merge 或非线性历史 | 先 rebase/整理成线性，再重跑 |
| `不支持子模块条目` | 变更集含 gitlink | 本脚本不支持；改用其它通道或先去掉子模块变动 |
| `HTTP 422 Invalid tree info` | 空 diff 被当成 `base_tree`+空数组（旧版本脚本） | 用当前脚本（空 diff 复用父 tree） |

## 是否已执行

**已执行 2026-12-11 by push-script（容器 `aya-dev`，测试分支 `test/gh-push-branch-1796995091` 已删除）**。
