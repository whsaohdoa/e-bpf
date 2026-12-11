#!/usr/bin/env bash
# Build the three images, create the k3d cluster, import the images and roll out the stack.
# The compose stack must be down first: both publish host port 8080.
set -euo pipefail
# lib.sh cds into control-center, so capture the script directory first.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
# Keep in sync with kubeAPI (host/hostPort) in deploy/k3d/cluster.yaml: the same
# value reaches both the kubeconfig server and the k3s API server certificate SAN.
API_SERVER="https://127.0.0.1:6550"

if docker compose ps --quiet cc-web 2>/dev/null | grep -q .; then
    fail "the compose stack is running and holds port 8080; run 'bash scripts/down.sh' first"
fi

# cluster_state -- print the k3d server-count column ("1/1" running, "0/1" stopped),
# empty when the cluster does not exist. `k3d cluster list` also lists stopped
# clusters, so testing for the name alone let a stopped cluster fall through: kubectl
# then failed with an opaque openapi validation error instead of starting the cluster.
cluster_state() {
    # `|| true`: a docker/k3d failure must not abort the script here with a bare
    # non-zero status before the actionable probe below gets a chance to report.
    k3d cluster list --no-headers 2>/dev/null | awk -v name="$CLUSTER" '$1 == name {print $2}' || true
}

# normalize_kubeconfig -- rewrite the k3d cluster entry to the loopback API.
# Clusters created before kubeAPI.host was pinned (or by an older k3d) carry
# https://host.docker.internal:6550, and that hosts entry is written once by Docker
# Desktop, so it goes stale when the host changes network. Rewriting the server heals
# existing clusters without a delete/recreate; k3d v5.9.0's `cluster edit` is
# EXPERIMENTAL, so do not depend on it.
normalize_kubeconfig() {
    local ctx server
    ctx="$(kubectl config current-context 2>/dev/null || true)"
    if [ "$ctx" != "k3d-$CLUSTER" ]; then
        warn "kubectl context is '${ctx:-<none>}', not 'k3d-$CLUSTER'; leaving the kubeconfig server untouched"
        return 0
    fi
    server="$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}' 2>/dev/null || true)"
    if [ "$server" = "$API_SERVER" ]; then
        return 0
    fi
    log "normalizing kubeconfig server for k3d-$CLUSTER: ${server:-<none>} -> $API_SERVER"
    kubectl config set-cluster "k3d-$CLUSTER" --server="$API_SERVER" \
        || fail "could not rewrite kubeconfig cluster k3d-$CLUSTER to $API_SERVER"
}

# wait_api TIMEOUT -- poll /readyz so a stopped cluster or a stale kubeconfig fails
# here, before the multi-minute image build, rather than inside kubectl apply.
wait_api() {
    local timeout=$1 deadline=$((SECONDS + $1)) err=""
    log "probing the kube API at $API_SERVER (timeout ${timeout}s)"
    while :; do
        # Git Bash/MSYS rewrites the argument --raw=/readyz into a Windows path
        # (e.g. /Apps/Git/readyz), so the API answers NotFound even when healthy;
        # exclude only this argument from the conversion (see winpath in lib.sh).
        if err="$(MSYS2_ARG_CONV_EXCL='--raw=' \
            kubectl get --raw=/readyz --request-timeout=10s 2>&1)"; then
            return 0
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            fail "kube API is not reachable: ${err:-<no output>}
The cluster may be stopped, or this kubeconfig may still point at a stale server.
Recovery paths:
  (a) k3d cluster start $CLUSTER
  (b) kubectl config set-cluster k3d-$CLUSTER --server=$API_SERVER
  (c) from another machine or inside a container, do not use this kubeconfig:
      127.0.0.1 is the cluster host's loopback (use host.docker.internal or the node IP).
See docs/runbooks/k3d-dev-env.md"
        fi
        sleep 2
    done
}

# Heal an existing cluster before building anything. A missing cluster is created
# after the build: creation needs no images, and the build is the slow step that must
# not start on a cluster/kubeconfig that is already known to be broken.
STATE="$(cluster_state)"
if [ -n "$STATE" ]; then
    if [ "${STATE%%/*}" = "0" ]; then
        log "cluster $CLUSTER exists but is stopped (servers $STATE); starting it"
        k3d cluster start "$CLUSTER"
    else
        log "cluster $CLUSTER already exists and is running (servers $STATE)"
    fi
    normalize_kubeconfig
    wait_api 60
fi

# Maven Central and the npm registry throttle shared CI egress IPs (HTTP 429), which
# would otherwise fail the whole L3 run before the cluster is even created.
log "building images"
for attempt in 1 2; do
    if docker compose build cc-mgmt cc-pg cc-web; then
        break
    fi
    if [ "$attempt" -eq 2 ]; then
        fail "image build failed after 2 attempts (see the docker output above)"
    fi
    log "image build failed (attempt $attempt/2); retrying in 30s"
    sleep 30
done

if [ -z "$STATE" ]; then
    log "creating cluster $CLUSTER"
    k3d cluster create --config deploy/k3d/cluster.yaml
    normalize_kubeconfig
    # Generous: the loadbalancer and kube-apiserver are still warming up here, and a
    # too-tight budget makes the probe report a not-yet-ready API as unreachable.
    wait_api 30
fi

log "generating the control-plane and agent TLS secrets"
bash "$SCRIPT_DIR/k3d-certs.sh"

log "importing images into $CLUSTER"
k3d image import -c "$CLUSTER" cc-pg:17 cc-java:dev cc-web:dev

log "applying manifests"
kubectl apply -k deploy/k3d/k8s

# Best-effort evidence on failure: kubectl only prints the generic
# "timed out waiting for the condition", which hides the real cause (e.g. a container
# that cannot start). The CI job keeps out/ci/chain/ for 14 days, so dump into it here
# too; chain-faildump.sh never changes the caller's exit status by design.
dump_evidence() {
    local dir=""
    dir="$(bash "$SCRIPT_DIR/chain-faildump.sh" 2>/dev/null | tail -n 1)" || true
    if [ -n "$dir" ]; then
        log "failure evidence: $dir"
    else
        log "chain-faildump.sh produced no evidence; inspect: kubectl -n cc-train0 get pods"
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
