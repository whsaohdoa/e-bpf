# agent 工作环境：容器内 worktree（路径映射与收尾）

- 状态：**已执行**（2026-12-11，by Lead agent；`chore/agent-env-hardening` 分支本身即按本手册创建）
- 适用对象：Windows 宿主 + Docker Desktop + dsh agent（pwsh 沙箱 + `docker_*` 工具）改 `probe` 仓库
- 一句话结论：**worktree 一律在容器 `aya-dev` 里创建**（`/workspace/.tmp/wt-<name>`），宿主只负责查看/编辑文件；
  宿主 `git worktree add` 会把 gitdir 写死成 `D:/...` 绝对路径，容器内 git 一律失效。

## 1. 前置条件

- 容器 `aya-dev` 已运行：`docker_ps` 能看到 `aya-dev`（`Up`）。
- 容器到远端可读：`git fetch` 能成功（宿主 `origin` 是 https，`git push/fetch origin` 仍不通；SSH over 443
  已于 2026-12-11 打通，但要走 `git@github.com:` URL，见 `docs/runbooks/agent-push-api.md`。**默认在容器里 fetch**）。
- 工作区外层的 `.tmp/` 可写（`D:\repos\rust\eBPF\.tmp`；不进版本库，由 `probe/AGENTS.md` 声明为临时区）。

```bash
docker_exec(container="aya-dev", command="cd /workspace/probe && git fetch origin main && git rev-parse --short origin/main")
```

预期：打印远端 `main` 的短 sha，且无 TLS/凭据报错。

## 2. 影响面

- 只新增 `.git/worktrees/wt-<name>` 元数据和 `D:\repos\rust\eBPF\.tmp\wt-<name>` 目录；**不动**主工作树
  `probe/` 的 HEAD、索引、未提交改动。
- 路径映射是固定事实：宿主工作区 ↔ 容器 `/workspace`，仓库在容器里是 `/workspace/probe`。
  因此 `/workspace/.tmp/wt-<name>` 在宿主就是 `D:\repos\rust\eBPF\.tmp\wt-<name>`。
- 可逆：见 §5。

## 3. 步骤

### 3.1 创建（在容器里）

```bash
docker_exec(container="aya-dev", command="cd /workspace/probe && git worktree add /workspace/.tmp/wt-<name> -b <type>/<name> origin/main")
```

- `<type>` 按 `docs/PROCESS.md` §2 取 `feat|fix|docs|chore|test|exp`；`<name>` 用短横线描述。
- 复用已有分支时去掉 `-b <type>/<name> origin/main`，改成 `git worktree add /workspace/.tmp/wt-<name> <branch>`。
- 示例（本次任务）：`git worktree add /workspace/.tmp/wt-agent-env -b chore/agent-env-hardening origin/main`。

### 3.2 宿主查看与编辑

- 宿主路径：`D:\repos\rust\eBPF\.tmp\wt-<name>`；agent 直接用 `read` / `write` / `edit` 改这里的文件。
- **所有 git 命令仍走容器**（`docker_exec`），因为该 worktree 的 `.git` 是容器内绝对路径：
  `gitdir: /workspace/probe/.git/worktrees/wt-<name>`。
- 需要跑 Rust/脚本时也用容器路径：`docker_exec(container="aya-dev", command="cd /workspace/.tmp/wt-<name> && …")`。

### 3.3 收尾

```bash
# 提交并推送之后；有未提交改动会拒绝，先备份再 --force
docker_exec(container="aya-dev", command="cd /workspace/probe && git worktree remove /workspace/.tmp/wt-<name>")
docker_exec(container="aya-dev", command="cd /workspace/probe && git worktree prune")
```

宿主目录由 `git worktree remove` 一并删除；残留空目录可手工删 `.tmp/wt-<name>`。
**不要**清理 `.tmp/` 下别人的目录（`git worktree list` 先看归属）。

## 4. 验证

```bash
docker_exec(container="aya-dev", command="git -C /workspace/.tmp/wt-<name> rev-parse --show-toplevel")
# 预期：/workspace/.tmp/wt-<name>

docker_exec(container="aya-dev", command="cd /workspace/probe && git worktree list")
# 预期：多出一行 .../probe  <sha> [<branch>]

Test-Path D:\repos\rust\eBPF\.tmp\wt-<name>\AGENTS.md   # 宿主侧预期 True
```

## 5. 回滚

1. `git worktree remove --force /workspace/.tmp/wt-<name>`（未提交改动会丢，先 `cp -r` 到 `.tmp/<task>/backup/`）。
2. `git worktree prune`。
3. 分支按 `docs/PROCESS.md` 处理：功能分支合并后删；未合并且不再需要时 `git branch -D`，远端分支另走评审。

## 6. 为什么不在宿主编 worktree（实测证据）

宿主执行 `git worktree add --detach ..\.tmp\wt-hosttest origin/main` 后，新目录的 `.git` 内容为：

```
gitdir: D:/repos/rust/eBPF/probe/.git/worktrees/wt-hosttest
```

容器里 `/workspace/.tmp/wt-hosttest` 虽然文件可见，但 `.git` 指向的 `D:/...` 在 Linux 侧不存在，
`git -C /workspace/.tmp/wt-hosttest …` 报 `fatal: not a git repository`。反向同理：容器内创建的
worktree，其 `.git` 指向 `/workspace/probe/.git/worktrees/...`，宿主 git 解析不了这个 POSIX 绝对路径。

**结论：谁执行 git 命令，谁创建 worktree。** 本环境 git 只能在容器跑（宿主 https 推不通、无 cargo），
所以 worktree 在容器创建；宿主只当文件系统用。

## 7. 是否已执行

**已执行**（2026-12-11，by Lead agent）：`.tmp/wt-agent-env` 按 §3.1 创建，
`git worktree list` 可查；收尾记录见本次任务报告。
