#!/usr/bin/env bash
# Coverage report for the host crates, with an optional line-coverage gate.
#
# probe-ebpf is deliberately not covered: it is #![no_std] #![no_main] and only
# builds for a bpf target, so it cannot be instrumented for a host test run.
# The process wiring is excluded by filename: `main.rs` is a three-line shell and
# `app.rs` holds the aya/tokio setup that a host test cannot exercise, so keeping
# them would drown the ratio. Everything they call lives in `pipeline`, `ports`,
# `aggregate` and `sink`, which the L0 and L2 layers do cover.
#
# The eBPF object itself is built *before* instrumentation and handed to
# probe/build.rs through PROBE_EBPF_PREBUILT: aya-build drives a nested
# `cargo build --target bpfel-unknown-none`, and instrumenting that target fails
# with `E0463: can't find crate for profiler_builtins` because it has no
# profiler runtime.
#
# Where the object comes from is a contract, not a guess. `cargo xtask bpf` always
# writes `target/bpfel-unknown-none/debug/probe`. The copy under
# `target/<profile>/build/probe-*/out/probe` is only a side effect of
# probe/build.rs: cargo tracks what a build script *outputs* to cargo, not the
# files it writes into OUT_DIR, so a probe unit can be "fresh" while that object
# is gone. That is exactly how the cold-cache CI run failed: the glob came back
# empty at coverage time and a `cargo build` fallback cannot repair it (cargo
# replays the cached build-script run instead of re-running it). So the
# aya-build copy is only the fast path; the xtask artifact is the fallback.
#
# The gate is opt-in. Most upstream Rust projects (aya, libbpf-rs, nextest) do
# not gate coverage at all; they publish the report. Set COVERAGE_MIN_LINES once
# you know what the real baseline is, e.g. 55.
#
# Knobs:
#   COVERAGE_MIN_LINES   if non-empty, fail when line coverage is below this
#   COVERAGE_LCOV        lcov output path (default target/lcov.info)
set -euo pipefail

find_ebpf_object() {
    # Fast path: an earlier step (clippy, nextest, doc tests) already ran
    # probe/build.rs, which copies the uninstrumented object into its OUT_DIR.
    # Take the newest one if several stale build dirs exist.
    ls -t target/debug/build/probe-*/out/probe target/release/build/probe-*/out/probe \
        2>/dev/null | head -n1 || true
}

ebpf_object="$(find_ebpf_object)"
if [ -z "${ebpf_object}" ]; then
    printf '[coverage] no aya-build eBPF object under target/*/build/probe-*/out/, running `cargo xtask bpf`\n'
    if ! cargo xtask bpf; then
        echo "error: 'cargo xtask bpf' failed; coverage needs the uninstrumented eBPF object" >&2
        exit 1
    fi
    ebpf_object="${PWD}/target/bpfel-unknown-none/debug/probe"
fi
if [ ! -f "${ebpf_object}" ]; then
    echo "error: could not find the eBPF object" >&2
    echo "  expected one of:" >&2
    echo "    target/debug|release/build/probe-*/out/probe   (probe/build.rs copy)" >&2
    echo "    target/bpfel-unknown-none/debug/probe          (cargo xtask bpf)" >&2
    echo "  candidates under target/:" >&2
    find target -path '*build*' -name probe -type f 2>/dev/null | head -n 20 >&2 || true
    echo "  hint: `cargo xtask bpf` must produce target/bpfel-unknown-none/debug/probe" >&2
    exit 1
fi
# Absolute path: the build script of the probe crate runs with its crate
# directory as CWD, so a relative path would be resolved against probe/.
case "${ebpf_object}" in
    /*) ;;
    *) ebpf_object="$(cd "$(dirname "${ebpf_object}")" && pwd)/$(basename "${ebpf_object}")" ;;
esac
printf '[coverage] eBPF object: %s\n' "${ebpf_object}"

args=(
    -p probe
    -p probe-common
    --ignore-filename-regex '(^|/)(main|app)\.rs$'
    --lcov
    --output-path "${COVERAGE_LCOV:-target/lcov.info}"
)

if [ -n "${COVERAGE_MIN_LINES:-}" ]; then
    args+=(--fail-under-lines "${COVERAGE_MIN_LINES}")
    printf '[coverage] gate on: line coverage must be >= %s%%\n' "${COVERAGE_MIN_LINES}"
else
    printf '[coverage] gate off: COVERAGE_MIN_LINES is empty, report only\n'
fi

PROBE_EBPF_PREBUILT="${ebpf_object}" exec cargo llvm-cov "${args[@]}"
