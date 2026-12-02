#!/usr/bin/env bash
# Build the three images, create the k3d cluster, import the images and roll out the stack.
# The compose stack must be down first: both publish host port 8080.
set -euo pipefail
# lib.sh cds into control-center, so capture the script directory first.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"

if docker compose ps --quiet cc-web 2>/dev/null | grep -q .; then
    fail "the compose stack is running and holds port 8080; run 'bash scripts/down.sh' first"
fi

# Maven Central and the npm registry throttle shared CI egress IPs (HTTP 429), which
# would otherwise fail the whole L3 run before the cluster is even created.
log "building images"
for attempt in 1 2 3; do
    if docker compose build cc-mgmt cc-pg cc-web; then
        break
    fi
    if [ "$attempt" -eq 3 ]; then
        fail "image build failed after 3 attempts (see the docker output above)"
    fi
    log "image build failed (attempt $attempt/3); retrying in 30s"
    sleep 30
done

if k3d cluster list --no-headers 2>/dev/null | awk '{print $1}' | grep -qx "$CLUSTER"; then
    log "cluster $CLUSTER already exists"
else
    log "creating cluster $CLUSTER"
    k3d cluster create --config deploy/k3d/cluster.yaml
fi

log "generating the control-plane and agent TLS secrets"
bash "$SCRIPT_DIR/k3d-certs.sh"

log "importing images into $CLUSTER"
k3d image import -c "$CLUSTER" cc-pg:17 cc-java:dev cc-web:dev

log "applying manifests"
kubectl apply -k deploy/k3d/k8s

# Best-effort evidence on failure: kubectl only prints the generic
# "timed out waiting for the condition", which hides the real cause (e.g. a container
# that cannot start). The CI job keeps out/ci/e10/ for 14 days, so dump into it here
# too; e10-faildump.sh never changes the caller's exit status by design.
dump_evidence() {
    local dir=""
    dir="$(bash "$SCRIPT_DIR/e10-faildump.sh" 2>/dev/null | tail -n 1)" || true
    if [ -n "$dir" ]; then
        log "failure evidence: $dir"
    else
        log "e10-faildump.sh produced no evidence; inspect: kubectl -n cc-train0 get pods"
    fi
}

# wait_rollout TARGET TIMEOUT
wait_rollout() {
    local target=$1 timeout=$2
    if ! kubectl -n cc-train0 rollout status "$target" --timeout="$timeout"; then
        dump_evidence
        fail "rollout of $target did not finish within $timeout; see the evidence above"
    fi
}

log "waiting for postgres"
wait_rollout statefulset/cc-pg 180s

log "waiting for the apps"
wait_rollout deploy/cc-mgmt 300s
wait_rollout deploy/cc-control 300s
# 300s like the Java tiers: cc-web is the last image imported on a cold runner and it
# must reach Ready before the ingress can answer /api/health.
wait_rollout deploy/cc-web 300s

log "waiting for the ingress"
if ! wait_http "http://127.0.0.1:8080/api/health" 60; then
    dump_evidence
    fail "ingress not reachable; check: kubectl -n cc-train0 get ingress,pods"
fi

ok "k3d stack up: http://127.0.0.1:8080"
kubectl -n cc-train0 get pods,svc,ingress
