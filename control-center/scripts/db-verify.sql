-- Structural gate for the control schema. Run it after `migctl` on a freshly migrated database:
--
--   psql -h cc-pg -U cc_app -d control -v ON_ERROR_STOP=1 -f -
--
-- The 7 checks below are the ones a half-applied changelog silently gets wrong: Liquibase only
-- reports what it ran, not whether the resulting shape still matches the design. Any mismatch
-- raises an exception naming the column, so the gate fails instead of printing a green NOTICE.
DO $$
DECLARE
    actual_type     text;
    actual_pk       text;
    actual_nullable text;
    column_count    integer;
BEGIN
    -- 1. control.report.key_hash is bytea (32 raw bytes per contract §7). A text column would
    --    accept hex of any length and the dedupe key would stop matching the agent's bytes.
    IF to_regclass('control.report') IS NULL THEN
        RAISE EXCEPTION 'db-verify: control.report is missing';
    END IF;
    SELECT format_type(a.atttypid, a.atttypmod)
      INTO actual_type
      FROM pg_attribute a
     WHERE a.attrelid = 'control.report'::regclass
       AND a.attname = 'key_hash'
       AND NOT a.attisdropped;
    IF actual_type IS DISTINCT FROM 'bytea' THEN
        RAISE EXCEPTION 'db-verify: control.report.key_hash is %, expected bytea',
            coalesce(actual_type, '<missing>');
    END IF;

    -- 2. control.report_sample exists: sampled packets are their own table so aggregates stay
    --    one row per key and samples cannot inflate the row count.
    IF to_regclass('control.report_sample') IS NULL THEN
        RAISE EXCEPTION 'db-verify: control.report_sample is missing';
    END IF;

    -- 3. control.config_ack exists and is keyed by (agent_id, version): acks are idempotent per
    --    agent and version, and a second version must not overwrite the first.
    IF to_regclass('control.config_ack') IS NULL THEN
        RAISE EXCEPTION 'db-verify: control.config_ack is missing';
    END IF;
    SELECT string_agg(a.attname, ',' ORDER BY k.ord)
      INTO actual_pk
      FROM pg_constraint c
      JOIN pg_class t ON t.oid = c.conrelid
      CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
      JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
     WHERE c.contype = 'p'
       AND t.oid = 'control.config_ack'::regclass;
    IF actual_pk IS DISTINCT FROM 'agent_id,version' THEN
        RAISE EXCEPTION 'db-verify: control.config_ack primary key is %, expected (agent_id,version)',
            coalesce(actual_pk, '<none>');
    END IF;

    -- 4. control.report_window PK is composite (agent_id, window_id): the cursor is per agent,
    --    and the report rows reference this exact pair.
    IF to_regclass('control.report_window') IS NULL THEN
        RAISE EXCEPTION 'db-verify: control.report_window is missing';
    END IF;
    SELECT string_agg(a.attname, ',' ORDER BY k.ord)
      INTO actual_pk
      FROM pg_constraint c
      JOIN pg_class t ON t.oid = c.conrelid
      CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
      JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
     WHERE c.contype = 'p'
       AND t.oid = 'control.report_window'::regclass;
    IF actual_pk IS DISTINCT FROM 'agent_id,window_id' THEN
        RAISE EXCEPTION 'db-verify: control.report_window primary key is %, expected (agent_id,window_id)',
            coalesce(actual_pk, '<none>');
    END IF;

    -- 5. control.config_version.document is bytea: it stores the exact bytes whose SHA-256 the
    --    agent compares, so it must not be jsonb (which normalises and reorders).
    SELECT format_type(a.atttypid, a.atttypmod)
      INTO actual_type
      FROM pg_attribute a
     WHERE a.attrelid = 'control.config_version'::regclass
       AND a.attname = 'document'
       AND NOT a.attisdropped;
    IF actual_type IS DISTINCT FROM 'bytea' THEN
        RAISE EXCEPTION 'db-verify: control.config_version.document is %, expected bytea',
            coalesce(actual_type, '<missing>');
    END IF;

    -- 6. control.agent gained group_id and machine_id became nullable (bound on first Register).
    SELECT count(*)
      INTO column_count
      FROM information_schema.columns
     WHERE table_schema = 'control'
       AND table_name = 'agent'
       AND column_name = 'group_id';
    IF column_count <> 1 THEN
        RAISE EXCEPTION 'db-verify: control.agent.group_id is missing';
    END IF;
    SELECT is_nullable
      INTO actual_nullable
      FROM information_schema.columns
     WHERE table_schema = 'control'
       AND table_name = 'agent'
       AND column_name = 'machine_id';
    IF actual_nullable IS DISTINCT FROM 'YES' THEN
        RAISE EXCEPTION 'db-verify: control.agent.machine_id is not nullable (is_nullable=%)',
            coalesce(actual_nullable, '<missing>');
    END IF;

    -- 7. control.config_version_seq exists: versions come from the sequence, never from max+1,
    --    so a renumbered or missing sequence would hand out duplicate versions under concurrency.
    IF to_regclass('control.config_version_seq') IS NULL THEN
        RAISE EXCEPTION 'db-verify: control.config_version_seq is missing';
    END IF;

    RAISE NOTICE 'db-verify: OK (7 checks)';
END
$$;

-- Report proto v2 (docs/plan-proto-v2.md §5.1): the aggregate dimensions became real query columns
-- and the window metadata (config_version plus the two source-prefix lengths) lives once per window.
-- The Java service validates the payload, but these constraints are what protects the schema from
-- any other writer, so the gate checks the shape, the names *and* that the expressions actually
-- reject illegal values.
DO $$
DECLARE
    offending    text;
    actual_index text;
    probe        record;
BEGIN
    -- 8. All 12 v2 columns exist with the documented type and are NOT NULL; the window-level
    --    metadata must not be repeated on control.report.
    SELECT string_agg(e.table_name || '.' || e.column_name || ' [' ||
                      coalesce(c.data_type, '<missing>') || ']', ',')
      INTO offending
      FROM (VALUES
                ('report_window', 'config_version', 'bigint'),
                ('report_window', 'src_prefix_v4_bits', 'smallint'),
                ('report_window', 'src_prefix_v6_bits', 'smallint'),
                ('report', 'direction', 'smallint'),
                ('report', 'family', 'smallint'),
                ('report', 'action', 'smallint'),
                ('report', 'reason', 'integer'),
                ('report', 'rule_index', 'integer'),
                ('report', 'src_prefix', 'bytea'),
                ('report', 'dst_addr', 'bytea'),
                ('report', 'dst_port', 'integer'),
                ('report', 'protocol', 'smallint')
           ) AS e(table_name, column_name, data_type)
      LEFT JOIN information_schema.columns c
        ON c.table_schema = 'control'
       AND c.table_name = e.table_name
       AND c.column_name = e.column_name
     WHERE c.column_name IS NULL
        OR c.data_type <> e.data_type
        OR c.is_nullable <> 'NO';
    IF offending IS NOT NULL THEN
        RAISE EXCEPTION 'db-verify: report v2 columns are missing/mistyped/not null: %', offending;
    END IF;

    SELECT string_agg(column_name, ',')
      INTO offending
      FROM information_schema.columns
     WHERE table_schema = 'control'
       AND table_name = 'report'
       AND column_name IN ('config_version', 'src_prefix_v4_bits', 'src_prefix_v6_bits');
    IF offending IS NOT NULL THEN
        RAISE EXCEPTION 'db-verify: window-level metadata must not be repeated on control.report: %',
            offending;
    END IF;

    -- 9. The v2 CHECK constraints exist under the names the rollback and the Java validation refer
    --    to; a re-created table without them would look green to Liquibase.
    SELECT string_agg(e.table_name || '.' || e.conname, ',')
      INTO offending
      FROM (VALUES
                ('report', 'report_src_prefix_len'),
                ('report', 'report_dst_addr_len'),
                ('report', 'report_direction'),
                ('report', 'report_family'),
                ('report', 'report_action'),
                ('report', 'report_dst_port'),
                ('report', 'report_protocol'),
                ('report_window', 'report_window_prefix_bits')
           ) AS e(table_name, conname)
      LEFT JOIN pg_constraint c
        ON c.conname = e.conname
       AND c.conrelid = ('control.' || e.table_name)::regclass
       AND c.contype = 'c'
     WHERE c.oid IS NULL;
    IF offending IS NOT NULL THEN
        RAISE EXCEPTION 'db-verify: report v2 constraints are missing: %', offending;
    END IF;

    -- 10. The constraints enforce the documented expressions, not just their names: probe them
    --     through temp copies (LIKE ... INCLUDING CONSTRAINTS INCLUDING DEFAULTS copies CHECK,
    --     NOT NULL and column defaults, but not the foreign key, so no parent rows are needed).
    DROP TABLE IF EXISTS db_verify_report;
    DROP TABLE IF EXISTS db_verify_report_window;
    CREATE TEMP TABLE db_verify_report
        (LIKE control.report INCLUDING CONSTRAINTS INCLUDING DEFAULTS);
    CREATE TEMP TABLE db_verify_report_window
        (LIKE control.report_window INCLUDING CONSTRAINTS INCLUDING DEFAULTS);

    -- A legal v2 row must pass every constraint; otherwise the gate would be vacuous below.
    INSERT INTO db_verify_report
        (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns,
         direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol)
    VALUES ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0,
            1, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'),
            65535, 255);
    INSERT INTO db_verify_report_window
        (agent_id, window_id, window_ms, complete, config_version, src_prefix_v4_bits,
         src_prefix_v6_bits)
    VALUES ('db-verify', 1, 1000, true, 0, 32, 128);
    DELETE FROM db_verify_report;
    DELETE FROM db_verify_report_window;

    FOR probe IN
        SELECT * FROM (VALUES
            ('report_src_prefix_len', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 4, 0, 0, 0, decode(repeat('00', 15), 'hex'), decode(repeat('00', 16), 'hex'), 0, 0)$probe$),
            ('report_dst_addr_len', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 15), 'hex'), 0, 0)$probe$),
            ('report_direction', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 0, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 0, 0)$probe$),
            ('report_direction', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 3, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 0, 0)$probe$),
            ('report_family', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 5, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 0, 0)$probe$),
            ('report_action', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 4, 2, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 0, 0)$probe$),
            ('report_dst_port', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 65536, 0)$probe$),
            ('report_protocol', $probe$insert into db_verify_report (agent_id, window_id, key_hash, packets, first_seen_offset_ns, last_seen_offset_ns, direction, family, action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol) values ('db-verify', 1, decode(repeat('00', 32), 'hex'), 0, 0, 0, 1, 4, 0, 0, 0, decode(repeat('00', 16), 'hex'), decode(repeat('00', 16), 'hex'), 0, 256)$probe$),
            ('report_window_prefix_bits', $probe$insert into db_verify_report_window (agent_id, window_id, window_ms, complete, config_version, src_prefix_v4_bits, src_prefix_v6_bits) values ('db-verify', 1, 1000, true, 0, 33, 0)$probe$),
            ('report_window_prefix_bits', $probe$insert into db_verify_report_window (agent_id, window_id, window_ms, complete, config_version, src_prefix_v4_bits, src_prefix_v6_bits) values ('db-verify', 1, 1000, true, 0, 0, 129)$probe$)
           ) AS p(conname, stmt)
    LOOP
        BEGIN
            EXECUTE probe.stmt;
            RAISE EXCEPTION 'db-verify: a legal-shaped table accepted a row violating %',
                probe.conname;
        EXCEPTION
            WHEN check_violation THEN
                NULL;
        END;
    END LOOP;
    DROP TABLE db_verify_report;
    DROP TABLE db_verify_report_window;

    -- 11. The 5 v2 indexes exist on the documented table with the documented key columns, so the
    --     panel queries cannot silently fall back to a sequential scan.
    SELECT string_agg(e.index_name, ',')
      INTO actual_index
      FROM (VALUES
                ('report_agent_action_idx', 'control.report', 'agent_id,action'),
                ('report_agent_rule_index_idx', 'control.report', 'agent_id,rule_index'),
                ('report_agent_dst_port_idx', 'control.report', 'agent_id,dst_port'),
                ('report_agent_src_prefix_idx', 'control.report', 'agent_id,src_prefix'),
                ('report_window_agent_start_idx', 'control.report_window', 'agent_id,window_start')
           ) AS e(index_name, table_name, key_columns)
      LEFT JOIN (
                SELECT ic.relname AS index_name,
                       i.indrelid AS table_oid,
                       string_agg(a.attname, ',' ORDER BY k.ord) AS key_columns
                  FROM pg_index i
                  JOIN pg_class ic ON ic.oid = i.indexrelid
                  JOIN pg_class tc ON tc.oid = i.indrelid
                  CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord)
                  JOIN pg_attribute a ON a.attrelid = tc.oid AND a.attnum = k.attnum
                 GROUP BY ic.relname, i.indrelid
           ) actual
        ON actual.index_name = e.index_name
       AND actual.table_oid = e.table_name::regclass
     WHERE actual.index_name IS NULL
        OR actual.key_columns <> e.key_columns;
    IF actual_index IS NOT NULL THEN
        RAISE EXCEPTION 'db-verify: report v2 indexes are missing/mistyped: %', actual_index;
    END IF;

    RAISE NOTICE 'db-verify: report v2 OK (4 checks)';
END
$$;
