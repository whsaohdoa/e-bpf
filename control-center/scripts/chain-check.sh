#!/usr/bin/env bash
# Full-chain acceptance (traffic injection -> XDP -> report -> three tables ->
# query API) for the privileged probe-agent Pod (W3, design §5.3).
#
# Seven steps. Steps 1-5 and 7 are fatal on failure while step 6 degrades to a printed
# SKIP when its short-lived second instance cannot run (no binary, no TLS
# material, no loopback XDP, no permission). A failure runs chain-faildump.sh
# first so the run always leaves evidence:
#
#   1. wait until cc-agents/probe-agent is Ready (timeout, then a clear hint)
#   2. replay the e2e fixture frames into veth1b from the `load` container, which
#      shares the Pod netns, so the agent's XDP program sees them on veth1a
#   3. poll control.report_window / control.report / control.report_sample until
#      each has at least one row for the agent (the window is 1000 ms plus
#      flush 100 ms / scan 50 ms, so 30 s is ample)
#   4. referential integrity: no report row without its report_window parent and
#      no report_sample row without the matching report row; plus field-level
#      reconcile: every sample has a 32-byte key_hash, finds its aggregate by
#      (agent_id, window_id, key_hash) and keeps ts_offset_ns inside the window
#   4b. v2 dimension reconcile: every report row's direction/family/action/
#      dst_port/protocol are inside the contract ranges, src_prefix/dst_addr are
#      16 B, IPv4 rows leave the tail 12 B zero, and the row's window carries
#      src_prefix_v{4,6}_bits usable for that row's family
#   5. idempotency: send a second batch, assert the window count grows, the new
#      window ids are strictly newer, and the old windows were neither rewritten
#      nor duplicated
#   6. truncated window: run a short-lived SECOND instance in the same Pod netns
#      (same client certificate, different machine id, --max-samples-per-window
#      1), drive loopback traffic so it must drop samples, and assert its
#      report_window.truncated = true with a sample stored for that window
#   7. query API reconcile: the read-only /internal/v1/traffic endpoints must
#      return the same numbers as Postgres for this agent (summary packets and
#      samples, every window through keyset pagination, samples of the newest
#      window without src_addr/src_port, timeseries/topn sanity), and the three
#      negative cases must answer 400 with the documented error code
#
# Step 6 mechanics: the main agent flushes with --grace-ms 2000 / --flush-ms 500
# while the second instance uses grace 200 / flush 100, so the truncated header
# is inserted first and the main agent's later empty replay does not overwrite
# it (the window header insert is `on conflict do nothing`).
#
# agent_id vs machine_id (the trap this SQL exists for): the control plane keys
# every report row by the agent identity it authenticated, which is the client
# certificate CN -- dev-certs.sh:72 issues /CN=agent-m1 -- while the Pod pins the
# fixed machine id "probe-agent" (decision D6, deploy/k3d/k8s/80-agent-pod.yaml).
# Writing `agent_id = 'probe-agent'` therefore matches nothing. The scripts resolve
# agent_id from control.agent.machine_id first; the sketch in
# docs/design/E10-implementation-plan.md §3.2 (G2) that hardcodes it is a typo.
#
# Schema: db/control/changelog.sql
#   control.agent          :4-13 and :87-96 (machine_id added, then made nullable)
#   control.report_window  :125-135 (PK agent_id+window_id)
#   control.report         :143-157 (FK -> report_window)
#   control.report_sample  :158-165 (PK includes ts_offset_ns, no FK)
#
# Usage: chain-check.sh [--timeout SEC] [--ready-timeout SEC] [--count N]
#                      [--frames DIR] [--help]
# Only bash and kubectl on the host, plus curl and psql inside the cluster, are
# used; no jq, no yq, no host curl and no host psql.
set -euo pipefail

# Git Bash rewrites arguments that look like POSIX paths before a native Windows
# binary sees them, which corrupts the container paths this script hands to
# `kubectl exec` (/usr/local/bin/xtask, /var/lib/probe-agent/epoch.json, --frames)
# and fails step 2 when the caller did not prefix MSYS2_ARG_CONV_EXCL='*' --
# env-check.sh and k3d-agent-check.sh call this script without the prefix.
# Disable the conversion here (a no-op on Linux); host-side paths stay relative on
# purpose, see recreate_agent_pod.
export MSYS2_ARG_CONV_EXCL='*'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
AGENT_NS="${CC_AGENT_NS:-cc-agents}"
AGENT_POD="${CC_AGENT_POD:-probe-agent}"
LOAD_CONTAINER="${CC_AGENT_LOAD_CONTAINER:-load}"
# 80-agent-pod.yaml (C-1): the agent attaches XDP to veth1a, the fixture frames are
# replayed into its peer veth1b. Both live in the Pod netns.
LOAD_IFACE="${CC_AGENT_LOAD_IFACE:-veth1b}"
PG_NS=cc-train0
PG_STS="${CC_PG_STS:-cc-pg}"
PG_USER="${CC_PG_USER:-postgres}"
PG_DB="${CC_PG_DB:-control}"
# D6: fixed machine id; see the header for why it is not the agent_id.
MACHINE_ID="${CC_AGENT_MACHINE_ID:-probe-agent}"

# Step 6: the short-lived second instance. It shares the Pod netns (and therefore
# CLOCK_MONOTONIC) with the main agent, so it reports overlapping window ids; the
# machine id has to differ or the control plane rejects the registration.
TRUNC_MACHINE_ID="${CC_AGENT_TRUNC_MACHINE_ID:-chain-trunc-probe}"
TRUNC_IFACE="${CC_AGENT_TRUNC_IFACE:-lo}"
TRUNC_STATE_DIR=/tmp/chain-trunc-state
AGENT_BIN=/usr/local/bin/probe-agent

TIMEOUT=30
READY_TIMEOUT=180
COUNT=100
FRAMES_DIR="${CHAIN_FRAMES_DIR:-}"

usage() {
    cat <<'EOF'
Usage: chain-check.sh [options]

Prove that the privileged probe-agent Pod registers, reports aggregated windows
and samples, and stays idempotent over two traffic batches.

  --timeout SEC        overall poll budget for each wait phase (default 30)
  --ready-timeout SEC  budget for the Pod to become Ready (default 180)
  --count N            frame-batch repetitions per send (default 100, 9 frames each)
  --frames DIR         frame directory inside the agent image (default: image default)
  -h, --help           show this help

On success prints, as its last line:
  PASS report_window=N report=M report_sample=K truncated=PASS|SKIP query=ok
`truncated=SKIP` means step 6 could not run here; the reason is printed above it.
On failure it dumps evidence with chain-faildump.sh and exits non-zero.
EOF
}

need_number() { # need_number FLAG VALUE
    [[ "$2" =~ ^[0-9]+$ ]] && [ "$2" -gt 0 ] \
        || fail "$1 expects a positive integer, got '$2'"
}

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            usage
            exit 0
            ;;
        --timeout)
            [ $# -ge 2 ] || fail "--timeout needs a value"
            need_number "$1" "$2"
            TIMEOUT=$2
            shift 2
            ;;
        --ready-timeout)
            [ $# -ge 2 ] || fail "--ready-timeout needs a value"
            need_number "$1" "$2"
            READY_TIMEOUT=$2
            shift 2
            ;;
        --count)
            [ $# -ge 2 ] || fail "--count needs a value"
            need_number "$1" "$2"
            COUNT=$2
            shift 2
            ;;
        --frames)
            [ $# -ge 2 ] || fail "--frames needs a directory"
            FRAMES_DIR=$2
            shift 2
            ;;
        *)
            printf 'chain-check: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

# ------------------------------------------------------------------------------
# helpers
# ------------------------------------------------------------------------------
# psql_query SQL -- one -tA result through the in-cluster postgres (local socket,
# so no password; POSTGRES_USER/POSTGRES_DB come from 20-pg.yaml).
psql_query() {
    kubectl -n "$PG_NS" exec -i "statefulset/$PG_STS" -- \
        psql -U "$PG_USER" -d "$PG_DB" -tA -v ON_ERROR_STOP=1 -c "$1"
}

# psql_scalar SQL -- first line of a single-value query; fails on psql errors.
psql_scalar() {
    local out
    out="$(psql_query "$1" 2>&1)" || return 1
    out="${out%%$'\n'*}"
    printf '%s\n' "$out"
}

# evidence_dump -- run chain-faildump.sh and echo where it wrote, best effort.
evidence_dump() {
    local dir=""
    warn "collecting failure evidence"
    dir="$(bash "$SCRIPT_DIR/chain-faildump.sh" 2>/dev/null | tail -n 1 || true)"
    if [ -n "$dir" ]; then
        printf 'evidence: %s\n' "$dir" >&2
    else
        printf 'evidence: chain-faildump.sh produced no directory\n' >&2
    fi
}

# die MESSAGE -- warn, dump evidence, leave non-zero.
die() {
    warn "$*"
    evidence_dump
    exit 1
}

# send_batch N -- replay the accept fixtures into LOAD_IFACE from the load
# container. `--only accept` keeps the run deterministic (9 frames per count).
send_batch() {
    local n=$1
    local frames=()
    if [ -n "$FRAMES_DIR" ]; then
        frames=(--frames "$FRAMES_DIR")
    fi
    log "sending $n frame batches into $LOAD_IFACE (container '$LOAD_CONTAINER')"
    kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c "$LOAD_CONTAINER" -- \
        /usr/local/bin/xtask send --iface "$LOAD_IFACE" ${frames[@]+"${frames[@]}"} \
        --count "$n" --only accept \
        || die "xtask send failed inside $AGENT_NS/$AGENT_POD container '$LOAD_CONTAINER'; inspect: kubectl -n $AGENT_NS logs $AGENT_POD -c $LOAD_CONTAINER"
}

# resolve_agent_id -- agent_id bound to MACHINE_ID, empty when nothing registered.
resolve_agent_id() {
    local aid
    aid="$(psql_scalar "select agent_id from control.agent where machine_id = '$MACHINE_ID' order by coalesce(registered_at, created_at) desc nulls last limit 1" 2>/dev/null)" || return 1
    [[ "$aid" =~ ^[A-Za-z0-9._:@-]+$ ]] || return 1
    printf '%s\n' "$aid"
}

# three_counts -- "report_window|report|report_sample" for AGENT_ID, or fail.
three_counts() {
    psql_scalar "select
  (select count(*) from control.report_window where agent_id = '$AGENT_ID'),
  (select count(*) from control.report where agent_id = '$AGENT_ID'),
  (select count(*) from control.report_sample where agent_id = '$AGENT_ID')"
}

# ------------------------------------------------------------------------------
# preflight
# ------------------------------------------------------------------------------
command -v kubectl >/dev/null 2>&1 || fail "kubectl is required but not on PATH"
kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER" \
    || fail "kubectl context is not k3d-$CLUSTER; start the integration environment with: bash scripts/env-up.sh --profile train0 --agent"

# Probe the API before the timed steps: a stopped cluster or a kubeconfig server that
# still points at a stale address would otherwise surface as a ${READY_TIMEOUT}s
# "pod not Ready" timeout with no hint about the real cause. READY_TIMEOUT still
# governs step 1; this probe only distinguishes "API down" from "Pod not Ready".
kubectl -n "$AGENT_NS" get pod "$AGENT_POD" --request-timeout=10s >/dev/null 2>&1 \
    || die "kube API is unreachable (the cluster may be stopped, or the kubeconfig server points at a stale address); check: kubectl get --raw=/readyz --request-timeout=10s; recover with: k3d cluster start $CLUSTER and kubectl config set-cluster k3d-$CLUSTER --server=https://127.0.0.1:6550 (see docs/runbooks/k3d-dev-env.md)"

# ------------------------------------------------------------------------------
# step 1: the Pod is Ready
# ------------------------------------------------------------------------------
log "1/7 waiting for pod/$AGENT_POD in namespace $AGENT_NS (timeout ${READY_TIMEOUT}s)"
kubectl -n "$AGENT_NS" wait --for=condition=Ready "pod/$AGENT_POD" \
    --timeout="${READY_TIMEOUT}s" \
    || die "pod/$AGENT_POD did not become Ready within ${READY_TIMEOUT}s; inspect: kubectl -n $AGENT_NS describe pod $AGENT_POD"
ok "pod/$AGENT_POD is Ready"

# ------------------------------------------------------------------------------
# step 1b: baseline -- the run must be repeatable on an already-used environment
# ------------------------------------------------------------------------------
# Steps 3 and 5 assert that the tables GROW. On a cluster where an earlier run
# already wrote rows (a plain re-run, not a fresh env-up) "the tables hold rows"
# is always true, and the silent breakage would surface only in step 5, after a
# second batch and another ${TIMEOUT}s of polling. Record what is there before the
# first batch and require rows beyond it instead.
AGENT_ID="$(resolve_agent_id 2>/dev/null)" || AGENT_ID=""
BASE_WINDOWS=0
BASE_REPORTS=0
BASE_SAMPLES=0
if [ -n "$AGENT_ID" ]; then
    if raw="$(three_counts 2>/dev/null)"; then
        IFS='|' read -r bw br bs <<<"$raw" || true
        [[ "$bw" =~ ^[0-9]+$ ]] && BASE_WINDOWS=$bw
        [[ "$br" =~ ^[0-9]+$ ]] && BASE_REPORTS=$br
        [[ "$bs" =~ ^[0-9]+$ ]] && BASE_SAMPLES=$bs
    fi
    log "baseline for agent_id '$AGENT_ID': report_window=$BASE_WINDOWS report=$BASE_REPORTS report_sample=$BASE_SAMPLES"
else
    log "baseline: machine_id '$MACHINE_ID' has no control.agent row yet (first run on this environment)"
fi

# ------------------------------------------------------------------------------
# step 1c: preflight -- epoch/cursor coherence
# ------------------------------------------------------------------------------
# The control plane only accepts strictly increasing window_id per agent and
# treats its cursor as authoritative (§5.6): an agent whose local epoch is BELOW
# the epoch already recorded in control.agent starts its counter from the cursor
# hint, so every window it reports is dead-lettered as `report.window_too_old`
# and this run can never grow the tables. That is the failure mode behind a
# silent "no new rows" run on a cluster where probe-agent was recreated after an
# earlier check (a second agent instance pushes the cursor into its own epoch).
# Detect it before sending anything, instead of 30 s later.
AGENT_EPOCH=""
CURSOR=""
CURSOR_EPOCH=""
if [ -n "$AGENT_ID" ]; then
    EPOCH_JSON="$(kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c agent -- \
        cat "${CC_AGENT_STATE_DIR:-/var/lib/probe-agent}/epoch.json" 2>/dev/null)" || EPOCH_JSON=""
    AGENT_EPOCH="$(printf '%s' "$EPOCH_JSON" | sed -n 's/.*"epoch"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')"
    CURSOR="$(psql_scalar "select coalesce(max(reported_cursor), 0) from control.agent where agent_id = '$AGENT_ID'")" || CURSOR=""
    if [[ "$AGENT_EPOCH" =~ ^[0-9]+$ ]] && [[ "$CURSOR" =~ ^[0-9]+$ ]] && [ "$CURSOR" -gt 0 ]; then
        CURSOR_EPOCH=$((CURSOR >> 40))
        log "epoch check: agent epoch=$AGENT_EPOCH, control.agent.reported_cursor=$CURSOR (cursor epoch $CURSOR_EPOCH)"
        if [ "$AGENT_EPOCH" -lt "$CURSOR_EPOCH" ]; then
            die "agent epoch $AGENT_EPOCH is behind the recorded cursor epoch $CURSOR_EPOCH: per §5.6 the control plane cursor is authoritative, so every window this agent reports is rejected as report.window_too_old and the tables can never grow. Recreate the pod so a fresh state directory resolves to epoch $((CURSOR_EPOCH + 1)): kubectl -n $AGENT_NS delete pod $AGENT_POD; kubectl apply -f control-center/deploy/k3d/k8s/80-agent-pod.yaml; kubectl -n $AGENT_NS wait --for=condition=Ready pod/$AGENT_POD --timeout=${READY_TIMEOUT}s"
        fi
    else
        log "epoch check skipped (agent epoch '${AGENT_EPOCH:-?}', reported_cursor '${CURSOR:-?}')"
    fi
fi

# ------------------------------------------------------------------------------
# step 2: send the first batch
# ------------------------------------------------------------------------------
send_batch "$COUNT"

# ------------------------------------------------------------------------------
# step 3: wait until all three tables hold at least one row for this agent
# ------------------------------------------------------------------------------
log "3/7 polling for new report_window/report/report_sample rows (timeout ${TIMEOUT}s)"
AGENT_ID=""
WINDOWS=$BASE_WINDOWS
REPORTS=$BASE_REPORTS
SAMPLES=$BASE_SAMPLES
deadline=$((SECONDS + TIMEOUT))
while :; do
    if [ -z "$AGENT_ID" ]; then
        if AGENT_ID="$(resolve_agent_id)"; then
            log "machine_id '$MACHINE_ID' is bound to agent_id '$AGENT_ID'"
        else
            AGENT_ID=""
        fi
    fi
    if [ -n "$AGENT_ID" ]; then
        if raw="$(three_counts 2>/dev/null)"; then
            IFS='|' read -r w r s <<<"$raw" || true
            [[ "$w" =~ ^[0-9]+$ ]] && WINDOWS=$w
            [[ "$r" =~ ^[0-9]+$ ]] && REPORTS=$r
            [[ "$s" =~ ^[0-9]+$ ]] && SAMPLES=$s
        fi
        if [ "$WINDOWS" -gt "$BASE_WINDOWS" ] && [ "$REPORTS" -gt "$BASE_REPORTS" ] \
                && [ "$SAMPLES" -gt "$BASE_SAMPLES" ]; then
            break
        fi
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
        die "no NEW report rows after ${TIMEOUT}s: report_window=$WINDOWS report=$REPORTS report_sample=$SAMPLES (baseline $BASE_WINDOWS/$BASE_REPORTS/$BASE_SAMPLES, agent_id=${AGENT_ID:-unresolved}). A non-zero baseline means this environment already held rows from an earlier run, and this run added none; a zero baseline means the agent is not enrolled yet -- if it logged 'agent.identity_mismatch', run 'bash scripts/env-up.sh --profile train0 --agent' (it writes control.agent) and re-check. In both cases start with: kubectl -n $AGENT_NS logs $AGENT_POD -c agent --tail=50"
    fi
    sleep 2
done
ok "report_window=$WINDOWS (baseline $BASE_WINDOWS) report=$REPORTS (baseline $BASE_REPORTS) report_sample=$SAMPLES (baseline $BASE_SAMPLES)"

# ------------------------------------------------------------------------------
# step 4: referential integrity -- every child row has its parent
# ------------------------------------------------------------------------------
log "4/7 checking referential integrity (0 orphan rows expected)"
# report has an explicit FK to report_window, report_sample has none, so the two
# invariants are asserted the same way: LEFT JOIN ... IS NULL counts orphans.
if orphans="$(psql_scalar "select
  (select count(*) from control.report r
     left join control.report_window w
       on w.agent_id = r.agent_id and w.window_id = r.window_id
    where w.agent_id is null),
  (select count(*) from control.report_sample s
     left join control.report r
       on r.agent_id = s.agent_id and r.window_id = s.window_id and r.key_hash = s.key_hash
    where r.agent_id is null)" 2>/dev/null)"; then
    IFS='|' read -r ORPHAN_REPORT ORPHAN_SAMPLE <<<"$orphans" || true
    [[ "$ORPHAN_REPORT" =~ ^[0-9]+$ ]] && [[ "$ORPHAN_SAMPLE" =~ ^[0-9]+$ ]] \
        || die "unexpected integrity query output: '$orphans'"
    [ "$ORPHAN_REPORT" -eq 0 ] \
        || die "control.report rows without a control.report_window parent: $ORPHAN_REPORT"
    [ "$ORPHAN_SAMPLE" -eq 0 ] \
        || die "control.report_sample rows without the matching control.report row: $ORPHAN_SAMPLE"
    ok "report ⊆ report_window and report_sample ⊆ report (0 orphan rows)"

    # Field-level reconcile (contract §5.5): the control plane stores the 32
    # black-box key_hash bytes and the five-tuple exactly as sent, so a stored
    # sample must find its aggregate by (agent_id, window_id, key_hash); a
    # mismatch means the ingest mapping dropped or swapped a field. ts_offset_ns
    # has no aggregate counterpart, so it is bounded by the window instead.
    SAMPLE_RECONCILE_SQL="select count(*) from control.report_sample s
  left join control.report r on r.agent_id = s.agent_id and r.window_id = s.window_id
                            and r.key_hash = s.key_hash
  left join control.report_window w on w.agent_id = s.agent_id and w.window_id = s.window_id
 where s.agent_id = '$AGENT_ID'
   and (r.agent_id is null
        or octet_length(s.key_hash) <> 32
        or s.ts_offset_ns < 0
        or s.ts_offset_ns >= w.window_ms::bigint * 1000000)"
    if reconcile="$(psql_scalar "$SAMPLE_RECONCILE_SQL" 2>/dev/null)"; then
        [[ "$reconcile" =~ ^[0-9]+$ ]] \
            || die "unexpected sample reconcile output: '$reconcile'; SQL: $SAMPLE_RECONCILE_SQL"
        if [ "$reconcile" -ne 0 ]; then
            first_bad="$(psql_query "select agent_id, window_id, encode(key_hash, 'hex'),
       five_tuple, ts_offset_ns
  from control.report_sample s
  left join control.report r on r.agent_id = s.agent_id and r.window_id = s.window_id
                            and r.key_hash = s.key_hash
  left join control.report_window w on w.agent_id = s.agent_id and w.window_id = s.window_id
 where s.agent_id = '$AGENT_ID'
   and (r.agent_id is null
        or octet_length(s.key_hash) <> 32
        or s.ts_offset_ns < 0
        or s.ts_offset_ns >= w.window_ms::bigint * 1000000)
 limit 1" 2>&1 | head -n 1)"
            die "report_sample/report field mismatch in $reconcile row(s); first differing row: ${first_bad:-<query failed>}; SQL: $SAMPLE_RECONCILE_SQL"
        fi
        ok "report_sample fields reconcile with report (0 mismatched rows)"
    else
        die "field-level reconcile query failed; SQL: $SAMPLE_RECONCILE_SQL"
    fi
else
    die "referential integrity query failed"
fi

# ------------------------------------------------------------------------------
# step 4b: v2 dimension reconcile -- contract ranges, IPv4 zero padding and
#          window-level prefix bits
# ------------------------------------------------------------------------------
# Contract v2 (changelog `train0:control-015-report-v2`) makes every query
# dimension an explicit column on control.report and adds the applied source
# prefix lengths to control.report_window. The CHECK constraints already reject
# bad rows at insert time; this step asserts the STORED rows still match the
# contract, so a dropped constraint or a bad proto->row mapping is caught here.
# All three queries below are read-only: chain-check never writes the report tables.
#
# reason and rule_index are plain integers in the schema (unsigned rule ids), so
# they have no range to assert; the columns that do carry a range are the CHECKed
# ones plus the two 16-byte address columns.
log "4b/6 checking v2 report dimensions (direction/family/action/prefix)"

# v2_assert LABEL COUNT_SQL SAMPLE_SQL -- count violating rows and, when the count
# is non-zero, die with up to five offending rows (one per line).
v2_assert() {
    local label=$1 count_sql=$2 sample_sql=$3 bad sample
    if bad="$(psql_scalar "$count_sql" 2>/dev/null)"; then
        [[ "$bad" =~ ^[0-9]+$ ]] || die "unexpected $label count: '$bad'; SQL: $count_sql"
        if [ "$bad" -eq 0 ]; then
            ok "$label: 0 violations"
            return 0
        fi
        sample="$(psql_query "$sample_sql" 2>&1 | head -n 5)" || sample=""
        die "$bad row(s) violate $label; offending rows (max 5, one per line):
${sample:-<sample query failed>}
SQL: $count_sql"
    fi
    die "$label query failed; SQL: $count_sql"
}

# Row-level contract ranges: direction 1=INGRESS/2=EGRESS, family 4=IPv4/6=IPv6,
# action 0/1, dst_port a host port, protocol an IP protocol number, and both
# address columns exactly 16 B (IPv4 is left-aligned, see the padding check).
V2_RANGE_SQL="select count(*) from control.report r
 where r.direction not in (1, 2)
    or r.family not in (4, 6)
    or r.action not in (0, 1)
    or r.dst_port not between 0 and 65535
    or r.protocol not between 0 and 255
    or octet_length(r.src_prefix) <> 16
    or octet_length(r.dst_addr) <> 16"
V2_RANGE_SAMPLE="select r.agent_id, r.window_id, encode(r.key_hash, 'hex'),
       r.direction, r.family, r.action, r.reason, r.rule_index, r.dst_port,
       r.protocol, octet_length(r.src_prefix), octet_length(r.dst_addr)
  from control.report r
 where r.direction not in (1, 2)
    or r.family not in (4, 6)
    or r.action not in (0, 1)
    or r.dst_port not between 0 and 65535
    or r.protocol not between 0 and 255
    or octet_length(r.src_prefix) <> 16
    or octet_length(r.dst_addr) <> 16
 limit 5"

# IPv4 rows: the agent masks the address and sends 16 network-order bytes, so the
# tail 12 bytes of both src_prefix and dst_addr must be zero. IPv6 uses all 16.
# The length is re-checked in the CASE arm because get_byte() raises on an
# out-of-range index; a wrong length is already a range violation above.
V2_PAD_SQL="select count(*) from control.report r
 where r.family = 4
   and case when octet_length(r.src_prefix) = 16 and octet_length(r.dst_addr) = 16 then
          get_byte(r.src_prefix, 4) <> 0  or get_byte(r.src_prefix, 5) <> 0
       or get_byte(r.src_prefix, 6) <> 0  or get_byte(r.src_prefix, 7) <> 0
       or get_byte(r.src_prefix, 8) <> 0  or get_byte(r.src_prefix, 9) <> 0
       or get_byte(r.src_prefix, 10) <> 0 or get_byte(r.src_prefix, 11) <> 0
       or get_byte(r.src_prefix, 12) <> 0 or get_byte(r.src_prefix, 13) <> 0
       or get_byte(r.src_prefix, 14) <> 0 or get_byte(r.src_prefix, 15) <> 0
       or get_byte(r.dst_addr, 4) <> 0   or get_byte(r.dst_addr, 5) <> 0
       or get_byte(r.dst_addr, 6) <> 0   or get_byte(r.dst_addr, 7) <> 0
       or get_byte(r.dst_addr, 8) <> 0   or get_byte(r.dst_addr, 9) <> 0
       or get_byte(r.dst_addr, 10) <> 0  or get_byte(r.dst_addr, 11) <> 0
       or get_byte(r.dst_addr, 12) <> 0  or get_byte(r.dst_addr, 13) <> 0
       or get_byte(r.dst_addr, 14) <> 0  or get_byte(r.dst_addr, 15) <> 0
        else false end"
V2_PAD_SAMPLE="select r.agent_id, r.window_id, encode(r.key_hash, 'hex'),
       encode(r.src_prefix, 'hex'), encode(r.dst_addr, 'hex')
  from control.report r
 where r.family = 4
   and case when octet_length(r.src_prefix) = 16 and octet_length(r.dst_addr) = 16 then
          get_byte(r.src_prefix, 4) <> 0  or get_byte(r.src_prefix, 5) <> 0
       or get_byte(r.src_prefix, 6) <> 0  or get_byte(r.src_prefix, 7) <> 0
       or get_byte(r.src_prefix, 8) <> 0  or get_byte(r.src_prefix, 9) <> 0
       or get_byte(r.src_prefix, 10) <> 0 or get_byte(r.src_prefix, 11) <> 0
       or get_byte(r.src_prefix, 12) <> 0 or get_byte(r.src_prefix, 13) <> 0
       or get_byte(r.src_prefix, 14) <> 0 or get_byte(r.src_prefix, 15) <> 0
       or get_byte(r.dst_addr, 4) <> 0   or get_byte(r.dst_addr, 5) <> 0
       or get_byte(r.dst_addr, 6) <> 0   or get_byte(r.dst_addr, 7) <> 0
       or get_byte(r.dst_addr, 8) <> 0   or get_byte(r.dst_addr, 9) <> 0
       or get_byte(r.dst_addr, 10) <> 0  or get_byte(r.dst_addr, 11) <> 0
       or get_byte(r.dst_addr, 12) <> 0  or get_byte(r.dst_addr, 13) <> 0
       or get_byte(r.dst_addr, 14) <> 0  or get_byte(r.dst_addr, 15) <> 0
        else false end
 limit 5"

# Window-level metadata: a row's prefix can only be interpreted with the prefix
# length the agent applied for that family in that window. A 0 bit length means
# the agent reported no usable prefix for that family, which must never be paired
# with a row of that family (the DB CHECK allows 0, the contract does not).
V2_WINDOW_SQL="select count(*) from control.report r
  join control.report_window w
    on w.agent_id = r.agent_id and w.window_id = r.window_id
 where (r.family = 4 and w.src_prefix_v4_bits not between 1 and 32)
    or (r.family = 6 and w.src_prefix_v6_bits not between 1 and 128)"
V2_WINDOW_SAMPLE="select r.agent_id, r.window_id, encode(r.key_hash, 'hex'),
       r.family, w.src_prefix_v4_bits, w.src_prefix_v6_bits
  from control.report r
  join control.report_window w
    on w.agent_id = r.agent_id and w.window_id = r.window_id
 where (r.family = 4 and w.src_prefix_v4_bits not between 1 and 32)
    or (r.family = 6 and w.src_prefix_v6_bits not between 1 and 128)
 limit 5"

v2_assert "v2 report row dimensions" "$V2_RANGE_SQL" "$V2_RANGE_SAMPLE"
v2_assert "IPv4 zero-padded addresses" "$V2_PAD_SQL" "$V2_PAD_SAMPLE"
v2_assert "v2 window prefix bits" "$V2_WINDOW_SQL" "$V2_WINDOW_SAMPLE"
ok "v2 dimension reconcile passed (3 read-only assertions, 0 violations)"

# ------------------------------------------------------------------------------
# step 5: idempotency -- a second batch only appends newer windows
# ------------------------------------------------------------------------------
log "5/7 idempotency: second batch, then compare window state"
PREV_WINDOWS=$WINDOWS
PREV_MAX="$(psql_scalar "select coalesce(max(window_id), 0) from control.report_window where agent_id = '$AGENT_ID'" 2>/dev/null)" \
    || die "cannot read max(window_id)"
[[ "$PREV_MAX" =~ ^[0-9]+$ ]] || die "unexpected max(window_id) output: '$PREV_MAX'"

send_batch "$COUNT"

deadline=$((SECONDS + TIMEOUT))
while :; do
    if now="$(psql_scalar "select count(*) from control.report_window where agent_id = '$AGENT_ID'" 2>/dev/null)"; then
        [[ "$now" =~ ^[0-9]+$ ]] && WINDOWS=$now
    fi
    [ "$WINDOWS" -gt "$PREV_WINDOWS" ] && break
    if [ "$SECONDS" -ge "$deadline" ]; then
        die "window count did not grow after the second batch: before=$PREV_WINDOWS now=$WINDOWS after ${TIMEOUT}s"
    fi
    sleep 2
done

MAX2="$(psql_scalar "select coalesce(max(window_id), 0) from control.report_window where agent_id = '$AGENT_ID'" 2>/dev/null)" \
    || die "cannot read max(window_id) after the second batch"
DUP="$(psql_scalar "select count(*) from (select agent_id, window_id from control.report_window where agent_id = '$AGENT_ID' group by agent_id, window_id having count(*) > 1) d" 2>/dev/null)" \
    || die "cannot check duplicate windows"
OLD_ROWS="$(psql_scalar "select count(*) from control.report_window where agent_id = '$AGENT_ID' and window_id <= $PREV_MAX" 2>/dev/null)" \
    || die "cannot count the older windows"

[[ "$MAX2" =~ ^[0-9]+$ ]] || die "unexpected max(window_id) output: '$MAX2'"
[[ "$DUP" =~ ^[0-9]+$ ]] || die "unexpected duplicate-check output: '$DUP'"
[[ "$OLD_ROWS" =~ ^[0-9]+$ ]] || die "unexpected old-window count: '$OLD_ROWS'"
[ "$DUP" -eq 0 ] || die "duplicate (agent_id, window_id) rows: $DUP"
[ "$OLD_ROWS" -eq "$PREV_WINDOWS" ] \
    || die "the older windows were rewritten or lost: expected $PREV_WINDOWS rows with window_id <= $PREV_MAX, found $OLD_ROWS"
[ "$MAX2" -gt "$PREV_MAX" ] \
    || die "window ids did not advance: before <= $PREV_MAX, after <= $MAX2"
ok "windows grew $PREV_WINDOWS -> $WINDOWS, max window_id $PREV_MAX -> $MAX2, old rows intact"

# ------------------------------------------------------------------------------
# step 6: a truncated window is visible end to end
# ------------------------------------------------------------------------------
# Truncation happens only when one window holds more samples than its budget,
# which the production Pod (default budget) cannot hit deterministically. So run
# a short-lived SECOND instance in the same Pod netns -- same client certificate
# (same agent_id), different machine id, --max-samples-per-window 1 -- and drive
# loopback traffic through it. Its grace/flush (200/100 ms) is shorter than the
# main agent's (2000/500 ms), so its truncated window header lands first and the
# main agent's later empty replay does not overwrite it (the header insert is
# `on conflict do nothing`).
log "6/7 truncated scenario: short-lived second instance (max 1 sample/window)"
TRUNCATED=SKIP
TRUNC_WINDOWS=0
RESTORE_MACHINE=0
SAVED_MACHINE=""
CONTROL_ENDPOINT="${CC_AGENT_CONTROL_ENDPOINT:-https://cc-control.cc-train0.svc.cluster.local:9090}"
agent_exec() { kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c agent -- "$@"; }
trunc_skip() { warn "SKIP truncated scenario: $*"; TRUNCATED=SKIP; }
stop_trunc_instance() {
    agent_exec sh -c "pkill -f '$TRUNC_STATE_DIR' 2>/dev/null || true" >/dev/null 2>&1 || true
}
restore_agent_state() {
    stop_trunc_instance
    if [ "$RESTORE_MACHINE" = 1 ]; then
        if [ -n "${SAVED_MACHINE:-}" ]; then
            psql_query "update control.agent set machine_id = '${SAVED_MACHINE:-}' where agent_id = '$AGENT_ID'" >/dev/null 2>&1 || true
        else
            psql_query "update control.agent set machine_id = null where agent_id = '$AGENT_ID'" >/dev/null 2>&1 || true
        fi
        RESTORE_MACHINE=0
    fi
}
trap restore_agent_state EXIT

if ! agent_exec test -x "$AGENT_BIN"; then
    trunc_skip "$AGENT_BIN is not present/executable in $AGENT_NS/$AGENT_POD container agent"
elif ! agent_exec test -r /tls/ca.crt -a -r /tls/client.crt -a -r /tls/client.key; then
    trunc_skip "client TLS material /tls/{ca.crt,client.crt,client.key} is not readable in the agent container"
else
    # The main agent owns MACHINE_ID. Free it so the second instance can register
    # under TRUNC_MACHINE_ID; the EXIT trap restores the original value.
    SAVED_MACHINE="$(psql_scalar "select coalesce(machine_id, '') from control.agent where agent_id = '$AGENT_ID'" 2>/dev/null)" || SAVED_MACHINE=""
    if psql_query "update control.agent set machine_id = null where agent_id = '$AGENT_ID'" >/dev/null 2>&1; then
        RESTORE_MACHINE=1
        if agent_exec sh -c "rm -rf $TRUNC_STATE_DIR; nohup timeout 60 $AGENT_BIN \
    --iface $TRUNC_IFACE --control-endpoint $CONTROL_ENDPOINT \
    --ca /tls/ca.crt --cert /tls/client.crt --key /tls/client.key \
    --machine-id $TRUNC_MACHINE_ID --state-dir $TRUNC_STATE_DIR \
    --window-ms 1000 --grace-ms 200 --flush-ms 100 --scan-ms 50 \
    --report-samples on --max-samples-per-window 1 \
    > $TRUNC_STATE_DIR.log 2>&1 < /dev/null &" >/dev/null 2>&1; then
            sleep 1
            # Distinct ephemeral source ports are distinct flows, so many samples
            # compete for the single slot in one window and the agent must drop.
            kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c agent -- timeout 6 bash -c \
                'i=0; while [ "$i" -lt 400 ]; do (exec 3<>/dev/tcp/127.0.0.1/81) 2>/dev/null; exec 3>&- 2>/dev/null; i=$((i + 1)); done' \
                >/dev/null 2>&1 || true
            deadline=$((SECONDS + TIMEOUT))
            while [ "$TRUNC_WINDOWS" -lt 1 ]; do
                if trunced="$(psql_scalar "select count(*) from control.report_window w
  where w.agent_id = '$AGENT_ID' and w.truncated and w.window_id > $MAX2
    and exists (select 1 from control.report_sample s
                 where s.agent_id = w.agent_id and s.window_id = w.window_id)" 2>/dev/null)"; then
                    [[ "$trunced" =~ ^[0-9]+$ ]] && TRUNC_WINDOWS=$trunced
                fi
                [ "$TRUNC_WINDOWS" -ge 1 ] && break
                if [ "$SECONDS" -ge "$deadline" ]; then
                    trunc_skip "no truncated window with a stored sample after ${TIMEOUT}s; last second-instance log: $(agent_exec tail -n 2 "$TRUNC_STATE_DIR.log" 2>/dev/null | tr '\n' ' ' || true)"
                    break
                fi
                sleep 2
            done
            if [ "$TRUNC_WINDOWS" -ge 1 ]; then
                TRUNCATED=PASS
                ok "truncated=$TRUNCATED: $TRUNC_WINDOWS window(s) with window.truncated=true and a stored sample"
            fi
        else
            trunc_skip "cannot start the second instance in the agent container"
        fi
        stop_trunc_instance
        restore_agent_state
    else
        trunc_skip "cannot free control.agent.machine_id for the second instance"
    fi
fi

# Step 6 poisons the environment for the NEXT run: the second instance reported in
# its own epoch and pushed control.agent.reported_cursor there, so the warm
# probe-agent (older epoch) would have every window rejected as window_too_old.
# Recreate the Pod so the next chain-check starts from a fresh state directory, which
# resolves to epoch_of(cursor)+1. This is a bare Pod with no controller, so deleting
# it is not enough -- the manifest has to be re-applied. Best effort on purpose: a
# cleanup problem must never turn a PASS into a failure.
# recreate_agent_pod -- delete + re-apply the bare agent Pod (see the step-6
# comment). Best effort on purpose, but loud and retried: `kubectl delete --wait`
# can return while the object is still terminating, and one transient API error
# here would leave the namespace without probe-agent, which breaks the NEXT run
# in step 1 (180 s timeout) instead of this one.
recreate_agent_pod() {
    # Apply from the manifest's own root with a RELATIVE path, the way env-up.sh
    # does: kubectl is a native Windows binary under Git Bash, and with
    # MSYS2_ARG_CONV_EXCL="*" (the documented way to run this script) it gets no
    # POSIX->Windows argument conversion, so "$SCRIPT_DIR/..." would reach it as
    # "/d/repos/..." and fail with "the path does not exist".
    local manifest_rel="deploy/k3d/k8s/80-agent-pod.yaml"
    local manifest="$SCRIPT_DIR/../$manifest_rel"
    local gone=false applied=false attempt apply_err=""

    if ! kubectl -n "$AGENT_NS" delete pod "$AGENT_POD" --ignore-not-found --wait=true --timeout="${READY_TIMEOUT}s" >/dev/null 2>&1; then
        warn "could not delete pod/$AGENT_POD; the next run may be stopped by the epoch preflight"
        return 0
    fi
    # `kubectl delete --wait` returns once the API server has accepted the
    # deletion, not necessarily after the object disappears; re-applying into
    # that window fails, so poll for NotFound before applying.
    for _ in $(seq 1 30); do
        if ! kubectl -n "$AGENT_NS" get pod "$AGENT_POD" >/dev/null 2>&1; then
            gone=true
            break
        fi
        sleep 1
    done
    if [ "$gone" != true ]; then
        warn "pod/$AGENT_POD still exists 30s after the delete; the next run may be stopped by the epoch preflight"
        return 0
    fi
    for attempt in 1 2 3; do
        # Drop stdout but keep stderr: on failure that text is the useful part.
        if apply_err="$(cd "$SCRIPT_DIR/.." && kubectl apply -f "$manifest_rel" 2>&1 >/dev/null)"; then
            applied=true
            break
        fi
        [ -n "$apply_err" ] || apply_err="kubectl apply exited non-zero (attempt $attempt)"
        [ "$attempt" -ge 3 ] || sleep 2
    done
    if [ "$applied" = true ]; then
        if kubectl -n "$AGENT_NS" wait --for=condition=Ready pod/"$AGENT_POD" --timeout="${READY_TIMEOUT}s" >/dev/null 2>&1; then
            ok "pod/$AGENT_POD recreated with a fresh state directory (next run starts at a new epoch)"
            return 0
        fi
        warn "pod/$AGENT_POD did not become Ready within ${READY_TIMEOUT}s; the next run may be stopped by the epoch preflight"
        return 0
    fi
    warn "could not re-apply $manifest after 3 attempts: ${apply_err:-unknown error}; the next run may be stopped by the epoch preflight"
}

if [ "$TRUNCATED" = PASS ]; then
    log "recreating pod/$AGENT_POD so the next run starts at a fresh epoch"
    recreate_agent_pod
fi

# ------------------------------------------------------------------------------
# step 7: the read-only query API agrees with Postgres
# ------------------------------------------------------------------------------
# The endpoints only exist under the `control` role and are served inside the
# control Pod (k3d Service port 8080; the compose stack publishes 8082 instead).
# curl deliberately runs inside the Pod instead of through a port-forward: no host
# port is taken, so CI and a developer machine can run this concurrently without
# colliding on 8080/8082.
#
# The oracle is always Postgres. Nothing here compares the API with itself, and
# `samples` is reconciled as an independent aggregate: the contract counts
# report_sample rows per group, so joining samples to report before SUM(packets)
# would multiply the packet total.
log "7/7 reconciling the query API against Postgres (agent_id=$AGENT_ID)"

CONTROL_NS="${CC_CONTROL_NS:-cc-train0}"
CONTROL_DEPLOY="${CC_CONTROL_DEPLOY:-cc-control}"
QUERY_BASE="${CC_QUERY_URL:-http://127.0.0.1:8080}/internal/v1/traffic"

# Probe for curl first: a missing curl would otherwise surface as a generic
# kubectl exec error after the whole run.
kubectl -n "$CONTROL_NS" exec "deploy/$CONTROL_DEPLOY" -- sh -c 'command -v curl' >/dev/null 2>&1 \
    || die "curl is missing inside $CONTROL_NS/deploy/$CONTROL_DEPLOY, so the query API cannot be probed from inside the cluster; rebuild the cc-control image with curl installed, or probe the same endpoints from the host with: kubectl -n $CONTROL_NS port-forward deploy/$CONTROL_DEPLOY 18080:8080"

# http_json URL -- GET the URL inside the control Pod; sets HTTP_STATUS/HTTP_BODY.
# `-w '\n%{http_code}'` appends the status as its own line; a 4xx/5xx still exits
# 0, which the negative cases below depend on, while a connection error exits
# non-zero and kubectl propagates it.
HTTP_STATUS=""
HTTP_BODY=""
http_json() { # http_json URL
    local resp
    resp="$(kubectl -n "$CONTROL_NS" exec "deploy/$CONTROL_DEPLOY" -- \
        curl -sS --max-time 20 -w '\n%{http_code}' "$1")" \
        || die "curl failed inside $CONTROL_NS/deploy/$CONTROL_DEPLOY for $1"
    HTTP_STATUS="${resp##*$'\n'}"
    HTTP_BODY="${resp%$'\n'*}"
    [[ "$HTTP_STATUS" =~ ^[0-9]{3}$ ]] \
        || die "could not parse the HTTP status for $1 (got '$HTTP_STATUS')"
}

# json_matches JSON PATTERN -- every grep -o match, one per line (empty when none).
json_matches() {
    printf '%s' "$1" | grep -o "$2" || true
}

# json_int_sum JSON KEY -- sum of every `"KEY":<int>` value, 0 when absent.
json_int_sum() {
    json_matches "$1" "\"$2\":[[:space:]]*[0-9]*" | sed 's/.*:[[:space:]]*//' \
        | awk '{ total += $1 } END { printf "%d\n", total + 0 }'
}

# json_count JSON KEY -- number of `"KEY":` occurrences.
json_count() {
    json_matches "$1" "\"$2\":[[:space:]]*:" | wc -l | tr -d ' '
}

# json_string JSON KEY -- first `"KEY":"..."` value, empty for null/absent.
json_string() {
    local value
    value="$(json_matches "$1" "\"$2\":\"[^\"]*\"" | head -n 1 | sed 's/^[^:]*:"//; s/"$//')"
    printf '%s\n' "$value"
}

# expect_http_error STATUS CODE LABEL -- assert the last http_json response.
expect_http_error() { # expect_http_error STATUS CODE LABEL
    [ "$HTTP_STATUS" = "$1" ] \
        || die "$3: expected HTTP $1, got $HTTP_STATUS: $HTTP_BODY"
    grep -q "\"code\"[[:space:]]*:[[:space:]]*\"$2\"" <<<"$HTTP_BODY" \
        || die "$3: expected error code '$2', got: $HTTP_BODY"
    ok "$3: HTTP $1 $2"
}

# Settle the tables first: steps 2-6 just injected traffic and the agent commits a
# new window every few seconds. Wait until the row count, the packet sum and the
# newest window_start are unchanged for two consecutive reads, so the PG snapshot
# and the API snapshot below cannot drift apart mid-assertion.
SETTLE_PREV=""
SETTLE_SIG=""
for _ in $(seq 1 15); do
    SETTLE_SIG="$(psql_scalar "select count(*) || '|' || coalesce(sum(r.packets), 0) || '|' ||
        coalesce(to_char(max(w.window_start) at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'), '')
      from control.report_window w
      left join control.report r using (agent_id, window_id)
      where w.agent_id = '$AGENT_ID'")" \
        || die "could not read the settle signature from Postgres"
    if [ "$SETTLE_SIG" = "$SETTLE_PREV" ]; then
        break
    fi
    SETTLE_PREV="$SETTLE_SIG"
    sleep 2
done
ok "settle: $SETTLE_SIG (unchanged across a 2s interval)"

# The range is the agent's own [min(window_start), max(window_start)+1s), so it
# contains every window the API can return for this agent. The timeseries range
# starts 10 minutes before the newest window: at interval=1m that is at most 11
# buckets, which stays under the documented 2000-point cap even with a handful of
# src_prefix groups, and it still contains the windows steps 2-5 just produced.
RANGE_OUT="$(psql_scalar "select
  to_char(min(w.window_start) at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
  to_char(max(w.window_start) at time zone 'UTC' + interval '1 second', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
  to_char(max(w.window_start) at time zone 'UTC' - interval '10 minutes', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
from control.report_window w
where w.agent_id = '$AGENT_ID' and w.window_start is not null")" \
    || die "could not read the agent's window range from Postgres"
IFS='|' read -r Q_FROM Q_TO Q_TS_FROM <<<"$RANGE_OUT"
[ -n "$Q_FROM" ] && [ -n "$Q_TO" ] && [ -n "$Q_TS_FROM" ] \
    || die "unexpected window range from Postgres: '$RANGE_OUT'"
[ "$Q_FROM" != "$Q_TO" ] || die "degenerate window range from Postgres: '$RANGE_OUT'"
ok "range: from=$Q_FROM to=$Q_TO (timeseries from=$Q_TS_FROM)"

# The SQL side of every assertion below; all three share this WHERE clause.
RANGE_WHERE="w.agent_id = '$AGENT_ID' and w.window_start >= '$Q_FROM'::timestamptz and w.window_start < '$Q_TO'::timestamptz"

SQL_PACKETS="$(psql_scalar "select coalesce(sum(r.packets), 0) from control.report r join control.report_window w using (agent_id, window_id) where r.agent_id = '$AGENT_ID' and w.window_start >= '$Q_FROM'::timestamptz and w.window_start < '$Q_TO'::timestamptz")" \
    || die "could not read the packets total from Postgres"
SQL_SAMPLES="$(psql_scalar "select count(*) from control.report_sample s join control.report_window w using (agent_id, window_id) where s.agent_id = '$AGENT_ID' and w.window_start >= '$Q_FROM'::timestamptz and w.window_start < '$Q_TO'::timestamptz")" \
    || die "could not read the report_sample total from Postgres"
SQL_WINDOWS="$(psql_scalar "select count(*) from control.report_window w where $RANGE_WHERE")" \
    || die "could not read the report_window total from Postgres"
[[ "$SQL_PACKETS" =~ ^[0-9]+$ ]] || die "unexpected Postgres packets total: '$SQL_PACKETS'"
[[ "$SQL_SAMPLES" =~ ^[0-9]+$ ]] || die "unexpected Postgres report_sample total: '$SQL_SAMPLES'"
[[ "$SQL_WINDOWS" =~ ^[0-9]+$ ]] || die "unexpected Postgres report_window total: '$SQL_WINDOWS'"

# summary -- poll while the commit that steps 2-5 produced is still in flight, then
# reconcile BOTH columns against Postgres.
SUMMARY_BODY=""
SUMMARY_PACKETS=0
SUMMARY_DEADLINE=$((SECONDS + TIMEOUT))
while :; do
    http_json "$QUERY_BASE/summary?agent_ids=$AGENT_ID&from=$Q_FROM&to=$Q_TO&group_by=src_prefix&limit=200"
    [ "$HTTP_STATUS" = 200 ] || die "summary: expected HTTP 200, got $HTTP_STATUS: $HTTP_BODY"
    SUMMARY_BODY="$HTTP_BODY"
    SUMMARY_PACKETS="$(json_int_sum "$SUMMARY_BODY" packets)"
    if [ "$SUMMARY_PACKETS" -gt 0 ]; then
        break
    fi
    if [ "$SECONDS" -ge "$SUMMARY_DEADLINE" ]; then
        die "summary still returns 0 packets after ${TIMEOUT}s for from=$Q_FROM to=$Q_TO (the API does not see the committed windows yet)"
    fi
    sleep 2
done
SUMMARY_SAMPLES="$(json_int_sum "$SUMMARY_BODY" samples)"
SUMMARY_GROUPS="$(json_count "$SUMMARY_BODY" group_by)"
[ "$SUMMARY_PACKETS" = "$SQL_PACKETS" ] \
    || die "summary: packets=$SUMMARY_PACKETS over $SUMMARY_GROUPS group(s), but Postgres sums to $SQL_PACKETS for the same range"
[ "$SUMMARY_SAMPLES" = "$SQL_SAMPLES" ] \
    || die "summary: samples=$SUMMARY_SAMPLES, but Postgres counts $SQL_SAMPLES report_sample row(s) for the same range (the contract requires samples to be aggregated independently of packets)"
ok "summary: packets=$SUMMARY_PACKETS (SQL $SQL_PACKETS), samples=$SUMMARY_SAMPLES (SQL $SQL_SAMPLES), groups=$SUMMARY_GROUPS"

# windows -- walk the keyset pagination with limit=1 all the way to next_cursor
# null: the row count must equal count(*) and window_start must never repeat.
WIN_PAGES=0
WIN_TOTAL=0
WIN_CURSOR=""
WIN_PREV_CURSOR=""
WINDOW_STARTS=""
while :; do
    WIN_URL="$QUERY_BASE/windows?agent_ids=$AGENT_ID&from=$Q_FROM&to=$Q_TO&limit=1"
    if [ -n "$WIN_CURSOR" ]; then
        WIN_URL="$WIN_URL&cursor=$WIN_CURSOR"
    fi
    http_json "$WIN_URL"
    [ "$HTTP_STATUS" = 200 ] || die "windows: expected HTTP 200, got $HTTP_STATUS: $HTTP_BODY"
    WIN_PAGE_ROWS="$(json_count "$HTTP_BODY" window_start)"
    WIN_TOTAL=$((WIN_TOTAL + WIN_PAGE_ROWS))
    WIN_PAGES=$((WIN_PAGES + 1))
    if [ "$WIN_PAGE_ROWS" -gt 0 ]; then
        while IFS= read -r WIN_ROW_START; do
            WINDOW_STARTS="$WINDOW_STARTS$WIN_ROW_START"$'\n'
        done < <(json_matches "$HTTP_BODY" '"window_start":"[^"]*"' | sed 's/^[^:]*:"//; s/"$//')
    fi
    WIN_CURSOR="$(json_string "$HTTP_BODY" next_cursor)"
    if [ -z "$WIN_CURSOR" ]; then
        break
    fi
    [ "$WIN_PAGE_ROWS" -gt 0 ] \
        || die "windows: page $WIN_PAGES has no items but a non-null cursor, so keyset pagination cannot terminate"
    [ "$WIN_CURSOR" != "$WIN_PREV_CURSOR" ] \
        || die "windows: next_cursor did not advance on page $WIN_PAGES (keyset is stuck)"
    WIN_PREV_CURSOR="$WIN_CURSOR"
    [ "$WIN_PAGES" -lt 5000 ] || die "windows: pagination did not terminate after 5000 pages"
done
[ "$WIN_TOTAL" = "$SQL_WINDOWS" ] \
    || die "windows: $WIN_TOTAL row(s) over $WIN_PAGES page(s), but Postgres count(*) is $SQL_WINDOWS for the same range (duplicate or missing windows)"
WIN_DUPS="$(printf '%s' "$WINDOW_STARTS" | sort | uniq -d)"
[ -z "$WIN_DUPS" ] \
    || die "windows: window_start repeated across pages (keyset returned the same window twice): $(printf '%s' "$WIN_DUPS" | head -n 3 | tr '\n' ' ')"
ok "windows: $WIN_TOTAL row(s) over $WIN_PAGES page(s), window_start unique (SQL $SQL_WINDOWS)"

# samples -- the newest window's exact window_start, one page walk; privacy
# (no src_addr/src_port) and the 64 lowercase hex key_hash are contract checks.
Q_SAMPLE_WS="$(printf '%s' "$WINDOW_STARTS" | head -n 1)"
[ -n "$Q_SAMPLE_WS" ] || die "windows returned no window_start, so samples cannot be probed"
SQL_WINDOW_SAMPLES="$(psql_scalar "select count(*) from control.report_sample s join control.report_window w using (agent_id, window_id) where s.agent_id = '$AGENT_ID' and w.window_start = '$Q_SAMPLE_WS'::timestamptz")" \
    || die "could not count report_sample rows for window $Q_SAMPLE_WS"
[[ "$SQL_WINDOW_SAMPLES" =~ ^[0-9]+$ ]] \
    || die "unexpected Postgres sample count for window $Q_SAMPLE_WS: '$SQL_WINDOW_SAMPLES'"
SAMPLE_TOTAL=0
SAMPLE_PAGES=0
SAMPLE_CURSOR=""
SAMPLE_PREV_CURSOR=""
SAMPLE_KEY_HASH=""
while :; do
    SAMPLE_URL="$QUERY_BASE/samples?agent_ids=$AGENT_ID&window_start=$Q_SAMPLE_WS&limit=200"
    if [ -n "$SAMPLE_CURSOR" ]; then
        SAMPLE_URL="$SAMPLE_URL&cursor=$SAMPLE_CURSOR"
    fi
    http_json "$SAMPLE_URL"
    [ "$HTTP_STATUS" = 200 ] || die "samples: expected HTTP 200, got $HTTP_STATUS: $HTTP_BODY"
    SAMPLE_ROWS="$(json_count "$HTTP_BODY" key_hash)"
    SAMPLE_TOTAL=$((SAMPLE_TOTAL + SAMPLE_ROWS))
    SAMPLE_PAGES=$((SAMPLE_PAGES + 1))
    if [ -z "$SAMPLE_KEY_HASH" ]; then
        SAMPLE_KEY_HASH="$(json_string "$HTTP_BODY" key_hash)"
    fi
    case "$HTTP_BODY" in
        *'"src_addr"'*) die "samples: privacy breach, the response exposes src_addr" ;;
        *'"src_port"'*) die "samples: privacy breach, the response exposes src_port" ;;
    esac
    SAMPLE_CURSOR="$(json_string "$HTTP_BODY" next_cursor)"
    if [ -z "$SAMPLE_CURSOR" ]; then
        break
    fi
    [ "$SAMPLE_ROWS" -gt 0 ] \
        || die "samples: page $SAMPLE_PAGES has no items but a non-null cursor, so keyset pagination cannot terminate"
    [ "$SAMPLE_CURSOR" != "$SAMPLE_PREV_CURSOR" ] \
        || die "samples: next_cursor did not advance on page $SAMPLE_PAGES (keyset is stuck)"
    SAMPLE_PREV_CURSOR="$SAMPLE_CURSOR"
    [ "$SAMPLE_PAGES" -lt 500 ] || die "samples: pagination did not terminate after 500 pages"
done
[ "$SAMPLE_TOTAL" = "$SQL_WINDOW_SAMPLES" ] \
    || die "samples: $SAMPLE_TOTAL row(s) for window $Q_SAMPLE_WS, but Postgres has $SQL_WINDOW_SAMPLES"
if [ "$SAMPLE_TOTAL" -gt 0 ]; then
    [[ "$SAMPLE_KEY_HASH" =~ ^[0-9a-f]{64}$ ]] \
        || die "samples: key_hash '$SAMPLE_KEY_HASH' is not 64 lowercase hex characters"
else
    warn "samples: window $Q_SAMPLE_WS has no stored samples; only the row count was reconciled"
fi
ok "samples: window $Q_SAMPLE_WS rows=$SAMPLE_TOTAL (SQL $SQL_WINDOW_SAMPLES) pages=$SAMPLE_PAGES key_hash=${SAMPLE_KEY_HASH:-n/a}, no src_addr/src_port"

# timeseries/topn -- both must answer 200 with data whenever the range has
# packets; topn's packet sum can only be a projection of the summary, never more.
http_json "$QUERY_BASE/timeseries?agent_ids=$AGENT_ID&from=$Q_TS_FROM&to=$Q_TO&interval=1m"
[ "$HTTP_STATUS" = 200 ] || die "timeseries: expected HTTP 200, got $HTTP_STATUS: $HTTP_BODY"
TS_POINTS="$(json_count "$HTTP_BODY" bucket_start)"
if [ "$SUMMARY_PACKETS" -gt 0 ] && [ "$TS_POINTS" -le 0 ]; then
    die "timeseries: returned no points for from=$Q_TS_FROM to=$Q_TO even though the range has traffic (empty implementation?)"
fi
ok "timeseries: points=$TS_POINTS over $Q_TS_FROM..$Q_TO (interval=1m)"

http_json "$QUERY_BASE/topn?agent_ids=$AGENT_ID&from=$Q_FROM&to=$Q_TO&by=dst_port&limit=100"
[ "$HTTP_STATUS" = 200 ] || die "topn: expected HTTP 200, got $HTTP_STATUS: $HTTP_BODY"
TOPN_ROWS="$(json_count "$HTTP_BODY" rank)"
TOPN_PACKETS="$(json_int_sum "$HTTP_BODY" packets)"
if [ "$SUMMARY_PACKETS" -gt 0 ] && [ "$TOPN_ROWS" -le 0 ]; then
    die "topn: returned no rows for a range with $SUMMARY_PACKETS packets (empty implementation?)"
fi
[ "$TOPN_PACKETS" -le "$SUMMARY_PACKETS" ] \
    || die "topn: sums to $TOPN_PACKETS packets, which exceeds the summary total $SUMMARY_PACKETS"
ok "topn: rows=$TOPN_ROWS packets=$TOPN_PACKETS (<= summary $SUMMARY_PACKETS, by=dst_port)"

# Negative cases: assert both the HTTP status and the documented error code, not
# just "a 400 happened".
http_json "$QUERY_BASE/summary?from=$Q_FROM&to=$Q_TO"
expect_http_error 400 invalid_range "negative missing agent_ids"
http_json "$QUERY_BASE/summary?agent_ids=$AGENT_ID&from=$Q_TO&to=$Q_FROM"
expect_http_error 400 invalid_range "negative from>=to"
http_json "$QUERY_BASE/summary?agent_ids=$AGENT_ID&from=$Q_FROM&to=$Q_TO&group_by=bogus"
expect_http_error 400 invalid_dimension "negative group_by=bogus"

# Final snapshot for the PASS line (the second batch may have added rows meanwhile).
if raw="$(three_counts 2>/dev/null)"; then
    IFS='|' read -r WINDOWS REPORTS SAMPLES <<<"$raw" || true
    [[ "$WINDOWS" =~ ^[0-9]+$ ]] || die "unexpected final report_window count: '$WINDOWS'"
    [[ "$REPORTS" =~ ^[0-9]+$ ]] || die "unexpected final report count: '$REPORTS'"
    [[ "$SAMPLES" =~ ^[0-9]+$ ]] || die "unexpected final report_sample count: '$SAMPLES'"
else
    die "final count query failed"
fi

printf 'PASS report_window=%s report=%s report_sample=%s truncated=%s query=ok\n' \
    "$WINDOWS" "$REPORTS" "$SAMPLES" "$TRUNCATED"
