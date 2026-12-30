#!/usr/bin/env bash
# Publish two configs to the disposable train0 agent and reconcile its reports with PostgreSQL.
set -euo pipefail
shopt -s inherit_errexit
export MSYS2_ARG_CONV_EXCL='*'

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
source "$SCRIPT_DIR/lib.sh"

AGENT_NS="${CC_AGENT_NS:-cc-agents}"
AGENT_POD="${CC_AGENT_POD:-probe-agent}"
MACHINE_ID="${CC_AGENT_MACHINE_ID:-probe-agent}"
PG_NS="${CC_PG_NS:-cc-train0}"
PG_STS="${CC_PG_STS:-cc-pg}"
CONTROL_NS="${CC_CONTROL_NS:-cc-train0}"
CONTROL_DEPLOY="${CC_CONTROL_DEPLOY:-cc-control}"
BASE="${CC_QUERY_URL:-http://127.0.0.1:8080}/internal/v1"
TIMEOUT="${CC_CONFIG_CHAIN_TIMEOUT:-60}"
COUNT=20

dump_on_failure() {
    local status=$?
    if (( status != 0 )); then
        bash "$SCRIPT_DIR/chain-faildump.sh" >&2 || true
    fi
}
trap dump_on_failure EXIT

db() {
    kubectl -n "$PG_NS" exec -i "statefulset/$PG_STS" -- \
        psql -XqtA -U "${CC_PG_USER:-postgres}" -d "${CC_PG_DB:-control}" -v ON_ERROR_STOP=1 <<<"$1"
}

control() {
    kubectl -n "$CONTROL_NS" exec -i "deploy/$CONTROL_DEPLOY" -- \
        curl --fail-with-body --silent --show-error --max-time 15 "$@"
}

# Send JSON back to PostgreSQL as a hex literal, so data never becomes SQL syntax.
json_sql() {
    local hex
    hex="$(printf '%s' "$1" | od -A n -v -t x1 | tr -d ' \n')"
    printf "convert_from(decode('%s','hex'),'UTF8')::jsonb" "$hex"
}

wait_true() {
    local sql=$1 message=$2 deadline=$((SECONDS + TIMEOUT))
    while [[ "$(db "$sql")" != t ]]; do
        (( SECONDS < deadline )) || fail "$message"
        sleep 1
    done
}

[[ "$MACHINE_ID" =~ ^[A-Za-z0-9._-]+$ ]] || fail "invalid test machine id"
[[ "$TIMEOUT" =~ ^[1-9][0-9]*$ ]] || fail "CC_CONFIG_CHAIN_TIMEOUT must be a positive integer"
kubectl -n "$AGENT_NS" wait --for=condition=Ready "pod/$AGENT_POD" --timeout="${TIMEOUT}s"
wait_true "select count(*) = 1 from control.agent where machine_id = '$MACHINE_ID' and status = 'active'" \
    "expected exactly one registered active agent for $MACHINE_ID"
AGENT_ID="$(db "select agent_id from control.agent where machine_id = '$MACHINE_ID' and status = 'active'")"
[[ "$AGENT_ID" =~ ^[A-Za-z0-9._-]+$ ]] || fail "invalid test agent id"
GROUP_ID="chain-config-$AGENT_ID"

# Keep the test agent in a dedicated group across runs. Refuse to reassign an agent
# that already belongs to a different group.
bound="$(db "update control.agent set group_id = '$GROUP_ID'
    where agent_id = '$AGENT_ID' and (group_id is null or group_id = '$GROUP_ID')
      and not exists (select 1 from control.agent where group_id = '$GROUP_ID' and agent_id <> '$AGENT_ID')
    returning group_id")"
[[ "$bound" == "$GROUP_ID" ]] || fail "use a disposable agent with no group or the dedicated group $GROUP_ID"

publish() {
    local rule_id=$1 action=$2 body
    body="$(control "$BASE/config-versions" -H 'Content-Type: application/json' --data-binary @- <<EOF
{"group_id":"$GROUP_ID","published_by":"chain-config-check","document_textproto":"schema_version: 1 window_ms: 1000 grace_ms: 200 src_prefix_v4: 24 src_prefix_v6: 64 default_action: DEFAULT_ACTION_PASS rules { rule_index: 1 rule_id: \"$rule_id\" priority: 10 enabled: true match { family: FAMILY_IPV4 protocol: L4_PROTOCOL_TCP dst_ports: 80 } action: $action }"}
EOF
)"
    db "with response as (select $(json_sql "$body") as body)
        select cv.version from response join control.config_version cv
          on cv.version = (body->>'version')::int and cv.content_sha256 = body->>'content_sha256'
        where cv.group_id = '$GROUP_ID' and cv.published_by = 'chain-config-check'"
}

check_status() {
    local version=$1 body agrees
    body="$(control --get "$BASE/agents/config-status" --data-urlencode "agent_id=$AGENT_ID")"
    agrees="$(db "with api as (select $(json_sql "$body") as body)
        select coalesce(bool_and(
            body - 'ack' - 'requestId' = jsonb_build_object(
                'agent_id', a.agent_id, 'machine_id', a.machine_id, 'group_id', a.group_id,
                'status', a.status, 'state', 'applied', 'capabilities', a.capabilities,
                'applied_version', a.applied_version, 'desired_version', cv.version)
            and (body->'ack') - 'applied_at' - 'received_at' =
                to_jsonb(ack) - 'agent_id' - 'version' - 'content_sha256' - 'applied_at' - 'received_at'
            and (body->'ack'->>'applied_at')::timestamptz is not distinct from ack.applied_at
            and (body->'ack'->>'received_at')::timestamptz = ack.received_at
            and ack.content_sha256 = cv.content_sha256 and ack.result = 'applied'
            and a.applied_version = $version and cv.version = $version
            and a.capabilities->>'rules_execution' = 'true'
        ), false) from api cross join control.agent a
        join lateral (select version, content_sha256 from control.config_version
                      where group_id = a.group_id order by version desc limit 1) cv on true
        join control.config_ack ack on ack.agent_id = a.agent_id and ack.version = cv.version
        where a.agent_id = '$AGENT_ID'")"
    [[ "$agrees" == t ]] || fail "config status for version $version disagrees with PostgreSQL: $body"
}

send_and_wait() {
    local version=$1 expected_action=$2 after
    wait_true "select exists (select 1 from control.agent a join control.config_ack ack using (agent_id)
        where a.agent_id = '$AGENT_ID' and a.applied_version = $version
          and ack.version = $version and ack.result = 'applied')" "agent did not ACK version $version as applied"
    check_status "$version"
    after="$(db "select greatest(a.reported_cursor, coalesce(max(w.window_id), 0))
        from control.agent a left join control.report_window w using (agent_id)
        where a.agent_id = '$AGENT_ID' group by a.reported_cursor")"

    kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c load -- \
        /usr/local/bin/xtask send --iface veth1b --frames /src/probe/tests/fixtures/frames \
        --count "$COUNT" --only accept >&2
    # Exactly one of the accept fixtures is IPv4 TCP to port 80.
    local scope="from control.report_window w join control.report r using (agent_id, window_id)
        where w.agent_id = '$AGENT_ID' and w.config_version = $version and w.window_id > $after
          and w.window_start is not null and r.family = 4 and r.protocol = 6 and r.dst_port = 80"
    wait_true "select coalesce(sum(r.packets), 0) >= $COUNT $scope" "missing reports for version $version"
    [[ "$(db "select sum(r.packets) = $COUNT and bool_and(r.rule_index = 1 and r.reason = 1
        and r.action = $expected_action) $scope")" == t ]] || fail "unexpected TCP/80 decisions for version $version"
    db "select distinct w.window_id $scope order by w.window_id"
}

check_window() {
    local id=$1 version=$2 rule_id=$3 from to body agrees
    IFS='|' read -r from to <<<"$(db "select
        to_char(window_start at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),
        to_char((window_start + interval '1 microsecond') at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')
        from control.report_window where agent_id = '$AGENT_ID' and window_id = $id")"
    body="$(control --get "$BASE/traffic/window-rules" --data-urlencode "agent_ids=$AGENT_ID" \
        --data-urlencode "from=$from" --data-urlencode "to=$to")"
    agrees="$(db "with api as (
        select item->'window' as header, item->'rule_hits' as hits
        from jsonb_array_elements(($(json_sql "$body"))->'items') item
        where (item->'window'->>'window_id')::bigint = $id
    ), decisions as (
        select r.rule_index, r.action, r.reason, sum(r.packets)::bigint as packets
        from control.report r where r.agent_id = '$AGENT_ID' and r.window_id = $id
        group by r.rule_index, r.action, r.reason
    )
    select count(*) = 1 and coalesce(bool_and(
        header - 'window_start' = to_jsonb(w) - 'received_at' - 'window_start'
        and (header->>'window_start')::timestamptz = w.window_start
        and w.config_version = $version
        and (select jsonb_agg(hit order by hit->>'rule_index', hit->>'action', hit->>'reason')
            from jsonb_array_elements(hits) as hit) =
        (select jsonb_agg(to_jsonb(d) || jsonb_build_object('config_version', w.config_version,
            'rule_id', case when d.rule_index = 1 then '$rule_id' end,
            'group_id', case when d.rule_index = 1 then '$GROUP_ID' end,
            'attribution', case when d.rule_index = 1 then 'matched' else 'no_rule' end)
            order by d.rule_index::text, d.action::text, d.reason::text) from decisions d)
    ), false) from api join control.report_window w on w.agent_id = '$AGENT_ID' and w.window_id = $id")"
    [[ "$agrees" == t ]] || fail "window $id version $version disagrees with PostgreSQL: $body"
    ok "agent=$AGENT_ID window=$id version=$version rule_id=$rule_id PostgreSQL=match"
}

first="$(publish chain-pass ACTION_PASS)"
[[ "$first" =~ ^[1-9][0-9]*$ ]] || fail "first publish did not produce a stored version"
old_windows="$(send_and_wait "$first" 0)"
[[ -n "$old_windows" ]] || fail "no matching windows for version $first"
first_ack="$(db "select to_jsonb(ack) from control.config_ack ack where agent_id = '$AGENT_ID' and version = $first")"
while read -r window_id; do check_window "$window_id" "$first" chain-pass; done <<<"$old_windows"

second="$(publish chain-block ACTION_BLOCK)"
[[ "$second" =~ ^[1-9][0-9]*$ ]] || fail "second publish did not produce a stored version"
(( second > first )) || fail "second publish did not advance the version"
new_windows="$(send_and_wait "$second" 1)"
[[ -n "$new_windows" ]] || fail "no matching windows for version $second"
while read -r window_id; do check_window "$window_id" "$second" chain-block; done <<<"$new_windows"
while read -r window_id; do check_window "$window_id" "$first" chain-pass; done <<<"$old_windows"
[[ "$(db "select to_jsonb(ack) from control.config_ack ack
    where agent_id = '$AGENT_ID' and version = $first")" == "$first_ack" ]] \
    || fail "the first version ACK changed after the second version applied"
ok "PASS config attribution agent=$AGENT_ID versions=$first,$second rule_index=1 tcp80_packets_per_version=$COUNT"
