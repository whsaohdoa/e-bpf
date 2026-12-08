#!/usr/bin/env bash
# Preflight gate for the breaking report v2 migration (control-015-report-v2).
#
#   bash scripts/preflight-report-v2.sh
#
# plan-proto-v2.md §2.3/§11: v2 has no v1 compatibility, so the cutover destroys the report
# tables. This script only *proves* the preconditions and prints the evidence; it never deletes
# anything. Both checks must hold:
#   1. no agent is enrolled or has reported (`control.agent` empty),
#   2. the three report tables are empty (`report`, `report_window`, `report_sample`).
# Any non-empty table stops the run so a human takes a snapshot and decides explicitly.
#
# Point it at another database with CC_PREFLIGHT_CONTAINER=<container> (and optionally
# CC_PREFLIGHT_USER); without a container name it uses the compose `cc-pg` service.
set -euo pipefail
source "$(dirname "$0")/lib.sh"

container="${CC_PREFLIGHT_CONTAINER:-}"
user="${CC_PREFLIGHT_USER:-cc_migrator}"
db=control

run_sql() {
    if [ -n "$container" ]; then
        docker exec "$container" psql -U "$user" -d "$db" -tAc "$1"
    else
        docker compose exec -T cc-pg psql -U "$user" -d "$db" -tAc "$1"
    fi
}

# A table that does not exist yet (fresh initdb) counts as empty: there is nothing to lose.
count_rows() {
    local table=$1 exists
    exists="$(run_sql "select to_regclass('control.$table') is not null")"
    if [ "$exists" != "t" ]; then
        printf '0\n'
        return
    fi
    run_sql "select count(*) from control.$table"
}

log "preflight: control database must have no agents and no report rows"
total=0
for table in agent report report_window report_sample; do
    rows="$(count_rows "$table")"
    printf '    control.%-14s %s\n' "$table" "$rows"
    total=$((total + rows))
done

if [ "$total" -ne 0 ]; then
    fail "preflight failed: $total row(s) present; v2 cutover would destroy them.
     Take a snapshot, confirm the rows are disposable, then truncate explicitly:
       TRUNCATE control.report, control.report_sample, control.report_window;
       DELETE FROM control.agent;  -- only after the snapshot and the manual decision
     Do NOT let a migration changeset clear these tables."
fi

ok "preflight passed: no agents, no reports; safe to cut over and run control-015-report-v2"
