#!/usr/bin/env bash
# Read-only self-check for an E10 environment (design §5.4).
#
# It never brings anything up and never fixes anything: it only answers "is what
# env-up.sh started actually healthy?" so a broken environment is caught before
# chain-check.sh is blamed for it.
#
#   dev     container state + health, published ports 8081/8082/9090/55432, and
#           the key assertions of smoke.sh (SPA proxy, both roles, seed data,
#           control schema present)
#   train0  workloads rolled out, ingress reachable, k3d-agent-check.sh (E8
#           boundary) and chain-check.sh (full-chain application level)
#
# All checks are attempted even after the first failure; the script then prints a
# FAIL list and exits non-zero. Success prints PASS lines and exits 0.
#
# Usage: env-check.sh [--profile dev|train0] [--help]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
AGENT_NS="${CC_AGENT_NS:-cc-agents}"
AGENT_POD="${CC_AGENT_POD:-probe-agent}"
CONTROL_NS=cc-train0

PROFILE=dev

usage() {
    cat <<'EOF'
Usage: env-check.sh [--profile dev|train0] [--help]

Read-only health check of the environment started by env-up.sh.

  --profile dev|train0  which environment to check (default dev)
  -h, --help            show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            usage
            exit 0
            ;;
        --profile)
            [ $# -ge 2 ] || fail "--profile needs a value"
            PROFILE=$2
            shift 2
            ;;
        *)
            printf 'env-check: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    dev | train0) ;;
    *) fail "unknown profile '$PROFILE'; expected dev or train0" ;;
esac

# Collect every failure instead of stopping at the first one.
set +e
FAILS=()
PASSES=0

pass() {
    PASSES=$((PASSES + 1))
    ok "$*"
}

fail_check() {
    warn "FAIL $*"
    FAILS+=("$*")
}

# http_contains URL NEEDLE -- curl must succeed and the body must contain NEEDLE.
http_contains() {
    local body
    body="$(curl -fsS --max-time 5 "$1" 2>/dev/null)" || return 1
    printf '%s' "$body" | grep -qF "$2"
}

# http_status URL -- print the HTTP status code (000 when unreachable).
http_status() {
    curl -s -o /dev/null --max-time 5 -w '%{http_code}' "$1" 2>/dev/null
}

# port_open PORT -- bash /dev/tcp probe, the same technique smoke.sh uses.
port_open() {
    (exec 3<>"/dev/tcp/127.0.0.1/$1") >/dev/null 2>&1
}

check_dev() {
    local svc cid running health count p
    for svc in cc-pg cc-mgmt cc-control cc-web; do
        cid="$(docker compose ps --quiet "$svc" 2>/dev/null)"
        if [ -z "$cid" ]; then
            fail_check "container $svc is not running"
            continue
        fi
        running="$(docker inspect --format '{{.State.Running}}' "$cid" 2>/dev/null)"
        if [ "$running" != "true" ]; then
            fail_check "container $svc is not running"
            continue
        fi
        health="$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$cid" 2>/dev/null)"
        case "$health" in
            healthy | none) pass "container $svc running (health=$health)" ;;
            *) fail_check "container $svc health=$health" ;;
        esac
    done

    # Published host ports: mgmt 8081, control 8082, gRPC 9090, postgres 55432.
    for p in 8081 8082 9090 55432; do
        if port_open "$p"; then
            pass "port $p open on 127.0.0.1"
        else
            fail_check "port $p is not listening on 127.0.0.1"
        fi
    done

    # Key smoke.sh assertions: SPA proxy -> mgmt, both roles, seed data.
    if http_contains "$WEB_URL/api/health" '"role":"mgmt"'; then
        pass "SPA proxy $WEB_URL/api/health reports role mgmt"
    else
        fail_check "SPA proxy $WEB_URL/api/health (expected role mgmt)"
    fi
    if http_contains "$MGMT_URL/actuator/health" '"status":"UP"'; then
        pass "mgmt actuator health is UP"
    else
        fail_check "mgmt actuator health $MGMT_URL/actuator/health"
    fi
    if http_contains "$CONTROL_URL/api/health" '"role":"control"'; then
        pass "control API $CONTROL_URL/api/health reports role control"
    else
        fail_check "control API $CONTROL_URL/api/health (expected role control)"
    fi
    if http_contains "$WEB_URL/api/machines" '"id":"m1"' \
        && http_contains "$WEB_URL/api/machines" '"group_id":"g2"'; then
        pass "seed data visible through the SPA proxy (/api/machines m1/g2)"
    else
        fail_check "seed data through the SPA proxy (/api/machines m1/g2)"
    fi
    if [ "$(http_status "$CONTROL_URL/api/machines")" = "404" ]; then
        pass "control API does not serve /api/machines (404 as designed)"
    else
        fail_check "control API /api/machines should be 404"
    fi
    if http_contains "$WEB_URL/healthz" "ok"; then
        pass "cc-web /healthz"
    else
        fail_check "cc-web /healthz"
    fi

    # The E10 report tables must exist after Liquibase has run.
    count="$(docker compose exec -T cc-pg psql -U cc_app -d control -tAc \
        "select count(*) from information_schema.tables where table_schema = 'control' and table_name in ('agent', 'report_window', 'report', 'report_sample')" 2>/dev/null | tr -d '[:space:]')"
    if [ "$count" = "4" ]; then
        pass "control schema has agent/report_window/report/report_sample"
    else
        fail_check "control schema tables (found '$count' of 4; check: bash scripts/migrate.sh DB=control)"
    fi
}

check_train0() {
    local target body
    if kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER"; then
        pass "kubectl context is k3d-$CLUSTER"
    else
        fail_check "kubectl context is not k3d-$CLUSTER"
        return
    fi

    for target in statefulset/cc-pg deploy/cc-mgmt deploy/cc-control deploy/cc-web; do
        if kubectl -n "$CONTROL_NS" rollout status "$target" --timeout=5s >/dev/null 2>&1; then
            pass "$target is rolled out"
        else
            fail_check "$target is not rolled out"
        fi
    done

    # The ingress routes /api to cc-mgmt; smoke.sh proves the same shape on dev.
    if http_contains "http://127.0.0.1:8080/api/health" '"role":"mgmt"'; then
        pass "ingress http://127.0.0.1:8080/api/health reports role mgmt"
    else
        fail_check "ingress http://127.0.0.1:8080/api/health (expected role mgmt)"
    fi

    # The agent boundary (E8) and the application-level reporting (E10) are
    # asserted by their own acceptance scripts; run them and fold the verdict in.
    body="$(bash "$SCRIPT_DIR/k3d-agent-check.sh" 2>&1)"
    if [ $? -eq 0 ]; then
        printf '    %s\n' "$(printf '%s\n' "$body" | tail -n 1)"
        pass "k3d-agent-check.sh (E8 agent boundary)"
    else
        printf '%s\n' "$body" | tail -n 15 >&2
        fail_check "k3d-agent-check.sh (E8 agent boundary)"
    fi

    if kubectl -n "$AGENT_NS" get pod "$AGENT_POD" >/dev/null 2>&1; then
        body="$(bash "$SCRIPT_DIR/chain-check.sh" 2>&1)"
        if [ $? -eq 0 ]; then
            printf '    %s\n' "$(printf '%s\n' "$body" | tail -n 1)"
            pass "chain-check.sh (agent reporting)"
        else
            printf '%s\n' "$body" | tail -n 15 >&2
            fail_check "chain-check.sh (agent reporting)"
        fi
    else
        fail_check "pod/$AGENT_POD is not present in namespace $AGENT_NS (start it with: bash scripts/env-up.sh --profile train0 --agent)"
    fi
}

log "env-check profile=$PROFILE (read-only)"
case "$PROFILE" in
    dev) check_dev ;;
    train0) check_train0 ;;
esac

printf '\n'
if [ "${#FAILS[@]}" -eq 0 ]; then
    ok "env-check PASS (profile $PROFILE): $PASSES checks, 0 failures"
    exit 0
fi

printf 'FAILURES (%d of %d checks):\n' "${#FAILS[@]}" "$((PASSES + ${#FAILS[@]}))"
printf '  FAIL %s\n' "${FAILS[@]}"
fail "env-check failed (profile $PROFILE); see the FAIL lines above"
