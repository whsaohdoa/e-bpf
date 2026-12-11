#!/usr/bin/env bash
# E8 acceptance: prove the k3d agent wiring (namespace + TLS secret + netpol).
#
# Run after `bash scripts/k3d-up.sh`. The checks run inside the cluster with
# short-lived probe pods, because host-side curl says nothing about the
# namespace boundary:
#
#   1. the cc-agents namespace carries the selector label and both secrets exist
#   2. cc-control mounted the server certificate, key and CA at /etc/cc/tls
#   3. a pod in cc-agents completes a mutual-TLS handshake on cc-control:9090
#   4. the same namespace cannot reach the management port 8080
#   5. a pod outside cc-agents cannot reach the gRPC port 9090
#
# The probe image is the postgres image (cc-pg:17): k3d-up.sh already imported it
# and it ships openssl, bash and coreutils' timeout, so nothing extra is pulled.
set -euo pipefail
source "$(dirname "$0")/lib.sh"

CLUSTER="${CC_K3D_CLUSTER:-cc-train0}"
CONTROL_NS=cc-train0
AGENT_NS=cc-agents
OUTSIDER_NS=default
CHECK_IMAGE="${CC_AGENT_CHECK_IMAGE:-cc-pg:17}"
CONTROL_FQDN="cc-control.$CONTROL_NS.svc.cluster.local"
AGENT_POD=e8-agent-probe
OUTSIDER_POD=e8-outsider-probe

kubectl config current-context 2>/dev/null | grep -qx "k3d-$CLUSTER" \
    || fail "kubectl context is not k3d-$CLUSTER; run 'bash scripts/k3d-up.sh' first"
kubectl -n "$CONTROL_NS" get deploy cc-control >/dev/null 2>&1 \
    || fail "cc-control is not deployed; run 'bash scripts/k3d-up.sh' first"

cleanup() {
    kubectl -n "$AGENT_NS" delete pod "$AGENT_POD" --ignore-not-found --wait=false >/dev/null 2>&1 || true
    kubectl -n "$OUTSIDER_NS" delete pod "$OUTSIDER_POD" --ignore-not-found --wait=false >/dev/null 2>&1 || true
}
trap cleanup EXIT

# probe_pod NS NAME [CLIENT_SECRET] -- sleep container; mounts the secret at /tls when given.
probe_pod() {
    local ns=$1 name=$2 secret=${3:-}
    if [ -n "$secret" ]; then
        kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name
  namespace: $ns
spec:
  restartPolicy: Never
  containers:
    - name: probe
      image: $CHECK_IMAGE
      command: ["sleep", "3600"]
      volumeMounts:
        - name: tls
          mountPath: /tls
          readOnly: true
  volumes:
    - name: tls
      secret:
        secretName: $secret
EOF
    else
        kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name
  namespace: $ns
spec:
  restartPolicy: Never
  containers:
    - name: probe
      image: $CHECK_IMAGE
      command: ["sleep", "3600"]
EOF
    fi
    kubectl -n "$ns" wait --for=condition=Ready "pod/$name" --timeout=90s >/dev/null
}

# --- 1. boundary objects exist --------------------------------------------------
kubectl get namespace "$AGENT_NS" -o jsonpath='{.metadata.labels.cc-train0\.io/plane}' \
    | grep -qx agents \
    || fail "namespace/$AGENT_NS is missing label cc-train0.io/plane=agents"
kubectl -n "$CONTROL_NS" get secret control-plane-tls >/dev/null \
    || fail "missing secret $CONTROL_NS/control-plane-tls; run scripts/k3d-certs.sh"
kubectl -n "$AGENT_NS" get secret agent-tls >/dev/null \
    || fail "missing secret $AGENT_NS/agent-tls; run scripts/k3d-certs.sh"
ok "namespace/$AGENT_NS labelled and both TLS secrets exist"

# --- 2. cc-control actually mounted the server PEM ------------------------------
kubectl -n "$CONTROL_NS" exec deploy/cc-control -- sh -c \
    'test -s /etc/cc/tls/server.crt && test -s /etc/cc/tls/server.key && test -s /etc/cc/tls/ca.crt' \
    || fail "cc-control did not mount control-plane-tls at /etc/cc/tls"
ok "cc-control mounted server.crt/server.key/ca.crt"

# --- 3. agent namespace -> 9090 verified mTLS handshake -------------------------
probe_pod "$AGENT_NS" "$AGENT_POD" agent-tls
HANDSHAKE="openssl s_client -connect $CONTROL_FQDN:9090 -servername $CONTROL_FQDN \
-CAfile /tls/ca.crt -cert /tls/client.crt -key /tls/client.key \
-alpn h2 -verify_hostname $CONTROL_FQDN -verify_return_error -brief </dev/null"
if out=$(kubectl -n "$AGENT_NS" exec "$AGENT_POD" -- bash -c "$HANDSHAKE" 2>&1); then
    ok "agent namespace reaches cc-control:9090 with a verified mTLS handshake"
else
    printf '%s\n' "$out" >&2
    fail "mTLS handshake from $AGENT_NS on 9090 failed (output above)"
fi

# --- 4. agent namespace -> 8080 is denied --------------------------------------
if kubectl -n "$AGENT_NS" exec "$AGENT_POD" -- timeout 3 bash -c \
        "exec 3<>/dev/tcp/$CONTROL_FQDN/8080" >/dev/null 2>&1; then
    fail "management port 8080 is reachable from $AGENT_NS"
fi
ok "management port 8080 is denied from $AGENT_NS"

# --- 5. outside cc-agents -> 9090 is denied ------------------------------------
probe_pod "$OUTSIDER_NS" "$OUTSIDER_POD"
kubectl -n "$OUTSIDER_NS" exec "$OUTSIDER_POD" -- timeout 3 getent hosts "$CONTROL_FQDN" >/dev/null \
    || fail "DNS for $CONTROL_FQDN does not resolve in $OUTSIDER_NS; the 9090 denial cannot be attributed to netpol"
if kubectl -n "$OUTSIDER_NS" exec "$OUTSIDER_POD" -- timeout 3 bash -c \
        "exec 3<>/dev/tcp/$CONTROL_FQDN/9090" >/dev/null 2>&1; then
    fail "gRPC port 9090 is reachable from $OUTSIDER_NS"
fi
ok "gRPC port 9090 is denied outside $AGENT_NS"

# --- 6. E10 application-level reporting (optional, after E8 is green) -----------
# The privileged probe-agent Pod is started by env-up.sh --profile train0 --agent.
# When it is absent this is a skip, not a failure: the E8 boundary must stay
# runnable on its own (the E8 acceptance predates the agent Pod).
CHAIN_AGENT_NS=cc-agents
CHAIN_AGENT_POD=probe-agent
if kubectl -n "$CHAIN_AGENT_NS" get pod "$CHAIN_AGENT_POD" >/dev/null 2>&1 \
    && kubectl -n "$CHAIN_AGENT_NS" wait --for=condition=Ready "pod/$CHAIN_AGENT_POD" --timeout=10s >/dev/null 2>&1; then
    log "running the full-chain application check (pod/$CHAIN_AGENT_POD is Ready)"
    bash "$ROOT/scripts/chain-check.sh" \
        || fail "chain-check failed: pod/$CHAIN_AGENT_POD is not reporting windows/samples to the control plane"
    ok "probe-agent reports windows, reports and samples to the control plane"
else
    log "SKIP chain-check (probe-agent pod not running)"
fi

ok "E8 wiring verified: one-way mTLS channel, management port and other namespaces closed"
