#!/usr/bin/env bash
# Shared helpers for every script. Sourced, never executed.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

WEB_URL="${CC_WEB_URL:-http://127.0.0.1:8080}"
MGMT_URL="${CC_MGMT_URL:-http://127.0.0.1:8081}"
CONTROL_URL="${CC_CONTROL_URL:-http://127.0.0.1:8082}"
PG_PORT="${CC_PG_PORT:-55432}"
COMPOSE_NET="${CC_COMPOSE_NET:-cc-train0_default}"

log()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mWARN\033[0m %s\n' "$*"; }
fail() { printf '\033[1;31mFAIL\033[0m %s\n' "$*" >&2; exit 1; }
ok()   { printf '\033[1;32mOK\033[0m %s\n' "$*"; }

# winpath PATH -- a host path in the form docker expects (D:/... on Windows).
# Docker arguments on Git Bash are rewritten by MSYS: every value that looks like
# a POSIX absolute path is turned into a Windows one -- including container-side
# paths such as `-w /app`, `--entrypoint /bin/bash`, `-e CA=/tls/ca.crt` and the
# container half of `-v host:container`. Scripts that must hand docker a
# container path therefore opt that one command out of the conversion with
# MSYS2_ARG_CONV_EXCL='*' and pre-convert the host path here. Both are no-ops on
# Linux, where cygpath does not exist.
winpath() {
    if command -v cygpath >/dev/null 2>&1; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

# wait_http URL [tries] -- 1s between attempts, no output on success.
wait_http() {
    local url=$1 tries=${2:-60} i
    for ((i = 1; i <= tries; i++)); do
        if curl -fsS -o /dev/null --max-time 3 "$url" 2>/dev/null; then
            return 0
        fi
        sleep 1
    done
    return 1
}
