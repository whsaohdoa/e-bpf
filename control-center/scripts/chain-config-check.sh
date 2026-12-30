#!/usr/bin/env bash
# Reconcile E6-c and rule attribution against a disposable train0 agent and PostgreSQL.
# Run with --legacy against a pre-E6-c agent, then with no arguments against the E6-c agent.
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
FRAGMENT_CAPABILITY=true
case "${1:-}" in
    --legacy) FRAGMENT_CAPABILITY=false; shift ;;
    --help|-h) echo "usage: chain-config-check.sh [--legacy] (disposable train0 only)"; exit 0 ;;
esac
(( $# == 0 )) || fail "usage: chain-config-check.sh [--legacy]"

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
wait_true "select capabilities->>'fragment_config' = '$FRAGMENT_CAPABILITY'
    and capabilities->>'rules_execution' = 'true' from control.agent where agent_id = '$AGENT_ID'" \
    "agent did not register with fragment_config=$FRAGMENT_CAPABILITY and rules_execution=true"
GROUP_ID="chain-config-$AGENT_ID"

# Keep the test agent in a dedicated group across runs. Refuse to reassign an agent
# that already belongs to a different group.
bound="$(db "update control.agent set group_id = '$GROUP_ID'
    where agent_id = '$AGENT_ID' and (group_id is null or group_id = '$GROUP_ID')
      and not exists (select 1 from control.agent where group_id = '$GROUP_ID' and agent_id <> '$AGENT_ID')
    returning group_id")"
[[ "$bound" == "$GROUP_ID" ]] || fail "use a disposable agent with no group or the dedicated group $GROUP_ID"

publish_request() {
    local rule_id=$1 action=$2 fragment_fields=$3
    control "$BASE/config-versions" -H 'Content-Type: application/json' --data-binary @- <<EOF
{"group_id":"$GROUP_ID","published_by":"chain-config-check","document_textproto":"schema_version: 1 window_ms: 1000 grace_ms: 200 src_prefix_v4: 24 src_prefix_v6: 64 default_action: DEFAULT_ACTION_PASS rules { rule_index: 1 rule_id: \"$rule_id\" priority: 10 enabled: true match { family: FAMILY_IPV4 protocol: L4_PROTOCOL_TCP dst_ports: 80 } action: $action } $fragment_fields"}
EOF
}

publish() {
    local body bytes=$4
    body="$(publish_request "$1" "$2" "$3")"
    db "with response as (select $(json_sql "$body") as body)
        select cv.version from response join control.config_version cv
          on cv.version = (body->>'version')::int and cv.content_sha256 = body->>'content_sha256'
        where cv.group_id = '$GROUP_ID' and cv.published_by = 'chain-config-check'
          and cv.content_sha256 = encode(sha256(cv.document), 'hex')
          and right(encode(cv.document, 'hex'), length('$bytes')) = '$bytes'
          and exists (select 1 from control.audit_outbox where payload->>'action' = 'config.publish'
              and payload->>'version' = cv.version::text and payload->>'sha256' = cv.content_sha256)"
}

check_status() {
    local desired=$1 applied=$2 result=$3 capability=$4 error=${5:-} body agrees
    wait_true "select exists (select 1 from control.agent a join control.config_ack ack using (agent_id)
        where a.agent_id = '$AGENT_ID' and a.applied_version = $applied
          and ack.version = $desired and ack.result = '$result')" \
        "agent did not ACK desired=$desired applied=$applied result=$result"
    body="$(control --get "$BASE/agents/config-status" --data-urlencode "agent_id=$AGENT_ID")"
    agrees="$(db "with api as (select $(json_sql "$body") as body)
        select coalesce(bool_and(
            body - 'ack' - 'requestId' = jsonb_build_object(
                'agent_id', a.agent_id, 'machine_id', a.machine_id, 'group_id', a.group_id,
                'status', a.status, 'state', '$result', 'capabilities', a.capabilities,
                'applied_version', a.applied_version, 'desired_version', cv.version)
            and (body->'ack') - 'applied_at' - 'received_at' =
                to_jsonb(ack) - 'agent_id' - 'version' - 'content_sha256' - 'applied_at' - 'received_at'
            and (body->'ack'->>'applied_at')::timestamptz is not distinct from ack.applied_at
            and (body->'ack'->>'received_at')::timestamptz = ack.received_at
            and ack.content_sha256 = cv.content_sha256 and ack.result = '$result'
            and ack.error_code is not distinct from nullif('$error', '')
            and a.applied_version = $applied and cv.version = $desired
            and a.capabilities->>'rules_execution' = 'true'
            and a.capabilities->>'fragment_config' = '$capability'
        ), false) from api cross join control.agent a
        join lateral (select version, content_sha256 from control.config_version
                      where group_id = a.group_id order by version desc limit 1) cv on true
        join control.config_ack ack on ack.agent_id = a.agent_id and ack.version = cv.version
        where a.agent_id = '$AGENT_ID'")"
    [[ "$agrees" == t ]] || fail "config status for version $desired disagrees with PostgreSQL: $body"
    ok "agent=$AGENT_ID desired=$desired applied=$applied ack=$result fragment_config=$capability error=${error:-none}" >&2
}

send_and_wait() {
    local version=$1 expected_action=$2 frag_action=$3 after
    after="$(db "select greatest(a.reported_cursor, coalesce(max(w.window_id), 0))
        from control.agent a left join control.report_window w using (agent_id)
        where a.agent_id = '$AGENT_ID' group by a.reported_cursor")"

    # Never send a first fragment: the tested UDP fragment must miss the cache.
    kubectl -n "$AGENT_NS" exec "$AGENT_POD" -c load -- sh -ec '
        frames=/src/probe/tests/fixtures/frames
        dir=$(mktemp -d)
        trap '\''rm -rf "$dir"'\'' EXIT
        cp "$frames/ipv4_tcp.bin" "$frames/ipv4_frag_nonfirst.bin" "$dir/"
        awk '\''$1 == "ipv4_tcp.bin" || $1 == "ipv4_frag_nonfirst.bin"'\'' "$frames/index.tsv" >"$dir/index.tsv"
        /usr/local/bin/xtask send --iface veth1b --frames "$dir" --count "$1" --only accept
    ' sh "$COUNT" >&2
    local scope="from control.report_window w join control.report r using (agent_id, window_id)
        where w.agent_id = '$AGENT_ID' and w.window_id > $after and w.window_start is not null
          and r.family = 4 and r.direction = 1 and r.dst_addr = decode('0a000002000000000000000000000000','hex')
          and ((r.protocol = 6 and r.dst_port = 80) or (r.protocol = 17 and r.dst_port = 0))"
    wait_true "select coalesce(sum(r.packets), 0) >= 2 * $COUNT $scope" "missing reports for version $version"
    [[ "$(db "select sum(r.packets) filter (where r.protocol = 6) = $COUNT
        and sum(r.packets) filter (where r.protocol = 17) = $COUNT
        and bool_and(w.config_version = $version and case when r.protocol = 6 then
            r.rule_index = 1 and r.reason = 1 and r.action = $expected_action
        else r.rule_index = 0 and r.reason = 0 and r.action = $frag_action end) $scope")" == t ]] \
        || fail "unexpected window version, TCP/80 rule hit or fragment verdict after $after for version $version"
    ok "version=$version tcp80=$COUNT/action=$expected_action/rule=1 nonfirst=$COUNT/action=$frag_action/rule=0" >&2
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

if [[ "$FRAGMENT_CAPABILITY" == false ]]; then
    legacy="$(publish chain-legacy ACTION_PASS 'frag_policy: 1 frag_ttl_ms: 75' 4001484b)"
    [[ "$legacy" =~ ^[1-9][0-9]*$ ]] || fail "legacy publish did not produce a stored version"
    check_status "$legacy" "$legacy" applied false
    legacy_windows="$(send_and_wait "$legacy" 0 0)"
    while read -r window_id; do check_window "$window_id" "$legacy" chain-legacy; done <<<"$legacy_windows"
    ok "PASS legacy agent=$AGENT_ID version=$legacy"
    exit 0
fi

first="$(publish chain-pass ACTION_PASS '' '')"
[[ "$first" =~ ^[1-9][0-9]*$ ]] || fail "first publish did not produce a stored version"
check_status "$first" "$first" applied true
old_windows="$(send_and_wait "$first" 0 1)"
[[ -n "$old_windows" ]] || fail "no matching windows for version $first"
first_ack="$(db "select to_jsonb(ack) from control.config_ack ack where agent_id = '$AGENT_ID' and version = $first")"
while read -r window_id; do check_window "$window_id" "$first" chain-pass; done <<<"$old_windows"

second="$(publish chain-block ACTION_BLOCK 'frag_policy: 1 frag_ttl_ms: 75' 4001484b)"
[[ "$second" =~ ^[1-9][0-9]*$ ]] || fail "second publish did not produce a stored version"
(( second > first )) || fail "second publish did not advance the version"
check_status "$second" "$second" applied true
new_windows="$(send_and_wait "$second" 1 0)"
[[ -n "$new_windows" ]] || fail "no matching windows for version $second"
while read -r window_id; do check_window "$window_id" "$second" chain-block; done <<<"$new_windows"
while read -r window_id; do check_window "$window_id" "$first" chain-pass; done <<<"$old_windows"
[[ "$(db "select to_jsonb(ack) from control.config_ack ack
    where agent_id = '$AGENT_ID' and version = $first")" == "$first_ack" ]] \
    || fail "the first version ACK changed after the second version applied"

snapshot_sql="select (select max(version) from control.config_version where group_id = '$GROUP_ID'),
    (select count(*) from control.audit_outbox where payload->>'group_id' = '$GROUP_ID')"
before="$(db "$snapshot_sql")"
if invalid="$(publish_request chain-invalid ACTION_PASS 'frag_ttl_ms: 0')"; then
    fail "publish accepted an explicit zero TTL"
else
    [[ $? == 22 && "$(db "select ($(json_sql "$invalid"))->>'error_code' = 'config.invalid_document'")" == t ]] \
        || fail "unexpected response for invalid publish: $invalid"
fi
[[ "$(db "$snapshot_sql")" == "$before" ]] || fail "invalid publish changed desired version or audit"

# Test the agent's independent validation by delivering a corrupted fixture directly from PG.
# Append field 8 (frag_policy) with value 2 to a valid document and recompute its envelope digest.
rejected="$(db "with bad as (
    select group_id, schema_version, document || decode('4002', 'hex') as bytes
    from control.config_version where version = $second
)
insert into control.config_version (version, group_id, content_sha256, schema_version, document, published_by)
select nextval('control.config_version_seq'), group_id, encode(sha256(bytes),'hex'), schema_version,
    bytes, 'chain-config-check-invalid-fixture' from bad returning version")"
[[ "$rejected" =~ ^[1-9][0-9]*$ ]] || fail "invalid fixture was not queued"
(( rejected > second )) || fail "invalid fixture did not advance desired version"
check_status "$rejected" "$second" rejected true config.invalid_document
retained_windows="$(send_and_wait "$second" 1 0)"
while read -r window_id; do check_window "$window_id" "$second" chain-block; done <<<"$retained_windows"

rollback="$(publish chain-block ACTION_BLOCK 'frag_policy: 1 frag_ttl_ms: 75' 4001484b)"
[[ "$rollback" =~ ^[1-9][0-9]*$ ]] || fail "rollback did not produce a stored version"
(( rollback > rejected )) || fail "rollback did not advance desired version"
check_status "$rollback" "$rollback" applied true
ok "PASS E6-c agent=$AGENT_ID default_drop=$first explicit_pass=$second rejected=$rejected rollback=$rollback"
