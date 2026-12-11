#!/usr/bin/env bash
# One-command E10 environment (design §3 of docs/design/E10-environment-and-harness.md).
#
# This script only orchestrates the existing entry points; it never re-implements
# them:
#   dev    -> scripts/up.sh             (compose: pg + mgmt + control + web)
#   train0 -> scripts/down.sh + scripts/k3d-up.sh + the probe-agent Pod manifest
#
# Profiles and decisions:
#   dev     the developer stack. The privileged agent is NOT started by default
#           (decision D10, option A-3); `--agent --host-network` is the explicit
#           A-1 escape hatch that runs the same image with --network host.
#   train0  the k3d integration stack, both stacks publish host port 8080 so the
#           compose stack is stopped first. `--agent` applies the privileged
#           probe-agent Pod after the image has been imported.
#
# --wipe clears data only (compose volume / in-cluster PVC), --new-certs rotates
# the development PKI only (decision D9); the two are deliberately independent.
#
# Usage: env-up.sh [--profile dev|train0] [--agent] [--host-network] [--build]
#                   [--wipe] [--new-certs] [--iface IF] [--help]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
AGENT_NS="${CC_AGENT_NS:-cc-agents}"
AGENT_POD="${CC_AGENT_POD:-probe-agent}"
# Same name and build contract as the implementation plan and the image Pod:
# `docker build -f Dockerfile.agent -t probe-agent:dev .` from the repo root.
PROBE_AGENT_IMAGE="${PROBE_AGENT_IMAGE:-probe-agent:dev}"
AGENT_POD_MANIFEST="deploy/k3d/k8s/80-agent-pod.yaml"
DEV_AGENT_CONTAINER="${CC_DEV_AGENT_CONTAINER:-probe-agent-dev}"
REPO_ROOT="$(cd "$ROOT/.." && pwd)"
TLS_DIR="${CC_TLS_DIR:-$ROOT/.tmp/tls}"
MACHINE_ID="${CC_AGENT_MACHINE_ID:-probe-agent}"
# Admission mirror: the control plane has no enrollment API yet (E10 review §3),
# so env-up writes the control.agent row itself; the Pod then passes
# AgentIdentityInterceptor. --new-certs rotates the certificate, so re-enroll.
PG_NAMESPACE="${CC_PG_NAMESPACE:-$CLUSTER}"
PG_STATEFULSET="${CC_PG_STATEFULSET:-cc-pg}"
PG_USER="${CC_PG_USER:-postgres}"
PG_DB="${CC_PG_DB:-control}"
CERTS_IMAGE="${CC_CERTS_IMAGE:-${CC_PG_BASE:-postgres:17-bookworm}}"
AGENT_CERT="$TLS_DIR/client.crt"

PROFILE=dev
AGENT=0
HOST_NETWORK=0
BUILD=0
# 1 once prepare_agent_image has run: profile_train0 builds the agent image before
# k3d-up.sh, and ensure_agent_pod must not build it a second time.
AGENT_IMAGE_PREPARED=0
WIPE=0
NEW_CERTS=0
AGENT_IFACE="${PROBE_AGENT_IFACE:-}"

usage() {
    cat <<'EOF'
Usage: env-up.sh [options]

Bring up one E10 profile and print the resulting topology.

  --profile dev|train0  dev = compose stack (default), train0 = k3d cluster
  --agent               train0: also build/import the image and run probe-agent
                        dev: no-op unless combined with --host-network
  --host-network        dev --agent escape hatch (decision D10/A-1): run the agent
                        image with --network host against the compose control plane
  --build               rebuild the images even when they already exist
  --wipe                clear data only: compose volume on dev, in-cluster PVC on
                        train0 (certificates are kept, see --new-certs)
  --new-certs           rotate the development PKI (independent of --wipe)
  --iface IF            agent capture interface for --host-network (default: lo)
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
        --agent)
            AGENT=1
            shift
            ;;
        --host-network)
            HOST_NETWORK=1
            shift
            ;;
        --build)
            BUILD=1
            shift
            ;;
        --wipe)
            WIPE=1
            shift
            ;;
        --new-certs)
            NEW_CERTS=1
            shift
            ;;
        --iface)
            [ $# -ge 2 ] || fail "--iface needs a value"
            AGENT_IFACE=$2
            shift 2
            ;;
        *)
            printf 'env-up: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    dev | train0) ;;
    *) fail "unknown profile '$PROFILE'; expected dev or train0" ;;
esac

# ------------------------------------------------------------------------------
# helpers
# ------------------------------------------------------------------------------
compose_running() { # compose_running SERVICE...
    local ids
    ids="$(docker compose ps --quiet "$@" 2>/dev/null || true)"
    [ -n "$ids" ]
}

dev_stack_ready() {
    local count
    count="$(docker compose ps --quiet cc-pg cc-mgmt cc-control cc-web 2>/dev/null | grep -c . || true)"
    [ "$count" -eq 4 ] || return 1
    curl -fsS -o /dev/null --max-time 3 "$MGMT_URL/actuator/health/readiness" 2>/dev/null || return 1
    curl -fsS -o /dev/null --max-time 3 "$CONTROL_URL/actuator/health/readiness" 2>/dev/null || return 1
    curl -fsS -o /dev/null --max-time 3 "$WEB_URL/healthz" 2>/dev/null || return 1
    return 0
}

cluster_exists() {
    k3d cluster list --no-headers 2>/dev/null | awk '{print $1}' | grep -qx "$CLUSTER"
}

build_agent_image() {
    local dockerfile="$REPO_ROOT/Dockerfile.agent"
    [ -f "$dockerfile" ] \
        || fail "missing $dockerfile (the E10 agent image Dockerfile); build command is documented in CONTRIBUTING.md"
    log "building $PROBE_AGENT_IMAGE from $dockerfile"
    docker build -f "$dockerfile" -t "$PROBE_AGENT_IMAGE" "$REPO_ROOT" \
        || fail "agent image build failed; re-run 'make -C control-center' targets or see CONTRIBUTING.md"
}

agent_image_exists() {
    docker image inspect "$PROBE_AGENT_IMAGE" >/dev/null 2>&1
}

# Build (or reuse) the agent image. Pure docker build: it needs no cluster, so the
# train0 profile runs it before k3d-up.sh. Building only inside ensure_agent_pod used
# to mean that any k3d-up.sh failure skipped --build entirely and left the previous
# agent image (proto v1) serving while the control plane already spoke v2.
prepare_agent_image() {
    if [ "$AGENT_IMAGE_PREPARED" = 1 ]; then
        return 0
    fi
    if [ "$BUILD" = 1 ] || ! agent_image_exists; then
        build_agent_image
    else
        log "reusing existing image $PROBE_AGENT_IMAGE (use --build to rebuild)"
    fi
    AGENT_IMAGE_PREPARED=1
}

# verify_agent_image -- compare the image k3d imported with the image the Pod runs.
# `k3d image import` cannot update a Pod that keeps running, so without this check a
# stale agent image silently survives until chain-check.sh fails much later.
verify_agent_image() {
    local want got
    want="$(docker image inspect --format '{{.Id}}' "$PROBE_AGENT_IMAGE" 2>/dev/null || true)"
    got="$(kubectl -n "$AGENT_NS" get pod "$AGENT_POD" \
        -o jsonpath='{.status.containerStatuses[0].imageID}' 2>/dev/null || true)"
    # containerd/kubelet may report the ID with a runtime prefix.
    got="${got#docker://}"
    got="${got#containerd://}"
    if [ -z "$want" ]; then
        warn "cannot read the local image ID of $PROBE_AGENT_IMAGE; skipping the image check"
        return 0
    fi
    if [ "$want" = "$got" ]; then
        ok "pod/$AGENT_POD runs image $want"
        return 0
    fi
    warn "pod/$AGENT_POD runs ${got:-<no imageID>} but $PROBE_AGENT_IMAGE is $want;" \
        "the previous agent image may still be running (proto v1), so recreate the Pod:" \
        "kubectl -n $AGENT_NS delete pod $AGENT_POD"
}

# The agent identity is the client certificate CN (agent_id) plus the SHA-256 of
# the DER certificate (cert_fingerprint); AgentIdentityInterceptor compares both.
openssl_x509() {
    if command -v openssl >/dev/null 2>&1; then
        openssl "$@"
    else
        # dev-certs.sh already pulls this image for its own openssl runs.
        docker run --rm -v "$TLS_DIR:/tls:ro" --entrypoint openssl "$CERTS_IMAGE" "$@"
    fi
}

agent_certificate_identity() {
    local subject fingerprint
    subject="$(openssl_x509 x509 -in "$AGENT_CERT" -noout -subject 2>/dev/null | sed 's/.*CN *= *//')"
    fingerprint="$(openssl_x509 x509 -in "$AGENT_CERT" -outform der 2>/dev/null | sha256sum | awk '{print $1}')"
    [ -n "$subject" ] && [ -n "$fingerprint" ] || return 1
    printf '%s %s\n' "$subject" "$fingerprint"
}

psql_control() { # psql_control SQL -- text output, one value per line
    if [ "$PROFILE" = "train0" ]; then
        kubectl -n "$PG_NAMESPACE" exec -i "statefulset/$PG_STATEFULSET" -- \
            psql -U "$PG_USER" -d "$PG_DB" -tA -v ON_ERROR_STOP=1 -c "$1"
    else
        # dev: the database runs as a compose service (projects are namespaced by
        # compose, so address it by service name, not container name).
        docker compose exec -T cc-pg \
            psql -U "$PG_USER" -d "$PG_DB" -tA -v ON_ERROR_STOP=1 -c "$1"
    fi
}

# Enrollment: write/refresh control.agent so the Pod's certificate is accepted.
# Idempotent, and re-running it after --new-certs re-pins the new fingerprint.
enroll_agent_identity() {
    local identity agent_id fingerprint
    [ -f "$AGENT_CERT" ] || fail "missing $AGENT_CERT; run 'bash scripts/dev-certs.sh' first"
    identity="$(agent_certificate_identity)" \
        || fail "cannot read the agent identity from $AGENT_CERT (openssl + sha256sum required)"
    agent_id="${identity%% *}"
    fingerprint="${identity##* }"
    log "enrolling agent identity '$agent_id' (certificate CN; no enrollment API yet, see E10 review §3)"
    psql_control "insert into control.agent (agent_id, cert_fingerprint, status)
                  values ('$agent_id', '$fingerprint', 'active')
                  on conflict (agent_id) do update
                    set cert_fingerprint = excluded.cert_fingerprint, status = 'active';" >/dev/null \
        || fail "could not enroll $agent_id in control.agent; is the control-plane database reachable (bash scripts/env-check.sh --profile train0)?"
    ok "agent identity enrolled: agent_id=$agent_id cert_fingerprint=$fingerprint"
}

# ------------------------------------------------------------------------------
# dev profile
# ------------------------------------------------------------------------------
start_dev_agent_host_network() {
    local iface="${AGENT_IFACE:-lo}"
    [ -f "$TLS_DIR/client.crt" ] \
        || fail "missing $TLS_DIR/client.crt; run 'bash scripts/dev-certs.sh' (or env-up.sh --new-certs) first"
    prepare_agent_image
    # A-1 runs the same mTLS agent as train0, so the control plane must already
    # accept its certificate; enrollment is env-up's job until there is an API.
    enroll_agent_identity
    log "replacing any previous $DEV_AGENT_CONTAINER"
    docker rm -f "$DEV_AGENT_CONTAINER" >/dev/null 2>&1 || true
    log "starting the A-1 host-network agent on interface $iface (escape hatch, not the default)"
    # The container sees /tls/... paths in -v/-e; Git Bash would rewrite those to
    # D:/..., so keep them verbatim and convert only the host half of -v.
    MSYS2_ARG_CONV_EXCL='*' docker run -d --name "$DEV_AGENT_CONTAINER" --network host --privileged \
        --restart unless-stopped \
        -v "$(winpath "$TLS_DIR"):/tls:ro" \
        -e PROBE_AGENT_CONTROL_ENDPOINT="https://127.0.0.1:9090" \
        -e PROBE_AGENT_CA=/tls/ca.crt \
        -e PROBE_AGENT_CERT=/tls/client.crt \
        -e PROBE_AGENT_KEY=/tls/client.key \
        -e PROBE_AGENT_MACHINE_ID="$MACHINE_ID" \
        -e PROBE_AGENT_IFACE="$iface" \
        -e PROBE_AGENT_STATE_DIR=/tmp/probe-agent \
        -e PROBE_AGENT_WINDOW_MS=1000 \
        -e PROBE_AGENT_GRACE_MS=200 \
        -e PROBE_AGENT_FLUSH_MS=100 \
        -e PROBE_AGENT_SCAN_MS=50 \
        "$PROBE_AGENT_IMAGE" \
        || fail "docker run for $DEV_AGENT_CONTAINER failed; inspect: docker logs $DEV_AGENT_CONTAINER"
    ok "dev agent running as $DEV_AGENT_CONTAINER (logs: docker logs -f $DEV_AGENT_CONTAINER)"
}

profile_dev() {
    local rotated=0
    if [ "$NEW_CERTS" = 1 ]; then
        log "rotating the development PKI (decision D9: --new-certs only)"
        bash "$SCRIPT_DIR/dev-certs.sh" --force
        rotated=1
    fi
    if [ "$WIPE" = 1 ]; then
        log "wiping the compose database volume (decision D9: --wipe only)"
        bash "$SCRIPT_DIR/down.sh" --wipe
    fi
    if [ "$WIPE" = 1 ] || [ "$BUILD" = 1 ] || ! dev_stack_ready; then
        log "starting the compose stack"
        bash "$SCRIPT_DIR/up.sh"
    else
        ok "compose stack already healthy; skipping up.sh (use --build to rebuild)"
    fi
    if [ "$rotated" = 1 ] && compose_running cc-control; then
        # A rotated certificate only appears inside the container on restart:
        # `docker compose up -d` does not recreate a container for a file change
        # in a bind mount, so cc-control would keep serving the old PEM.
        log "restarting cc-control so it reloads the rotated certificate"
        docker compose restart cc-control >/dev/null
        wait_http "$CONTROL_URL/actuator/health/readiness" 120 \
            || fail "cc-control did not become ready after the certificate rotation; inspect: docker compose logs cc-control"
    fi

    local agent_status="not requested (dev default is A-3: no privileged agent)"
    if [ "$AGENT" = 1 ] && [ "$HOST_NETWORK" = 1 ]; then
        start_dev_agent_host_network
        agent_status="running as $DEV_AGENT_CONTAINER (A-1 host-network escape hatch)"
    elif [ "$AGENT" = 1 ]; then
        log "--agent on the dev profile is a no-op: option A-3 keeps the agent out of compose"
        warn "run 'bash scripts/env-up.sh --profile dev --agent --host-network' for the A-1 escape hatch,"
        warn "or use 'bash scripts/env-up.sh --profile train0 --agent' for the Pod-based agent"
        agent_status="skipped (A-3; pass --host-network for A-1)"
    else
        log "no agent requested (dev profile); pass --agent --host-network for the A-1 escape hatch"
    fi

    cat <<EOF

  profile        dev (compose)
  SPA            $WEB_URL
  mgmt API       $MGMT_URL/api/health
  control        $CONTROL_URL/api/health   (host loopback only)
  postgres       127.0.0.1:${PG_PORT}
  TLS dir        $TLS_DIR
  agent          $agent_status
  next           bash scripts/env-check.sh --profile dev
                 bash scripts/smoke.sh
EOF
}

# ------------------------------------------------------------------------------
# train0 profile
# ------------------------------------------------------------------------------
wipe_cluster_pg() {
    if ! cluster_exists; then
        log "--wipe: no cluster $CLUSTER yet, nothing to wipe"
        return
    fi
    if ! kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER"; then
        warn "--wipe: kubectl context is not k3d-$CLUSTER; skipping the in-cluster data wipe"
        return
    fi
    log "wiping the in-cluster postgres data (statefulset cc-pg + PVC data-cc-pg-0)"
    # Deleting the StatefulSet and its claim is the cluster-side equivalent of
    # `docker compose down -v`: 20-pg.yaml is re-applied by k3d-up.sh afterwards.
    kubectl -n cc-train0 delete statefulset cc-pg --ignore-not-found --wait=true --timeout=120s >/dev/null \
        || warn "could not delete statefulset/cc-pg cleanly"
    kubectl -n cc-train0 delete pvc data-cc-pg-0 --ignore-not-found --timeout=60s >/dev/null \
        || warn "could not delete pvc/data-cc-pg-0 cleanly"
}

ensure_agent_pod() {
    [ -f "$AGENT_POD_MANIFEST" ] \
        || fail "missing $AGENT_POD_MANIFEST; the privileged agent Pod is part of E10"
    # profile_train0 already built it before k3d-up.sh, so this is a no-op there; it
    # still covers a direct call or a missing image.
    prepare_agent_image

    log "importing $PROBE_AGENT_IMAGE into $CLUSTER"
    k3d image import -c "$CLUSTER" "$PROBE_AGENT_IMAGE" \
        || fail "k3d image import failed; check: k3d image list -c $CLUSTER"

    enroll_agent_identity

    local pod_state=absent
    if kubectl -n "$AGENT_NS" get pod "$AGENT_POD" >/dev/null 2>&1; then
        if [ "$BUILD" = 0 ] \
            && kubectl -n "$AGENT_NS" wait --for=condition=Ready "pod/$AGENT_POD" --timeout=5s >/dev/null 2>&1; then
            pod_state=ready
        else
            pod_state=stale
            log "recreating pod/$AGENT_POD (image rebuilt or Pod not Ready)"
            kubectl -n "$AGENT_NS" delete pod "$AGENT_POD" --ignore-not-found --wait=true --timeout=120s >/dev/null
        fi
    fi
    if [ "$pod_state" = ready ]; then
        ok "pod/$AGENT_POD already Ready; skipping apply (use --build to recreate)"
    else
        log "applying $AGENT_POD_MANIFEST"
        kubectl apply -f "$AGENT_POD_MANIFEST"
        kubectl -n "$AGENT_NS" wait --for=condition=Ready "pod/$AGENT_POD" --timeout=180s \
            || fail "pod/$AGENT_POD did not become Ready; inspect: bash scripts/chain-faildump.sh"
        ok "pod/$AGENT_POD is Ready"
    fi

    # Checked after the import + rollout, when the Pod's imageID is meaningful.
    verify_agent_image
}

profile_train0() {
    if [ "$HOST_NETWORK" = 1 ]; then
        warn "--host-network only applies to the dev profile; ignoring it on train0"
    fi
    if compose_running cc-web; then
        log "stopping the compose stack first (both stacks publish host port 8080)"
    fi
    bash "$SCRIPT_DIR/down.sh"
    if [ "$NEW_CERTS" = 1 ]; then
        log "rotating the development PKI (decision D9: --new-certs only)"
        bash "$SCRIPT_DIR/dev-certs.sh" --force
    fi
    if [ "$WIPE" = 1 ]; then
        wipe_cluster_pg
    fi
    if [ "$AGENT" = 1 ]; then
        # Build before k3d-up.sh: the build only needs docker, never the cluster, and
        # building afterwards meant a k3d-up.sh failure silently skipped --build.
        prepare_agent_image
    fi
    log "bringing up the k3d environment"
    bash "$SCRIPT_DIR/k3d-up.sh"

    local agent_status="not requested (add --agent to apply the probe-agent Pod)"
    if [ "$AGENT" = 1 ]; then
        ensure_agent_pod
        agent_status="probe-agent Pod Ready in namespace $AGENT_NS"
    fi

    cat <<EOF

  profile        train0 (k3d cluster $CLUSTER)
  ingress        http://127.0.0.1:8080   (SPA + /api)
  kube API       127.0.0.1:6550
  namespaces     cc-train0 (control plane), cc-agents (agent boundary)
  TLS dir        $TLS_DIR
  agent          $agent_status
  next           bash scripts/env-check.sh --profile train0
                 bash scripts/chain-check.sh
EOF
}

# ------------------------------------------------------------------------------
case "$PROFILE" in
    dev) profile_dev ;;
    train0) profile_train0 ;;
esac
