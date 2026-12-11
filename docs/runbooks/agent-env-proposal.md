# 环境提案：沙箱管道 / Docker TCP / CI 工具 / 分支保护

- 状态：**未执行**（本文件只给方案与验收命令；每一项都需要宿主管理员或用户授权，agent 不能自行完成）
- 适用对象：dsh agent 在 Windows 宿主上维护 `probe` 仓库时遇到的四类环境瓶颈
- 一句话结论：本次 P0/P1 已用「绕行」落地（容器内 worktree、GitHub API 推分支、镜像内置 actionlint）；
  若愿意改宿主或仓库设置，下列各项能去掉绕行成本。**未获授权前不要执行本文件里的任何变更命令。**

## 1. 沙箱放开命名管道（Windows）

- 现状：agent 的 pwsh 沙箱里起 Git Bash 报 `couldn't create signal pipe, Win32 error 5`；
  Node 的 `child_process` 同样 EPERM（沙箱禁止命名管道）。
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

- 现状：宿主 pwsh 里 `docker` CLI 被 Docker Desktop 管道 ACL 拒绝（`docker ps` 失败）；
  agent 只能走 dsh 的 `docker_*` 工具，脚本里不能直接 `docker compose build`。
- 提案（二选一，优先 B）：
  - A. Docker Desktop → Settings → General → 勾选 `Expose daemon on tcp://localhost:2375 without TLS`。
  - B. 修正 `//./pipe/docker_engine` 的 ACL，让 agent 账号可读写（更安全）。
- 验证：
  ```powershell
  curl.exe -s http://127.0.0.1:2375/_ping          # 方案 A，预期 OK
  docker --host tcp://127.0.0.1:2375 ps --format '{{.Names}}'
  ```
- 影响面/风险：**A 无 TLS 的 2375 等价本机 root**；必须只绑 `127.0.0.1` 并用防火墙禁止外部访问，
  更推荐 B。仅在开发机使用。
- 回滚：关闭开关 / 还原 ACL。

## 3. CI 里跑 actionlint

- 现状：仓库 5 个 workflow（`agent-image.yml` / `ci.yml` / `control-center.yml` / `e10.yml` / `image.yml`）
  没有 actionlint 门禁；表达式错误要等 CI 跑完才暴露。agent 侧本次已把 actionlint 内置进 aya-dev 镜像
  （见 `CONTRIBUTING.md` §1），但 CI 仍不跑。
- 提案：在 `.github/workflows/ci.yml` 的 `fast` job 加一步 actionlint（用官方镜像 `rhysd/actionlint`
  或 `docker run --rm -v $PWD:/repo -w /repo rhysd/actionlint:latest -color`）。
- 验证：
  ```bash
  # 故意引入 ${{ nonexistent }} 上下文，actionlint 应非 0
  docker run --rm -v "$PWD":/repo -w /repo rhysd/actionlint:latest -color .github/workflows/*.yml
  ```
- 影响面：新增 job 会改变 PR 检查列表；**先只加 step 不加 required check**，稳定后再按 §4 收紧。
- 回滚：删除该 step。

## 4. 分支保护 required checks 与 push 触发范围

- 现状：`CONTRIBUTING.md:131-135` 声明「`gate` 恒执行，只看它一个检查」；实际 ruleset 是否配置未知
  （见 `docs/runbooks/repo-hardening.md`，该手册状态仍是「未执行」）。
- 提案：required checks 只设 `gate`；`push` 触发只保留 `main`（PR 走 `pull_request`），避免功能分支双跑。
- 验证（只读）：
  ```bash
  gh api repos/whsaohdoa/e-bpf/branches/main/protection --jq '.required_status_checks.contexts' 2>&1
  ```
- 影响面/风险：配错会阻塞所有合并；必须由用户在评审后操作，agent 不自行改。
- 回滚：删除 ruleset（不可逆处先记录现状 JSON 到 `.tmp/`）。

## 5. SSH key 授权（P0-1 遗留，需用户执行）

- 现状：宿主 gh OAuth token 只有 `gist, read:org, repo, workflow`，缺 `admin:public_key`，
  agent 无法注册公钥 → SSH over 443 通道建立不了（不是网络问题，`ssh.github.com:443` TCP 可达）。
- 用户命令（按顺序，在宿主终端）：
  ```bash
  gh auth refresh -h github.com -s admin:public_key
  gh ssh-key add ~/.ssh/id_ed25519_dsh.pub --title 'dsh-agent-env-p0-1'   # 或 gh api -X POST user/keys -f title=... -f key=...
  # 在 ~/.ssh/config 追加：
  # Host github.com
  #   HostName ssh.github.com
  #   Port 443
  #   User git
  #   IdentityFile ~/.ssh/id_ed25519_dsh
  #   IdentitiesOnly yes
  ssh -T git@github.com        # 预期 Hi <user>! You've successfully authenticated...
  ```
- 验证：临时空分支 `git push -u origin <tmp>` 成功，记录本地/远端 sha（commit 内容相同；远端 sha 可能因
  日期归一化不同，见 `docs/runbooks/agent-push-api.md`），随后删临时分支。
- 影响面：新增一把可写公钥；私钥留在用户机器、不进仓库。
- 回滚：`gh ssh-key delete <id>`。

## 6. 是否已执行

**未执行。** 以上 5 项均需宿主管理员/用户授权或交互式登录；agent 只提交了本提案与验收命令。
授权后建议按 1 → 2 → 3 → 4 → 5 的顺序逐项执行并回填本节。
