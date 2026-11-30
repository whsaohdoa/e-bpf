#!/usr/bin/env bash
# Tear an E10 environment down and prove nothing was left behind (design §3.4).
#
#   dev     scripts/down.sh (compose), plus the A-1 host-network agent container
#           when it was started by `env-up.sh --agent --host-network`
#   train0  delete leftover pods in cc-agents, then scripts/k3d-down.sh; the
#           cluster removal also removes its network and volumes
#
# --wipe is passed through to down.sh (compose volumes). On train0 it is not
# needed: removing the cluster removes every cluster volume, so the flag is
# accepted but only reported. --new-certs rotates the development PKI after the
# teardown, independently of --wipe (decision D9); the next env-up.sh republishes
# the secrets / remounts the certificate.
#
# Usage: env-down.sh [--profile dev|train0] [--wipe] [--new-certs] [--help]
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
AGENT_NS="${CC_AGENT_NS:-cc-agents}"
DEV_AGENT_CONTAINER="${CC_DEV_AGENT_CONTAINER:-probe-agent-dev}"

PROFILE=dev
WIPE=0
NEW_CERTS=0

usage() {
    cat <<'EOF'
Usage: env-down.sh [--profile dev|train0] [--wipe] [--new-certs] [--help]

Stop the selected E10 environment and assert it left no residue.

  --profile dev|train0  dev = compose stack (default), train0 = k3d cluster
  --wipe                dev: also delete the compose data volume (--wipe of down.sh)
  --new-certs           rotate the development PKI after the teardown (independent
                        of --wipe; the next env-up.sh picks the new material up)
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
        --wipe)
            WIPE=1
            shift
            ;;
        --new-certs)
            NEW_CERTS=1
            shift
            ;;
        *)
            printf 'env-down: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$PROFILE" in
    dev | train0) ;;
    *) fail "unknown profile '$PROFILE'; expected dev or train0" ;;
esac

# Collect every residue finding instead of stopping at the first one.
residue() { warn "RESIDUE $*"; RESIDUE=$((RESIDUE + 1)); }
RESIDUE=0

profile_dev() {
    if [ "$WIPE" = 1 ]; then
        bash "$SCRIPT_DIR/down.sh" --wipe
    else
        bash "$SCRIPT_DIR/down.sh"
    fi
    if docker ps -a --format '{{.Names}}' 2>/dev/null | grep -qx "$DEV_AGENT_CONTAINER"; then
        log "removing the A-1 host-network agent container $DEV_AGENT_CONTAINER"
        docker rm -f "$DEV_AGENT_CONTAINER" >/dev/null 2>&1 || warn "could not remove $DEV_AGENT_CONTAINER"
    fi
    local rotated=0
    if [ "$NEW_CERTS" = 1 ]; then
        log "rotating the development PKI (decision D9: --new-certs only)"
        bash "$SCRIPT_DIR/dev-certs.sh" --force
        rotated=1
    fi

    local remaining
    remaining="$(docker compose ps --all --quiet 2>/dev/null | grep -c . || true)"
    if [ "$remaining" -eq 0 ]; then
        ok "no compose containers left"
    else
        residue "compose project still has $remaining container(s)"
    fi
    local names
    names="$(docker ps -a --format '{{.Names}}' 2>/dev/null | grep -E '^cc-' || true)"
    if [ -z "$names" ]; then
        ok "docker ps -a has no cc-* containers"
    else
        residue "cc-* containers still present: $(printf '%s' "$names" | tr '\n' ' ')"
    fi

    cat <<EOF

  profile        dev (compose down)
  data           $([ "$WIPE" = 1 ] && echo "volume deleted (--wipe)" || echo "volume kept")
  TLS dir        ${CC_TLS_DIR:-$ROOT/.tmp/tls}$([ "$rotated" = 1 ] && echo " (rotated)" || echo "")
  next           bash scripts/env-up.sh --profile dev
EOF
}

cluster_exists() {
    command -v k3d >/dev/null 2>&1 || return 1
    k3d cluster list --no-headers 2>/dev/null | awk '{print $1}' | grep -qx "$CLUSTER"
}

profile_train0() {
    if [ "$WIPE" = 1 ]; then
        log "--wipe: removing the cluster also removes its volumes, so everything is wiped"
    fi
    # Temporary probe pods (k3d-agent-check.sh) disappear with the cluster, but
    # delete them first so a failed k3d-down still leaves the namespace clean.
    if cluster_exists; then
        if kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER"; then
            log "deleting leftover pods in namespace $AGENT_NS"
            kubectl -n "$AGENT_NS" delete pod --all --ignore-not-found --wait=false >/dev/null 2>&1 \
                || warn "could not delete pods in $AGENT_NS"
        else
            warn "kubectl context is not k3d-$CLUSTER; skipping the cc-agents cleanup"
        fi
    fi

    bash "$SCRIPT_DIR/k3d-down.sh"

    local rotated=0
    if [ "$NEW_CERTS" = 1 ]; then
        log "rotating the development PKI (decision D9: --new-certs only)"
        bash "$SCRIPT_DIR/dev-certs.sh" --force
        rotated=1
    fi

    if cluster_exists; then
        residue "k3d cluster $CLUSTER still exists"
    else
        ok "k3d cluster $CLUSTER is gone"
    fi
    if kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER"; then
        residue "kubectl context k3d-$CLUSTER still exists"
    else
        ok "kubectl context k3d-$CLUSTER is gone"
    fi
    local names
    names="$(docker ps -a --format '{{.Names}}' 2>/dev/null | grep -E '^cc-' || true)"
    if [ -z "$names" ]; then
        ok "docker ps -a has no cc-* containers"
    else
        residue "cc-* containers still present: $(printf '%s' "$names" | tr '\n' ' ')"
    fi

    cat <<EOF

  profile        train0 (k3d cluster deleted)
  data           cluster volumes removed with the cluster
  TLS dir        ${CC_TLS_DIR:-$ROOT/.tmp/tls}$([ "$rotated" = 1 ] && echo " (rotated)" || echo "")
  next           bash scripts/env-up.sh --profile train0 --agent
EOF
}

case "$PROFILE" in
    dev) profile_dev ;;
    train0) profile_train0 ;;
esac

printf '\n'
if [ "$RESIDUE" -eq 0 ]; then
    ok "env-down PASS (profile $PROFILE): no residue"
    exit 0
fi
fail "env-down found $RESIDUE residue item(s) for profile $PROFILE; see the RESIDUE lines above"
