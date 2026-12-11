#!/usr/bin/env bash
# gh-push-branch.sh — 在 git push / SSH 均不可用时，用 GitHub Git Data API
# 把本地提交链 <base>..HEAD 重建为一个远端分支：默认只创建新分支（绝不 force / update-ref）；
# 显式传 --expect-head <sha> 时允许以 lease 语义更新既有分支（先校验远端 head 仍是该 sha，
# 相等才 force 更新；远端已前进则失败退出，绝不盲 force）。
#
# 依赖：bash 4+、git、gh（已登录，或环境变量 GH_TOKEN / GITHUB_TOKEN 提供 repo 权限）。
#
# 用法：
#   tools/gh-push-branch.sh <new-branch> [--base <ref>] [--expect-head <sha>]
#
# 等价性说明：GitHub 会把 author/committer 日期归一化到 UTC，远端 commit sha 与
# 本地必然不同；脚本逐 blob 对比 blob sha、逐 commit 对比 tree sha，不一致立即失败。
set -euo pipefail

log() { printf '[gh-push] %s\n' "$*" >&2; }
die() { printf '[gh-push] ERROR: %s\n' "$*" >&2; exit 1; }

usage() {
  cat >&2 <<'EOF'
用法: gh-push-branch.sh <new-branch> [--base <ref>] [--expect-head <sha>]
  <new-branch>  必填。远端分支短名（如 test/gh-push-<epoch>）；已存在则失败退出
  --base <ref>  可选。基线 ref，默认 origin/main；其 commit 必须已在远端
  --expect-head <sha>  可选。允许更新已存在的分支：先校验远端 head == <sha>（lease），
                       相等才 force 更新；远端已前进则失败退出，绝不盲 force
环境变量:
  BASE_REF     同 --base
  REPO/GH_REPO owner/repo 覆盖（默认从 git remote get-url origin 推导）
  GH_TOKEN/GITHUB_TOKEN  传给 gh 的凭据（脚本不读取/不打印 token）
EOF
}

BRANCH=""
BASE_REF="${BASE_REF:-origin/main}"
EXPECT_HEAD="${EXPECT_HEAD:-}"
while [ $# -gt 0 ]; do
  case "$1" in
    --base) [ $# -ge 2 ] || die "--base 需要参数"; BASE_REF="$2"; shift 2 ;;
    --base=*) BASE_REF="${1#*=}"; shift ;;
    --expect-head) [ $# -ge 2 ] || die "--expect-head 需要参数"; EXPECT_HEAD="$2"; shift 2 ;;
    --expect-head=*) EXPECT_HEAD="${1#*=}"; shift ;;
    -h|--help) usage; exit 0 ;;
    --) shift; break ;;
    -*) die "未知参数：$1" ;;
    *) [ -z "$BRANCH" ] || die "多余参数：$1"; BRANCH="$1"; shift ;;
  esac
done
[ -n "$BRANCH" ] || { usage; exit 2; }
# 分支名白名单：字母/数字/._/-；再显式拒绝 ..、首尾斜杠（空白、~、^、:、?、*、[、\ 不在白名单内）。
if ! [[ "$BRANCH" =~ ^[A-Za-z0-9._/-]+$ ]] || [[ "$BRANCH" == *..* ]] \
  || [[ "$BRANCH" == /* ]] || [[ "$BRANCH" == */ ]]; then
  die "非法分支名：$BRANCH"
fi
if [ -n "$EXPECT_HEAD" ] && ! [[ "$EXPECT_HEAD" =~ ^[0-9a-f]{40}$ ]]; then
  die "--expect-head 需要完整 40 位小写 sha：$EXPECT_HEAD"
fi

command -v gh >/dev/null 2>&1 || die "找不到 gh（需要 GitHub CLI）"
command -v git >/dev/null 2>&1 || die "找不到 git"
git rev-parse --is-inside-work-tree >/dev/null 2>&1 || die "当前目录不在 git 工作树内"
cd "$(git rev-parse --show-toplevel)"

# ---- owner/repo 推导 -------------------------------------------------------
if [ -n "${REPO:-}" ]; then
  SLUG="$REPO"
elif [ -n "${GH_REPO:-}" ]; then
  SLUG="$GH_REPO"
else
  url="$(git remote get-url origin 2>/dev/null)" || die "没有 origin remote"
  case "$url" in
    git@github.com:*)        SLUG="${url#git@github.com:}" ;;
    ssh://git@github.com/*)  SLUG="${url#ssh://git@github.com/}" ;;
    https://github.com/*)    SLUG="${url#https://github.com/}" ;;
    http://github.com/*)     SLUG="${url#http://github.com/}" ;;
    *) die "无法从 origin URL 推导 owner/repo：$url（可用 REPO=owner/repo 覆盖）" ;;
  esac
  SLUG="${SLUG%.git}"
fi
case "$SLUG" in
  */*) : ;;
  *) die "owner/repo 非法：$SLUG" ;;
esac
OWNER="${SLUG%%/*}"
REPO_NAME="${SLUG#*/}"
[ -n "$OWNER" ] && [ -n "$REPO_NAME" ] || die "owner/repo 非法：$SLUG"
API="repos/$OWNER/$REPO_NAME"

# ---- 本地提交链 ------------------------------------------------------------
BASE_SHA="$(git rev-parse --verify -q "${BASE_REF}^{commit}")" || die "基线 ref 不存在：$BASE_REF"
BASE_TREE="$(git rev-parse "${BASE_SHA}^{tree}")"
git merge-base --is-ancestor "$BASE_SHA" HEAD || die "基线不是 HEAD 的祖先：$BASE_REF ($BASE_SHA)"
mapfile -t COMMITS < <(git rev-list --reverse "$BASE_SHA..HEAD")
[ "${#COMMITS[@]}" -gt 0 ] || die "base..HEAD 没有提交"
HEAD_SHA="$(git rev-parse HEAD)"
git diff --quiet || log "注意：工作树有未提交改动；本脚本只重建 base..HEAD 的已提交内容"
log "owner/repo=$OWNER/$REPO_NAME branch=$BRANCH"
log "base=$BASE_REF sha=$BASE_SHA tree=$BASE_TREE commits=${#COMMITS[@]} head=$HEAD_SHA"

# ---- 前置：远端分支状态（默认只创建；--expect-head 允许 lease 更新） ----------
UPDATE=0
if err="$(gh api "$API/git/ref/heads/$BRANCH" 2>&1 >/dev/null)"; then
  if [ -z "$EXPECT_HEAD" ]; then
    die "远端分支 refs/heads/$BRANCH 已存在；拒绝覆盖（本脚本默认只创建新分支；要重建既有分支请显式传 --expect-head <精确的远端 head sha>）"
  fi
  current="$(gh api "$API/git/ref/heads/$BRANCH" --jq .object.sha)"
  if [ "$current" != "$EXPECT_HEAD" ]; then
    die "远端分支已前进：$current != 期望 $EXPECT_HEAD；拒绝盲 force（确认没被别人改过再决定）"
  fi
  UPDATE=1
  log "lease 校验通过：远端 $BRANCH 仍停在 $EXPECT_HEAD，将 force 更新为新提交链"
else
  case "$err" in
    *404*) : ;;
    *) die "检查远端分支失败（非 404）：$err" ;;
  esac
  [ -z "$EXPECT_HEAD" ] || die "远端分支不存在，与 --expect-head 矛盾：refs/heads/$BRANCH"
fi

# ---- 前置：基线 commit 必须已在远端（否则其 tree 在远端不可用） --------------
remote_base_sha="$(gh api "$API/git/commits/$BASE_SHA" --jq .sha 2>/dev/null)" \
  || die "基线 commit 不在远端或查询失败：$BASE_SHA（先确保基线 ref 已推送）"
[ "$remote_base_sha" = "$BASE_SHA" ] || die "基线远端 sha 不一致：$remote_base_sha != $BASE_SHA"
log "基线远端已存在：$BASE_SHA"

# ---- helpers ---------------------------------------------------------------
json_str() { # $1 -> JSON string literal
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  s="${s//$'\n'/\\n}"
  s="${s//$'\r'/\\r}"
  s="${s//$'\t'/\\t}"
  printf '"%s"' "$s"
}

upload_blob() { # $1=local blob sha  $2=path  -> echoes remote sha
  local sha="$1" path="$2" rehash b64 rsha
  rehash="$(git cat-file blob "$sha" | git hash-object --stdin)"
  [ "$rehash" = "$sha" ] || die "本地 blob 哈希自校验失败：$path local=$sha rehash=$rehash"
  b64="$(git cat-file blob "$sha" | base64 -w0)"
  rsha="$(printf '{"content":"%s","encoding":"base64"}' "$b64" \
    | gh api --method POST "$API/git/blobs" --input - --jq .sha)"
  [ "$rsha" = "$sha" ] || die "远端 blob sha 不一致：$path local=$sha remote=$rsha"
  log "blob OK path=$path local=$sha remote=$rsha"
  printf '%s\n' "$rsha"
}

build_tree() { # $1=commit $2=parent $3=base_tree -> echoes remote tree sha
  local commit="$1" parent="$2" base_tree="$3"
  local -a toks=()
  mapfile -d '' -t toks < <(git diff-tree -r -z --raw --no-commit-id --no-renames "$parent" "$commit")
  local n=${#toks[@]} i=0 oldmode newmode newsha status path blob entry
  local entries="" count=0
  while [ "$i" -lt "$n" ]; do
    local meta="${toks[$i]}"
    path="${toks[$((i+1))]}"
    read -r oldmode newmode _ newsha status _ <<<"${meta#:}"
    i=$((i + 2))
    case "$status" in
      D)
        [ "$oldmode" = "160000" ] && die "不支持子模块条目（删除）：$path"
        entry="{\"path\":$(json_str "$path"),\"mode\":\"$oldmode\",\"type\":\"blob\",\"sha\":null}"
        log "tree entry DELETE path=$path mode=$oldmode"
        ;;
      A|M|T)
        [ "$newmode" = "160000" ] && die "不支持子模块条目：$path"
        blob="$(upload_blob "$newsha" "$path")" || die "上传 blob 失败（网络/API）：path=$path sha=$newsha"
        [ -n "$blob" ] || die "上传 blob 返回空 sha：path=$path sha=$newsha"
        entry="{\"path\":$(json_str "$path"),\"mode\":\"$newmode\",\"type\":\"blob\",\"sha\":\"$blob\"}"
        ;;
      *) die "不支持的 diff 状态 '$status'：$path" ;;
    esac
    if [ -z "$entries" ]; then entries="$entry"; else entries="$entries,$entry"; fi
    count=$((count + 1))
  done
  local body rtree ltree
  if [ "$count" -eq 0 ]; then
    # 空提交（tree 与父提交相同）：GitHub 不接受带 base_tree 的空 tree 数组（HTTP 422），
    # 直接复用父提交的远端 tree；本地 tree 必须等于它。
    ltree="$(git rev-parse "${commit}^{tree}")"
    [ "$ltree" = "$base_tree" ] || die "空 diff 但 tree 与父 tree 不同：$commit local=$ltree base=$base_tree"
    log "tree EMPTY commit=$commit entries=0 reuse_base_tree=$base_tree"
    printf '%s\n' "$base_tree"
    return 0
  fi
  body="{\"base_tree\":\"$base_tree\",\"tree\":[$entries]}"
  rtree="$(printf '%s' "$body" | gh api --method POST "$API/git/trees" --input - --jq .sha)"
  ltree="$(git rev-parse "${commit}^{tree}")"
  if [ "$rtree" != "$ltree" ]; then
    log "tree MISMATCH commit=$commit entries=$count local=$ltree remote=$rtree"
    die "tree sha 不一致（commit $commit）；已中止，远端未创建分支"
  fi
  log "tree OK commit=$commit entries=$count local=$ltree remote=$rtree"
  printf '%s\n' "$rtree"
}

create_commit() { # $1=commit $2=remote_tree $3=remote_parent -> echoes remote commit sha
  local commit="$1" tree="$2" parent="$3"
  local msg an ae ad cn ce cd body rsha
  msg="$(git show -s --format=%B "$commit")"
  IFS=$'\x1f' read -r an ae ad cn ce cd \
    <<<"$(git show -s --format='%an%x1f%ae%x1f%aI%x1f%cn%x1f%ce%x1f%cI' "$commit")"
  body="{\"message\":$(json_str "$msg"),\"tree\":\"$tree\",\"parents\":[\"$parent\"],\
\"author\":{\"name\":$(json_str "$an"),\"email\":$(json_str "$ae"),\"date\":$(json_str "$ad")},\
\"committer\":{\"name\":$(json_str "$cn"),\"email\":$(json_str "$ce"),\"date\":$(json_str "$cd")}}"
  rsha="$(printf '%s' "$body" | gh api --method POST "$API/git/commits" --input - --jq .sha)"
  [ -n "$rsha" ] || die "创建远端 commit 失败：$commit"
  log "commit local=$commit remote=$rsha tree=$tree parent=$parent"
  printf '%s\n' "$rsha"
}

# ---- 主流程：逐提交重建 tree + commit ----------------------------------------
declare -A REMOTE_OF
REMOTE_OF["$BASE_SHA"]="$BASE_SHA"
prev_local="$BASE_SHA"
prev_tree="$BASE_TREE"
idx=0
for c in "${COMMITS[@]}"; do
  idx=$((idx + 1))
  parent="$(git rev-parse "${c}^")"
  [ "$parent" = "$prev_local" ] || die "提交链非线性（merge/乱序）：$c 的父 $parent != 上一提交 $prev_local"
  log "=== [$idx/${#COMMITS[@]}] commit=$c parent=$parent"
  tree="$(build_tree "$c" "$parent" "$prev_tree")" || die "构建远端 tree 失败：commit=$c（原因见上一行 ERROR）"
  [ -n "$tree" ] || die "构建远端 tree 返回空 sha：commit=$c"
  remote_parent="${REMOTE_OF[$parent]}"
  [ -n "$remote_parent" ] || die "缺少父提交的远端 sha 映射：$parent"
  rcommit="$(create_commit "$c" "$tree" "$remote_parent")"
  REMOTE_OF["$c"]="$rcommit"
  prev_local="$c"
  prev_tree="$tree"
done

# ---- 写 ref：默认只创建；--expect-head 时按 lease 更新（绝不盲 force） -------
HEAD_REMOTE="${REMOTE_OF[$HEAD_SHA]}"
[ -n "$HEAD_REMOTE" ] || die "HEAD 不在 base..HEAD 链中：$HEAD_SHA"
if [ "$UPDATE" -eq 1 ]; then
  current="$(gh api "$API/git/ref/heads/$BRANCH" --jq .object.sha)"
  [ "$current" = "$EXPECT_HEAD" ] || die "更新前远端已变化：$current != $EXPECT_HEAD；放弃"
  printf '{"sha":"%s","force":true}' "$HEAD_REMOTE" \
    | gh api --method PATCH "$API/git/refs/heads/$BRANCH" --input - >/dev/null
  created="$(gh api "$API/git/ref/heads/$BRANCH" --jq .object.sha)"
  [ "$created" = "$HEAD_REMOTE" ] || die "更新后远端 ref 校验失败：$created != $HEAD_REMOTE"
  echo "远端分支已更新（lease 校验：旧 head $EXPECT_HEAD 未变；force=true 但非盲目）："
else
  if gh api "$API/git/ref/heads/$BRANCH" >/dev/null 2>&1; then
    die "远端分支 refs/heads/$BRANCH 已存在（竞态检查）；拒绝覆盖"
  fi
  printf '{"ref":"refs/heads/%s","sha":"%s"}' "$BRANCH" "$HEAD_REMOTE" \
    | gh api --method POST "$API/git/refs" --input - >/dev/null
  created="$(gh api "$API/git/ref/heads/$BRANCH" --jq .object.sha)"
  [ "$created" = "$HEAD_REMOTE" ] || die "创建后远端 ref 校验失败：$created != $HEAD_REMOTE"
  echo "远端分支已创建（未 force、未 update-ref）："
fi
echo "  branch : $BRANCH"
echo "  remote : $HEAD_REMOTE"
echo "  local  : $HEAD_SHA"
echo "  等价性 : tree/blob sha 已逐项相等；commit sha 因 GitHub 日期归一化到 UTC 而不同"
echo "  url    : https://github.com/$OWNER/$REPO_NAME/tree/$BRANCH"
echo "提交映射（local -> remote）："
for c in "${COMMITS[@]}"; do
  echo "  $c -> ${REMOTE_OF[$c]}"
done
