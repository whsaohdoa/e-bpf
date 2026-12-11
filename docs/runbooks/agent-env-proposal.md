# 环境提案：沙箱管道 / Docker TCP / CI 工具 / 分支保护

- 状态：**部分执行（2026-12-11）**：§2 由 dsh 会话策略变更（`danger-full-access`）自然解决，§3/§4 已落地并
  回填真实证据；§1 的 Node 部分已可用、Git Bash 路径待确认；§5 仍缺 `admin:public_key` 凭据，需用户执行。
  各项状态与验证输出见 §6。
- 适用对象：dsh agent 在 Windows 宿主上维护 `probe` 仓库时遇到的环境瓶颈
- 一句话结论：P0/P1 曾用「绕行」落地（容器内 worktree、GitHub API 推分支、镜像内置 actionlint）；
  本次把 actionlint 与 required check 固化进仓库设置（§3/§4），剩下的宿主级项（§1/§5）仍需授权。

## 1. 沙箱放开命名管道（Windows）

- 现状：agent 的 pwsh 沙箱里起 Git Bash 报 `couldn't create signal pipe, Win32 error 5`；
  Node 的 `child_process` 同样 EPERM（沙箱禁止命名管道）。
- 2026-12-11 复测（会话策略改为 `danger-full-access` 后）：Node `child_process` 已可执行
  （`node -e "…execSync('echo node-ok')"` → `node-ok`）；宿主 pwsh 里的
  `C:\Program Files\Git\bin\bash.exe` 不存在（Git Bash 安装位置待确认），bash 部分未验证。
- 痛点：宿主无法直接跑 `.sh` 脚本、无法用 node 工具链做脚本化校验，一切 bash 逻辑都要绕到容器。
- 提案：允许 dsh agent 进程创建/打开命名管道（`\\.\pipe\*`），或把 agent 放进与容器同一隔离子系统。
  最小范围授权优于整体放开。
- 验证：
  ```powershell
  & 'C:\Program Files\Git\bin\bash.exe' -lc 'echo ok'
  node -e "require('child_process').execSync('echo ok')"
  ```
  预期分别输出 `ok` 且 exitCode 0。
- 影响面/风险：命名管道是同机进程通信面，放开等于扩大同机攻击面；只对特定 agent 账号授权。
- 回滚：撤销策略即可，无持久状态。

## 2. Docker Desktop 暴露 TCP daemon 或修 named pipe ACL

- **已解决（2026-12-11，无需改宿主）**：dsh 会话策略从 `workspace-write` 改为 `danger-full-access` 后，
  宿主 pwsh 里的 `docker` CLI 不再被 Docker Desktop 管道 ACL 拒绝，agent 可直接跑 docker 命令，
  不必再一律走 `docker_*` 工具绕行。
- 实测（宿主 pwsh）：
  ```powershell
  docker version --format '{{.Client.Version}}'   # 29.7.2
  docker version --format '{{.Server.Version}}'   # 29.7.2（能连上 daemon）
  docker compose version --short                  # 5.3.1
  docker ps --format '{{.Names}}'                 # rc=0，列出 k3d-*/aya-dev
  curl.exe -s -m 2 -o NUL -w '%{http_code}' http://127.0.0.1:2375/_ping   # 000（未开 TCP）
  ```
- 结论：**不需要**执行原提案的 A（暴露 2375）或 B（改 pipe ACL）；2375 保持关闭
  （无 TLS 的 2375 等价本机 root）。若以后又回到受限沙箱，A/B 仍可作备选，优先 B。
- 回滚：无持久变更（会话策略由用户/宿主控制）。

## 3. CI 里跑 actionlint

- **已执行（2026-12-11）**：`.github/workflows/ci.yml` 新增独立 `actionlint` job
  （镜像固定 `rhysd/actionlint:1.7.12`），并把它并入 `gate` 的 `needs`、`env` 与 summary 循环。
- 为什么不是原提案的「加在 `fast` job」：`fast` 只在 `changes` 判定 `rust=true` 时跑，只改
  `.github/workflows/*` 的 PR 会漏检；独立 job 不设 `if:`，任何 push/PR 都跑，再由 `gate` 汇总成单一状态。
- 验证（本机真实输出）：
  ```bash
  docker run --rm -v "$PWD":/repo -w /repo rhysd/actionlint:latest -color
  # exitCode 0，无输出（5 个 workflow：agent-image / chain / ci / control-center / image）
  # 负向测试：临时 bad.yml 写入 ${{ nonexistent.ctx }} → exitCode 1：
  #   bad/bad.yml:7:23: undefined variable "nonexistent" ... [expression]
  ```
- 首次 CI 运行未跟踪（按用户要求不盯流水线）；预期 `actionlint` 与 `gate` 为 green。
- 回滚：删除该 job，并从 `gate` 的 `needs`/`env`/循环里去掉 `actionlint`。

## 4. 分支保护 required checks 与 push 触发范围

- **已执行（2026-12-11）**：`gh api --method PUT repos/whsaohdoa/e-bpf/branches/main/protection`
  设置 `required_status_checks.contexts=["gate"]`（`strict=false`），保留 `enforce_admins.enabled=true`、
  `required_approving_review_count=0`、`allow_force_pushes/allow_deletions=false`。
- 变更前/后 JSON 备份在工作区（不进仓库）：`.tmp/protection-before.json`、`.tmp/protection-after.json`。
- `push` 触发范围本来就是 `branches: [main]`（`ci.yml:22-23`），PR 走 `pull_request`，无需改动。
- 验证：
  ```bash
  gh api repos/whsaohdoa/e-bpf/branches/main/protection --jq '.required_status_checks.contexts'
  # ["gate"]
  ```
- 影响：此后合并 main 需要 `gate` green（含 actionlint）。配错会阻塞合并；
  回滚=按备份 JSON 重新 PUT，或去掉 `required_status_checks` 字段。

## 5. SSH key 授权（P0-1，已执行 2026-12-11）

- 结论：`~/.ssh/id_ed25519_dsh`（comment `dsh-agent-env-p0-1`，指纹
  `SHA256:nbTSNO2pyWnVVjuGuiuDbIIEcbjrKryQS5roUA9AhVM`）已注册到账号 whsaohdoa，SSH over 443 已打通。
  `~/.ssh/config` 已有 `Host github.com → HostName ssh.github.com, Port 443, User git,
  IdentityFile ~/.ssh/id_ed25519_dsh`。
- 验收输出（宿主，2026-12-11）：
  ```bash
  ssh -T git@github.com      # exit 1，但内容是成功
  # Hi whsaohdoa! You've successfully authenticated, but GitHub does not provide shell access.

  # 临时空分支推一次再删（本地上游 sha 与远端一致：git push 不改写提交）
  git init t && cd t && git commit --allow-empty -m 'test: ssh channel'
  git push git@github.com:whsaohdoa/e-bpf.git HEAD:refs/heads/tmp/ssh-443-verify
  # local sha: 51aedf0d7cc009c72a003a40c47de88faa0eee4a
  # remote sha: 51aedf0d7cc009c72a003a40c47de88faa0eee4a   → match
  git push git@github.com:whsaohdoa/e-bpf.git --delete tmp/ssh-443-verify   # 已清理
  ```
- 坑：**不要**直接 `ssh -T git@ssh.github.com`——主机名不匹配 `Host github.com`，config 不生效，
  会退回默认 `id_ed25519` 并 `Permission denied (publickey)`。用 `git@github.com`，或显式 `ssh -i`。
- 余项：gh token 仍缺 `admin:public_key`，agent 不能自助注册/删除 key（需要用户 `gh auth refresh`）。
- 回滚：用户执行 `gh ssh-key delete <id>`。

## 6. 是否已执行

| 项 | 状态 | 证据 |
|---|---|---|
| 1 沙箱放开命名管道 | 部分（Node 可用；Git Bash 路径待确认） | §1 的 2026-12-11 复测输出 |
| 2 Docker daemon 可达 | **已解决（策略变更，无宿主改动）** | §2 的 `docker version` / `compose version` / `docker ps` |
| 3 CI actionlint | **已执行** | `ci.yml` 的 `actionlint` job + `gate`；本地正向 exit 0、负向 exit 1 |
| 4 required checks=gate、push 只 main | **已执行** | `contexts=["gate"]`；`ci.yml:22-23` 原本只 `main` |
| 5 SSH key 授权 | **已执行**（key 已注册，SSH 443 可用） | §5 的 `ssh -T` 与临时分支 sha 对照 |

未执行项：只剩 §1 的 Git Bash 路径确认（宿主没有 `C:\Program Files\Git\bin\bash.exe`）与 §5 的 token 权限补齐
（`admin:public_key`，仅在需要 agent 自助管理 key 时）。§2/§3/§4/§5 的证据已回填并随本分支提交。
