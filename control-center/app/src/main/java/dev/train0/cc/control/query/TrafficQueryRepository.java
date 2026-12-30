package dev.train0.cc.control.query;

import org.springframework.jdbc.core.RowCallbackHandler;
import org.springframework.jdbc.core.namedparam.MapSqlParameterSource;
import org.springframework.jdbc.core.namedparam.NamedParameterJdbcTemplate;
import org.springframework.jdbc.core.SqlParameterValue;
import org.springframework.jdbc.datasource.DataSourceUtils;
import org.springframework.stereotype.Repository;

import javax.sql.DataSource;

import java.sql.Connection;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Types;
import java.time.Instant;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

/**
 * Read-only SQL for the traffic query API. Every statement starts at {@code control.report_window rw}
 * and joins {@code control.report r} by {@code (agent_id, window_id)}; all predicates are bound through
 * named parameters. The only dynamically assembled fragments come from {@link Dimension} and
 * {@link TrafficQueryParser.Interval} constants.
 */
@Repository
public class TrafficQueryRepository {

    private static final String FROM_REPORT =
            "FROM control.report_window rw "
                    + "JOIN control.report r ON r.agent_id = rw.agent_id AND r.window_id = rw.window_id ";

    private static final String RANGE_WHERE =
            "WHERE rw.window_start IS NOT NULL "
                    + "AND rw.window_start >= :from AND rw.window_start < :to "
                    + "AND rw.agent_id = ANY(:agentIds) ";

    private final NamedParameterJdbcTemplate jdbc;

    private final DataSource dataSource;

    public TrafficQueryRepository(NamedParameterJdbcTemplate jdbc, DataSource dataSource) {
        this.jdbc = jdbc;
        this.dataSource = dataSource;
    }

    /**
     * Binds the comma separated agent ids as a real {@code text[]} so that {@code rw.agent_id = ANY(:agentIds)}
     * can use the {@code report_window_agent_start_idx} index instead of a function over a string literal.
     */
    private SqlParameterValue agentIdsParam(String agentIdsCsv) {
        List<String> ids = List.of(agentIdsCsv.split(","));
        Connection connection = DataSourceUtils.getConnection(dataSource);
        try {
            return new SqlParameterValue(Types.ARRAY,
                    connection.createArrayOf("text", ids.toArray()));
        } catch (SQLException e) {
            throw new IllegalStateException("could not bind agent id array", e);
        } finally {
            DataSourceUtils.releaseConnection(connection, dataSource);
        }
    }

    /** Packets per dimension; {@code limit} rows at most, ordered exactly like the API contract. */
    public List<GroupAggregate> aggregateGroups(Dimension dimension,
                                                TrafficQueryParser.QueryFilters filters,
                                                String agentIds, Instant from, Instant to, int limit) {
        MapSqlParameterSource params = filterParams(agentIds, from, to, filters);
        params.addValue("limit", limit);
        String sql = "SELECT " + dimension.selectList() + ", COALESCE(SUM(r.packets), 0)::bigint AS packets "
                + FROM_REPORT
                + RANGE_WHERE + filterSql(filters)
                + " GROUP BY " + dimension.groupByList()
                + " ORDER BY packets DESC, " + dimension.orderByList()
                + " LIMIT :limit";
        return jdbc.query(sql, params,
                (rs, rowNum) -> new GroupAggregate(dimension.readGroup(rs), rs.getLong("packets")));
    }

    /** Packets per (bucket, dimension); the caller enforces the 2000 point budget. */
    public List<BucketAggregate> aggregateBuckets(Dimension dimension, TrafficQueryParser.Interval interval,
                                                  TrafficQueryParser.QueryFilters filters,
                                                  String agentIds, Instant from, Instant to, int limit) {
        MapSqlParameterSource params = filterParams(agentIds, from, to, filters);
        params.addValue("limit", limit);
        String sql = "SELECT " + interval.bucketSql() + " AS bucket_start, " + dimension.selectList()
                + ", COALESCE(SUM(r.packets), 0)::bigint AS packets "
                + FROM_REPORT
                + RANGE_WHERE + filterSql(filters)
                + " GROUP BY " + interval.bucketSql() + ", " + dimension.groupByList()
                + " ORDER BY bucket_start ASC, " + dimension.orderByList()
                + " LIMIT :limit";
        return jdbc.query(sql, params, (rs, rowNum) -> new BucketAggregate(
                readInstant(rs, "bucket_start"), dimension.readGroup(rs), rs.getLong("packets")));
    }

    /**
     * Sample row counts per dimension (and per bucket when {@code interval} is set), computed by a separate
     * statement so that joining {@code report_sample} can never inflate {@code SUM(report.packets)}.
     */
    public Map<String, Long> sampleCounts(Dimension dimension, TrafficQueryParser.Interval interval,
                                          TrafficQueryParser.QueryFilters filters,
                                          String agentIds, Instant from, Instant to) {
        MapSqlParameterSource params = filterParams(agentIds, from, to, filters);
        String bucketSelect = interval == null ? "" : interval.bucketSql() + " AS bucket_start, ";
        String bucketGroup = interval == null ? "" : interval.bucketSql() + ", ";
        String sql = "SELECT " + bucketSelect + dimension.selectList() + ", count(*)::bigint AS samples "
                + FROM_REPORT
                + "JOIN control.report_sample s ON s.agent_id = r.agent_id "
                + "AND s.window_id = r.window_id AND s.key_hash = r.key_hash "
                + RANGE_WHERE + filterSql(filters)
                + " GROUP BY " + bucketGroup + dimension.groupByList();
        Map<String, Long> result = new HashMap<>();
        jdbc.query(sql, params, (RowCallbackHandler) rs -> {
            String prefix = interval == null ? "" : epochMicros(readInstant(rs, "bucket_start")) + "|";
            result.put(prefix + dimension.readGroup(rs).key(), rs.getLong("samples"));
        });
        return result;
    }

    /** Window facts, newest first; {@code fetchLimit} is {@code limit + 1} so the caller can detect more. */
    public List<WindowRow> windows(String agentIds, Instant from, Instant to, int fetchLimit,
                                   CursorCodec.WindowsCursor cursor) {
        MapSqlParameterSource params = new MapSqlParameterSource()
                .addValue("agentIds", agentIdsParam(agentIds))
                .addValue("from", offsetDateTime(from))
                .addValue("to", offsetDateTime(to))
                .addValue("limit", fetchLimit);
        StringBuilder sql = new StringBuilder(
                "SELECT rw.agent_id, rw.window_id, rw.window_start, rw.window_ms, rw.complete, "
                        + "rw.truncated, rw.row_count, rw.config_version, rw.src_prefix_v4_bits, "
                        + "rw.src_prefix_v6_bits ");
        sql.append("FROM control.report_window rw ").append(RANGE_WHERE);
        if (cursor != null) {
            sql.append("AND (rw.window_start < :cursorStart OR (rw.window_start = :cursorStart AND ")
                    .append("(rw.agent_id > :cursorAgent OR (rw.agent_id = :cursorAgent ")
                    .append("AND rw.window_id < :cursorWindow)))) ");
            params.addValue("cursorStart", offsetDateTime(cursor.windowStart()))
                    .addValue("cursorAgent", cursor.agentId())
                    .addValue("cursorWindow", cursor.windowId());
        }
        sql.append("ORDER BY rw.window_start DESC, rw.agent_id ASC, rw.window_id DESC LIMIT :limit");
        return jdbc.query(sql.toString(), params, (rs, rowNum) -> new WindowRow(
                rs.getString("agent_id"),
                rs.getLong("window_id"),
                readInstant(rs, "window_start"),
                rs.getInt("window_ms"),
                rs.getBoolean("complete"),
                rs.getBoolean("truncated"),
                rs.getInt("row_count"),
                rs.getLong("config_version"),
                rs.getInt("src_prefix_v4_bits"),
                rs.getInt("src_prefix_v6_bits")));
    }

    Map<WindowKey, List<RuleDecision>> windowDecisions(List<WindowRow> windows) {
        if (windows.isEmpty()) {
            return Map.of();
        }
        List<Object[]> keys = windows.stream()
                .map(window -> new Object[]{window.agentId(), window.windowId()})
                .toList();
        Map<WindowKey, List<RuleDecision>> result = new HashMap<>();
        jdbc.query("""
                SELECT rw.agent_id, rw.window_id, rw.config_version,
                       r.rule_index, r.action, r.reason, sum(r.packets)::bigint AS packets
                """ + FROM_REPORT + """
                WHERE (rw.agent_id, rw.window_id) IN (:keys)
                GROUP BY rw.agent_id, rw.window_id, rw.config_version, r.rule_index, r.action, r.reason
                ORDER BY r.rule_index, r.action, r.reason
                """, Map.of("keys", keys), (RowCallbackHandler) rs -> {
                    var key = new WindowKey(rs.getString("agent_id"), rs.getLong("window_id"));
                    result.computeIfAbsent(key, ignored -> new ArrayList<>()).add(readDecision(rs));
                });
        return result;
    }

    List<RuleDecision> rangeDecisions(String agentIds, Instant from, Instant to) {
        var params = new MapSqlParameterSource()
                .addValue("agentIds", agentIdsParam(agentIds))
                .addValue("from", offsetDateTime(from))
                .addValue("to", offsetDateTime(to));
        return jdbc.query("""
                SELECT rw.config_version, r.rule_index, r.action, r.reason, sum(r.packets)::bigint AS packets
                """ + FROM_REPORT + RANGE_WHERE + """
                GROUP BY rw.config_version, r.rule_index, r.action, r.reason
                ORDER BY rw.config_version, r.rule_index, r.action, r.reason
                """, params, (rs, rowNum) -> readDecision(rs));
    }

    private static RuleDecision readDecision(ResultSet rs) throws SQLException {
        return new RuleDecision(rs.getLong("config_version"), rs.getInt("rule_index"),
                rs.getInt("action"), rs.getInt("reason"), rs.getLong("packets"));
    }

    /**
     * Sample rows joined with report dimensions via a LEFT JOIN so that a missing report row is visible to
     * the service (which logs and skips it) instead of being silently dropped or faked.
     */
    public List<SampleRow> samples(String agentIds, Instant windowStart, Long windowId, int fetchLimit,
                                   CursorCodec.SamplesCursor cursor) {
        MapSqlParameterSource params = new MapSqlParameterSource()
                .addValue("agentIds", agentIdsParam(agentIds))
                .addValue("windowStart", offsetDateTime(windowStart))
                .addValue("limit", fetchLimit);
        StringBuilder sql = new StringBuilder(
                "SELECT s.agent_id, s.window_id, s.key_hash, s.five_tuple, s.ts_offset_ns, "
                        + "rw.window_start, rw.src_prefix_v4_bits, rw.src_prefix_v6_bits, "
                        + "r.direction AS dim_direction, r.family AS dim_family, r.action AS dim_action, "
                        + "r.reason AS dim_reason, r.rule_index AS dim_rule_index, "
                        + "r.src_prefix AS dim_src_prefix, r.dst_addr AS dim_dst_addr, "
                        + "r.dst_port AS dim_dst_port, r.protocol AS dim_protocol "
                        + "FROM control.report_window rw "
                        + "JOIN control.report_sample s ON s.agent_id = rw.agent_id "
                        + "AND s.window_id = rw.window_id "
                        + "LEFT JOIN control.report r ON r.agent_id = s.agent_id "
                        + "AND r.window_id = s.window_id AND r.key_hash = s.key_hash "
                        + "WHERE rw.agent_id = ANY(:agentIds) "
                        + "AND rw.window_start = :windowStart ");
        if (windowId != null) {
            sql.append("AND rw.window_id = :windowId ");
            params.addValue("windowId", windowId);
        }
        if (cursor != null) {
            sql.append("AND (s.agent_id, s.window_id, s.key_hash, s.ts_offset_ns) > "
                    + "(CAST(:cursorAgent AS text), CAST(:cursorWindow AS bigint), "
                    + "CAST(:cursorKeyHash AS bytea), CAST(:cursorTs AS bigint)) ");
            params.addValue("cursorAgent", cursor.agentId())
                    .addValue("cursorWindow", cursor.windowId())
                    .addValue("cursorKeyHash", binaryParam(hexToBytes(cursor.keyHashHex())))
                    .addValue("cursorTs", cursor.tsOffsetNs());
        }
        sql.append("ORDER BY s.agent_id ASC, s.window_id ASC, s.key_hash ASC, s.ts_offset_ns ASC LIMIT :limit");
        return jdbc.query(sql.toString(), params, (rs, rowNum) -> new SampleRow(
                rs.getString("agent_id"),
                rs.getLong("window_id"),
                readInstant(rs, "window_start"),
                rs.getBytes("key_hash"),
                rs.getString("five_tuple"),
                rs.getLong("ts_offset_ns"),
                nullableInt(rs, "dim_direction"),
                nullableInt(rs, "dim_family"),
                nullableInt(rs, "dim_action"),
                nullableInt(rs, "dim_reason"),
                nullableInt(rs, "dim_rule_index"),
                rs.getBytes("dim_src_prefix"),
                rs.getInt("src_prefix_v4_bits"),
                rs.getInt("src_prefix_v6_bits"),
                rs.getBytes("dim_dst_addr"),
                nullableInt(rs, "dim_dst_port"),
                nullableInt(rs, "dim_protocol")));
    }

    private MapSqlParameterSource filterParams(String agentIds, Instant from, Instant to,
                                               TrafficQueryParser.QueryFilters filters) {
        MapSqlParameterSource params = new MapSqlParameterSource()
                .addValue("agentIds", agentIdsParam(agentIds))
                .addValue("from", offsetDateTime(from))
                .addValue("to", offsetDateTime(to));
        if (filters.direction() != null) {
            params.addValue("fDirection", filters.direction());
        }
        if (filters.family() != null) {
            params.addValue("fFamily", filters.family());
        }
        if (filters.action() != null) {
            params.addValue("fAction", filters.action());
        }
        if (filters.reason() != null) {
            params.addValue("fReason", filters.reason());
        }
        if (filters.ruleIndex() != null) {
            params.addValue("fRuleIndex", filters.ruleIndex());
        }
        if (filters.dstPort() != null) {
            params.addValue("fDstPort", filters.dstPort());
        }
        if (filters.protocol() != null) {
            params.addValue("fProtocol", filters.protocol());
        }
        if (filters.dstAddr() != null) {
            params.addValue("fDstFamily", filters.dstAddrFamily());
            params.addValue("fDstAddr", binaryParam(filters.dstAddr()));
        }
        return params;
    }

    private static String filterSql(TrafficQueryParser.QueryFilters filters) {
        StringBuilder sql = new StringBuilder();
        if (filters.direction() != null) {
            sql.append("AND r.direction = :fDirection ");
        }
        if (filters.family() != null) {
            sql.append("AND r.family = :fFamily ");
        }
        if (filters.action() != null) {
            sql.append("AND r.action = :fAction ");
        }
        if (filters.reason() != null) {
            sql.append("AND r.reason = :fReason ");
        }
        if (filters.ruleIndex() != null) {
            sql.append("AND r.rule_index = :fRuleIndex ");
        }
        if (filters.dstPort() != null) {
            sql.append("AND r.dst_port = :fDstPort ");
        }
        if (filters.protocol() != null) {
            sql.append("AND r.protocol = :fProtocol ");
        }
        if (filters.dstAddr() != null) {
            sql.append("AND r.family = :fDstFamily AND r.dst_addr = :fDstAddr ");
        }
        return sql.toString();
    }

    private static SqlParameterValue binaryParam(byte[] value) {
        return new SqlParameterValue(Types.VARBINARY, value);
    }

    private static byte[] hexToBytes(String hex) {
        byte[] bytes = new byte[hex.length() / 2];
        for (int i = 0; i < bytes.length; i++) {
            bytes[i] = (byte) Integer.parseInt(hex.substring(2 * i, 2 * i + 2), 16);
        }
        return bytes;
    }

    private static Integer nullableInt(ResultSet rs, String column) throws SQLException {
        Object value = rs.getObject(column);
        if (value == null) {
            return null;
        }
        if (value instanceof Number number) {
            return number.intValue();
        }
        throw new SQLException("unexpected numeric column type for " + column);
    }

    private static Instant readInstant(ResultSet rs, String column) throws SQLException {
        OffsetDateTime value = rs.getObject(column, OffsetDateTime.class);
        if (value == null) {
            throw new SQLException("expected non-null timestamp in column " + column);
        }
        return value.toInstant();
    }

    private static OffsetDateTime offsetDateTime(Instant instant) {
        return OffsetDateTime.ofInstant(instant, ZoneOffset.UTC);
    }

    private static long epochMicros(Instant instant) {
        return instant.getEpochSecond() * 1_000_000L + instant.getNano() / 1_000L;
    }
}
