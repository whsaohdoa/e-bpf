# 分支推送与 GitHub API 回退

## 当前状态

容器 `aya-dev` 已配置 GitHub SSH key，SSH 经 443 端口可用。推送优先使用 SSH，保留本地 commit sha。容器中的 SSH 配置将 `github.com` 映射到 `ssh.github.com:443` 并指定已注册的 key。

```bash
ssh -T git@github.com
git push -u git@github.com:whsaohdoa/e-bpf.git HEAD:refs/heads/<branch>
```

`ssh -T` 显示 GitHub 认证成功即可。直接连接 `git@ssh.github.com` 会绕过 `github.com` 的 SSH 配置，可能选错 key。

推送分支后，使用 GitHub CLI 创建 PR：

```bash
gh pr create --base main --head <branch> --title "docs: 更新推送手册" --body "更新当前 SSH 推送状态及 API 回退说明。"
```

## Git Data API 回退

仅在 SSH 推送不可用，或本地提交链与远端目标分支无法快进且需要重建分支时使用 `tools/gh-push-branch.sh`。该脚本依赖 GitHub CLI 已认证并具有仓库写权限。

```bash
tools/gh-push-branch.sh <new-branch> --base origin/main
```

脚本默认只创建不存在的远端分支。要更新已存在的分支，必须提供其当前完整远端 head sha，作为租约校验：

```bash
tools/gh-push-branch.sh <branch> --base origin/main --expect-head <current-remote-head-sha>
```

远端 head 与给定 sha 不一致时脚本会退出，不更新分支。不要盲目覆盖远端分支。

GitHub Git Data API 会将 commit 日期归一化到 UTC，因此 API 重建后的 commit sha 与本地不同。脚本逐项检查 blob sha、commit tree sha 和 parent 链。正常 SSH 推送不会重建提交，远端 commit sha 与本地一致。

## 回滚

若本次创建的分支内容有误，可删除该分支后重新推送：

```bash
gh api -X DELETE repos/whsaohdoa/e-bpf/git/refs/heads/<branch>
```

确认目标是本次创建的分支后再删除。API 操作失败时，未被 ref 引用的 Git 对象不影响其它分支。

## 状态

本手册描述当前 `aya-dev` SSH 推送方式及 Git Data API 回退方式。历史测试分支、旧提交 sha 和过往故障记录已移除。
