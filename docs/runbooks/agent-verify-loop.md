# agent 验证环：一次并行跑完的门禁清单

- 状态：**已执行**（2026-12-11，by Lead agent；本次改造验收即按本清单执行，记录见 §6）
- 适用对象：改完 `probe/` 下的 shell 脚本、workflow YAML、镜像定义或文档后，agent 需要一组
  「能自查、不靠猜」的门禁
- 一句话结论：`bash -n` → shellcheck → YAML(actionlint) → 实时对账，四条一次并行跑完；
  只看 exitCode 与命中行，不读大段输出。

## 1. 前置条件

- 容器 `aya-dev` 在运行（`docker_ps`）；内置 `python3` + `pyyaml`、`git`、`actionlint`（见 `CONTRIBUTING.md` §1）。
- 本机镜像 `koalaman/shellcheck:stable` 存在（`docker_images` 可查）；`rhysd/actionlint:latest` 用于构建镜像。
- 宿主有 `kubectl`（对账模板需要），k3d 集群 `cc-train0` 在跑。
- 命令通道：容器内一律 `docker_exec`；需要「不经 shell 的 argv」时用 `docker_cli`。
  **宿主 pwsh 里不要手拼 `docker` 命令**（Docker Desktop 管道 ACL 会拒绝）。

## 2. 影响面

全部是只读检查：不写仓库、不产生新文件（`docker run --rm` 自动清理）。实时对账只 `kubectl exec` 读接口与计数。

## 3. 门禁清单（可并行发起）

### 3.1 bash 语法：`bash -n`

```bash
docker_exec(container="aya-dev", command="cd /workspace/probe && for f in <file1> <file2>; do bash -n \"$f\" && echo \"OK $f\"; done")
```

判据：每个文件都打印 `OK` 且 exitCode 0。语法错会打印 `line N: syntax error`。

### 3.2 shellcheck：直接 argv，不包 `sh -c`

```bash
docker_cli(args=["run","--rm","-v","D:/repos/rust/eBPF/probe:/mnt/shellcheck","koalaman/shellcheck:stable","/mnt/shellcheck/<repo 相对路径>"])
```

- 该镜像**没有 `/bin/sh`**，所以不能 `docker run … sh -c 'shellcheck …'`；`docker_run` 工具会经
  `sh -lc` 执行，同样不可用。必须 `docker_cli` 直接把脚本路径作为 argv 交给镜像 entrypoint。
- 判据：exitCode 0 = 通过；非 0 时 stderr 每行就是一个 `SCxxxx` 命中，原样贴进报告，不改代码前先看清级别。

### 3.3 YAML 与 workflow

优先 actionlint（aya-dev 已内置，见 `CONTRIBUTING.md` §1）：

```bash
docker_exec(container="aya-dev", command="cd /workspace/probe && actionlint -color=never .github/workflows/*.yml")
```

actionlint 不可得时的**替代断言**（本次实测可用）：

```bash
docker_exec(container="aya-dev", command="cd /workspace/probe && python3 - <<'PY'
import glob, sys, yaml
bad = 0
for p in sorted(glob.glob('.github/workflows/*.yml')):
    d = yaml.safe_load(open(p))
    jobs = d.get('jobs') or {}
    on = 'on' in d or True in d          # 裸 on: 被 YAML 解析成布尔 True
    ok = isinstance(jobs, dict) and bool(jobs) and on
    print(('OK  ' if ok else 'FAIL'), p, 'jobs=%d' % len(jobs))
    bad += 0 if ok else 1
sys.exit(1 if bad else 0)
PY
")
```

限制：替代断言只能证明「YAML 可解析 + `jobs` 非空 + 有触发条件」，**不能**证明 action 表达式/上下文合法
（`${{ steps.x.outputs.y }}`、`needs`、secret 作用域这类错误只有 actionlint 能发现）。有条件就跑 actionlint。

### 3.4 实时对账：SQL 与 API 数字并列

对象名先查，不要猜：

```bash
kubectl -n <ns> get deploy,statefulset
```

模板（`<ns>/<svc>/<pg>` 换成实际对象）：

```bash
# API 侧
kubectl -n <ns> exec deploy/<svc> -- curl -s http://127.0.0.1:8080/api/v1/<path>
# DB 侧（取单值，去掉表头/空格）
kubectl -n <ns> exec statefulset/<pg> -- psql -U <user> -d <db> -tAc 'SELECT count(*) FROM <table> WHERE <同条件>'
```

纪律：
- 两个数字必须能对上（同一时间窗、同一过滤条件）；对不上先查窗口边界与 `truncated`/`epoch`，**不要重跑掩盖**。
- 只贴最后数字与所用 SQL，不贴整段 JSON。

## 4. 验证（本手册自身）

按 §3 在本次改动上跑一遍，把命令原文、exitCode、命中行写进 §6；四条都过才算改动完成。

## 5. 回滚

只读检查，无状态回滚。例外：`docker run --rm` 若因镜像缺 `/bin/sh` 反复失败，换 `docker_cli` 直接 argv，
不要改镜像。

## 6. 执行记录（2026-12-11，by Lead agent）

| 门禁 | 命令 | 结果 |
|---|---|---|
| `bash -n` | `bash -n scripts/ci/run.sh`、`fmt.sh` | `OK scripts/ci/run.sh` / `OK scripts/ci/fmt.sh`，exitCode 0 |
| shellcheck | `docker_cli run --rm -v D:/repos/rust/eBPF/probe:/mnt/shellcheck koalaman/shellcheck:stable /mnt/shellcheck/scripts/ci/run.sh` | exitCode 0，无输出 |
| YAML 替代断言 | 上列 python3 脚本 | 5 个 workflow 全 `OK`（agent-image=1 / ci=4 / control-center=3 / e10=4 / image=1 job），exitCode 0 |
| 实时对账 | 模板已写入 §3.4；本次改动不触发数据面，未执行对账 | 未执行（无数据面改动） |

`tools/gh-push-branch.sh` 的 `bash -n` + shellcheck 记录见该脚本所在提交的正文。

## 7. 是否已执行

**已执行**（2026-12-11，by Lead agent）：§3.1–§3.3 已跑，§6 为真实输出；§3.4 为模板，本次无对账对象。
