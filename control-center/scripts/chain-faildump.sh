#!/usr/bin/env bash
# Dump the evidence needed to debug a failed E10 acceptance run.
#
# Called by chain-check.sh before it exits non-zero, and usable by hand after any
# failure. Unlike the other scripts this one is best effort on purpose: a probe
# that fails must never change the exit status of the caller, and it must not
# require jq/yq/py, so every collection step is a plain kubectl or psql command
# whose output is redirected to a file.
#
# Layout (relative to the repository root, git-ignored by out/):
#   out/ci/chain/<UTC timestamp>/
#     summary.txt            context, versions, what was collected
#     describe-pod.txt       kubectl describe pod probe-agent
#     pod.yaml               the Pod as stored in the API server
#     pods.txt               pods in cc-agents and cc-train0
#     events.txt             recent events in cc-agents
#     agent.log              agent container logs
#     load.log               load container logs (the traffic generator)
#     netns.log              initContainer logs (veth/bpffs failures end up here)
#     control.log            cc-control logs (registration / gRPC errors)
#     web.log                cc-web logs (the ingress tier)
#     web-previous.log       cc-web logs of the previous (restarted) container
#     mgmt.log               cc-mgmt logs
#     cc-train0-describe.txt cc-train0 pods describe + recent events
#     kube-api.txt           kubeconfig server value + k3d cluster list
#     agent-image.txt        probe-agent container imageIDs and states
#     agent-row.txt          control.agent rows bound to machine_id=probe-agent
#     windows.txt            the most recent control.report_window rows
#     counts.txt             report_window / report / report_sample counts
#     cursor-epoch.txt       reported_cursor and its epoch high bits per agent row
#     agent-epoch.json       the agent state directory's epoch.json (epoch, machine_id)
#     agent-spool.txt        state dir / spool / deadletter / quarantine listings
#     errors.txt             filtered error lines from the logs above
#
# The last line on stdout is the evidence directory, so the caller can do
#   dir=$(bash scripts/chain-faildump.sh 2>/dev/null | tail -n 1)
# Progress and diagnostics go to stderr.
#
# Usage: chain-faildump.sh [--out DIR] [--help]
#   --out DIR   write into DIR instead of out/ci/chain/<timestamp>
set -uo pipefail

# Same caveat as chain-check.sh: the probes below read container paths through
# `kubectl exec` (cat "$STATE_DIR/epoch.json"), and Git Bash rewrites such
# arguments into Windows paths when this script is run on its own.
export MSYS2_ARG_CONV_EXCL='*'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"
# lib.sh enables `set -e`; a dump must survive every failed probe.
set +e

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
AGENT_NS="${CC_AGENT_NS:-cc-agents}"
AGENT_POD="${CC_AGENT_POD:-probe-agent}"
CONTROL_NS=cc-train0
CONTROL_DEPLOY=cc-control
PG_NS=cc-train0
PG_STS="${CC_PG_STS:-cc-pg}"
PG_USER="${CC_PG_USER:-postgres}"
PG_DB="${CC_PG_DB:-control}"
# D6: the Pod pins this machine id; the control plane's agent_id is the client
# certificate CN (agent-m1), so the two must never be conflated in a query.
MACHINE_ID="${CC_AGENT_MACHINE_ID:-probe-agent}"
REPO_ROOT="$(cd "$ROOT/.." && pwd)"
EVIDENCE_BASE="${CHAIN_EVIDENCE_ROOT:-$REPO_ROOT/out/ci/chain}"

usage() {
    cat <<'EOF'
Usage: chain-faildump.sh [--out DIR] [--help]

Collect E10 failure evidence into out/ci/chain/<UTC timestamp>/ (or DIR).
Best effort: it never fails the caller, needs only kubectl + psql in the cluster,
and never touches the running stack. Prints the evidence directory on stdout.

  --out DIR   write into DIR instead of out/ci/chain/<timestamp>
  -h, --help  show this help
EOF
}

OUT_ARG=""
while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            usage
            exit 0
            ;;
        --out)
            [ $# -ge 2 ] || { printf 'chain-faildump: --out needs a directory\n' >&2; exit 2; }
            OUT_ARG=$2
            shift 2
            ;;
        *)
            printf 'chain-faildump: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

TS="$(date -u +%Y%m%dT%H%M%SZ)"
case "$OUT_ARG" in
    "") OUT_DIR="$EVIDENCE_BASE/$TS" ;;
    /*) OUT_DIR="$OUT_ARG" ;;
    *) OUT_DIR="$EVIDENCE_BASE/$OUT_ARG" ;;
esac

note() { printf '  %s\n' "$*" >&2; }

if ! mkdir -p "$OUT_DIR"; then
    printf 'chain-faildump: cannot create %s\n' "$OUT_DIR" >&2
    exit 0
fi
note "writing evidence to $OUT_DIR"

# write_to FILE CMD... -- run CMD, capture stdout+stderr into FILE, never fail.
write_to() {
    local file=$1
    shift
    { printf '$ %s\n\n' "$*"; "$@"; } >"$OUT_DIR/$file" 2>&1 || true
}

# write_shell FILE 'COMMAND STRING' -- same for shell pipelines that are easier to
# express as one string than as an argv.
write_shell() {
    local file=$1 cmd=$2
    { printf '$ %s\n\n' "$cmd"; bash -c "$cmd"; } >"$OUT_DIR/$file" 2>&1 || true
}

# psql_query SQL -- -tA one-liner through the in-cluster postgres; errors are text.
psql_query() {
    kubectl -n "$PG_NS" exec -i "statefulset/$PG_STS" -- \
        psql -U "$PG_USER" -d "$PG_DB" -tA -v ON_ERROR_STOP=1 -c "$1" 2>&1
}

# ------------------------------------------------------------------------------
# summary.txt: what was collected, and against which cluster/context.
# ------------------------------------------------------------------------------
{
    printf 'chain-faildump %s\n\n' "$TS"
    printf 'kubectl context: %s\n' "$(kubectl config current-context 2>&1)"
    # The kubeconfig server is the first thing to check when kubectl fails: a stale
    # host.docker.internal entry survives host network changes and is written only
    # once by Docker Desktop (see docs/runbooks/k3d-dev-env.md).
    printf 'kube API server: %s\n' "$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}' 2>&1)"
    printf 'clusters:\n'
    k3d cluster list 2>&1 || true
    printf '\nagent namespace=%s pod=%s\n' "$AGENT_NS" "$AGENT_POD"
    printf 'control namespace=%s deployment=%s\n' "$CONTROL_NS" "$CONTROL_DEPLOY"
    printf 'postgres namespace=%s statefulset=%s database=%s user=%s\n' \
        "$PG_NS" "$PG_STS" "$PG_DB" "$PG_USER"
    printf 'machine_id=%s\n' "$MACHINE_ID"
    printf 'tls dir=%s\n' "${CC_TLS_DIR:-$ROOT/.tmp/tls}"
    printf '\nfiles: kube-api.txt agent-image.txt describe-pod.txt pod.yaml pods.txt events.txt agent.log load.log'
    printf ' netns.log control.log web.log web-previous.log mgmt.log cc-train0-describe.txt'
    printf ' agent-row.txt windows.txt counts.txt cursor-epoch.txt agent-epoch.json agent-spool.txt errors.txt\n'
} >"$OUT_DIR/summary.txt" 2>&1 || true

note "describing pod/$AGENT_POD"
write_to describe-pod.txt kubectl -n "$AGENT_NS" describe pod "$AGENT_POD"
write_to pod.yaml kubectl -n "$AGENT_NS" get pod "$AGENT_POD" -o yaml
write_shell pods.txt "kubectl -n $AGENT_NS get pods -o wide; echo; kubectl -n $CONTROL_NS get pods -o wide; echo; kubectl get nodes"
write_shell events.txt "kubectl -n $AGENT_NS get events --sort-by=.lastTimestamp 2>&1 | tail -n 40"
# kube API identity: when kubectl fails, a stale kubeconfig server is the usual
# suspect, so record it next to the cluster list before collecting Pods/logs.
write_shell kube-api.txt "kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}'; echo; echo; k3d cluster list"
write_shell agent-image.txt "kubectl -n $AGENT_NS get pod $AGENT_POD -o jsonpath='{range .status.containerStatuses[*]}{.name}{\" ready=\"}{.ready}{\" imageID=\"}{.imageID}{\" state=\"}{.state}{\"\\n\"}{end}'"

note "collecting logs"
write_to agent.log kubectl -n "$AGENT_NS" logs "$AGENT_POD" -c agent --tail=400 --timestamps
write_to load.log kubectl -n "$AGENT_NS" logs "$AGENT_POD" -c load --tail=200 --timestamps
write_to netns.log kubectl -n "$AGENT_NS" logs "$AGENT_POD" -c netns --tail=200 --timestamps
write_to control.log kubectl -n "$CONTROL_NS" logs "deploy/$CONTROL_DEPLOY" --tail=400 --timestamps

# cc-train0 app tier: the k3d stack can fail before the agent even starts (e.g. a
# probe that never turns Ready), and rollout status only says "timed out".
note "collecting cc-train0 app evidence"
write_shell cc-train0-describe.txt "kubectl -n $CONTROL_NS describe pods; echo; kubectl -n $CONTROL_NS get events --sort-by=.lastTimestamp 2>&1 | tail -n 60"
write_to web.log kubectl -n "$CONTROL_NS" logs "deploy/cc-web" --tail=200 --timestamps
write_to web-previous.log kubectl -n "$CONTROL_NS" logs "deploy/cc-web" --previous --tail=200 --timestamps
write_to mgmt.log kubectl -n "$CONTROL_NS" logs "deploy/cc-mgmt" --tail=200 --timestamps

note "collecting database state"
# Resolve agent_id the same way chain-check.sh does: agent_id is the client
# certificate CN, machine_id is the fixed "probe-agent" (decision D6). Validate
# the value before splicing it into SQL -- a psql error string must not become
# a query literal.
AGENT_ID="$(psql_query "select agent_id from control.agent where machine_id = '$MACHINE_ID' order by coalesce(registered_at, created_at) desc nulls last limit 1" 2>/dev/null | head -n 1)"
[[ "$AGENT_ID" =~ ^[A-Za-z0-9._:@-]+$ ]] || AGENT_ID=""
printf 'resolved agent_id=%s (machine_id=%s)\n' "${AGENT_ID:-<unresolved>}" "$MACHINE_ID" \
    >"$OUT_DIR/counts.txt" 2>&1 || true

if [ -n "$AGENT_ID" ]; then
    {
        printf '\ncontrol.agent rows for machine_id=%s:\n' "$MACHINE_ID"
        psql_query "select agent_id, machine_id, status, registered_at, last_heartbeat, reported_cursor from control.agent where machine_id = '$MACHINE_ID'"
        printf '\ncontrol.agent (all rows, newest 10):\n'
        psql_query "select agent_id, machine_id, status, registered_at from control.agent order by registered_at desc nulls last limit 10"
    } >"$OUT_DIR/agent-row.txt" 2>&1 || true
    {
        printf 'counts for agent_id=%s\n\n' "$AGENT_ID"
        psql_query "select
  (select count(*) from control.report_window where agent_id = '$AGENT_ID') as report_window,
  (select count(*) from control.report where agent_id = '$AGENT_ID') as report,
  (select count(*) from control.report_sample where agent_id = '$AGENT_ID') as report_sample"
        printf '\nlatest control.report_window rows:\n'
        psql_query "select window_id, window_ms, complete, truncated, row_count, received_at from control.report_window where agent_id = '$AGENT_ID' order by window_id desc limit 10"
    } >>"$OUT_DIR/counts.txt" 2>&1 || true
    {
        printf 'control.report_window (agent_id=%s, newest 10):\n' "$AGENT_ID"
        psql_query "select window_id, window_ms, complete, truncated, row_count, window_start, received_at from control.report_window where agent_id = '$AGENT_ID' order by window_id desc limit 10"
    } >"$OUT_DIR/windows.txt" 2>&1 || true
else
    printf 'machine_id=%s is not bound to any control.agent row: the agent never registered\n' \
        "$MACHINE_ID" >>"$OUT_DIR/counts.txt" 2>&1 || true
    printf 'no agent row\n' >"$OUT_DIR/windows.txt" 2>&1 || true
fi

# The window_id high bits are the agent epoch (§5.6): when reports are rejected as
# report.window_too_old, the first question is which epoch the control plane
# recorded versus the one the agent's state directory currently holds. Both sides
# plus the spool backlog belong in the evidence, not in a follow-up kubectl call.
note "collecting epoch evidence"
STATE_DIR="${CC_AGENT_STATE_DIR:-/var/lib/probe-agent}"
cursor_query() {
    psql_query "select agent_id, machine_id, reported_cursor, reported_cursor >> 40 as cursor_epoch from control.agent order by reported_cursor desc nulls last limit 10"
}
write_to cursor-epoch.txt cursor_query
write_to agent-epoch.json kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c agent -- cat "$STATE_DIR/epoch.json"
write_shell agent-spool.txt "kubectl -n $AGENT_NS exec $AGENT_POD -c agent -- sh -c 'ls -la $STATE_DIR; echo; ls -la $STATE_DIR/spool; echo; ls -la $STATE_DIR/spool/deadletter; echo; ls -la $STATE_DIR/spool/quarantine'"

note "filtering error lines"
{
    for f in agent.log load.log netns.log control.log web.log web-previous.log mgmt.log; do
        [ -f "$OUT_DIR/$f" ] || continue
        printf '\n===== %s =====\n' "$f"
        grep -Ei 'error|panic|fail|denied|unavailable|refused|timeout|reject' "$OUT_DIR/$f" | tail -n 60 || true
    done
} >"$OUT_DIR/errors.txt" 2>&1 || true

note "done"
printf '%s\n' "$OUT_DIR"
exit 0
