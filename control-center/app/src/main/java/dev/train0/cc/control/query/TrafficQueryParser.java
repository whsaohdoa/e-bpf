package dev.train0.cc.control.query;

import java.time.Duration;
import java.time.Instant;
import java.time.OffsetDateTime;
import java.time.format.DateTimeParseException;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/** Pure request parsing/validation; every failure is a classified {@link TrafficQueryException}. */
final class TrafficQueryParser {

    static final Duration MAX_RANGE = Duration.ofDays(30);
    static final int MAX_AGENTS = 50;
    static final int MAX_POINTS = 2000;

    private TrafficQueryParser() {
    }

    record TimeRange(Instant from, Instant to) {
    }

    record QueryFilters(Integer direction, Integer family, Integer action, Integer reason,
                        Integer ruleIndex, Integer dstPort, Integer protocol,
                        byte[] dstAddr, Integer dstAddrFamily) {
    }

    /** Time bucket whitelist: the SQL fragment is never built from user input. */
    enum Interval {
        ONE_MINUTE("1m", 60_000_000_000L, "date_trunc('minute', rw.window_start)"),
        FIVE_MINUTES("5m", 300_000_000_000L,
                "to_timestamp(floor(extract(epoch from rw.window_start) / 300) * 300)"),
        ONE_HOUR("1h", 3_600_000_000_000L, "date_trunc('hour', rw.window_start)");

        private final String label;
        private final long nanos;
        private final String bucketSql;

        Interval(String label, long nanos, String bucketSql) {
            this.label = label;
            this.nanos = nanos;
            this.bucketSql = bucketSql;
        }

        String label() {
            return label;
        }

        long nanos() {
            return nanos;
        }

        String bucketSql() {
            return bucketSql;
        }
    }

    static List<String> agentIds(String raw) {
        if (raw == null || raw.isBlank()) {
            throw TrafficQueryException.invalidRange("agent_ids is required");
        }
        Set<String> seen = new HashSet<>();
        List<String> ids = new ArrayList<>();
        for (String part : raw.split(",", -1)) {
            String id = part.trim();
            if (id.isEmpty()) {
                throw TrafficQueryException.invalidRange("agent_ids must not contain empty entries");
            }
            if (seen.add(id)) {
                ids.add(id);
            }
        }
        if (ids.isEmpty()) {
            throw TrafficQueryException.invalidRange("agent_ids is required");
        }
        if (ids.size() > MAX_AGENTS) {
            throw TrafficQueryException.tooManyAgents("agent_ids supports at most 50 distinct agents");
        }
        return ids;
    }

    static String agentIdsCsv(String raw) {
        return String.join(",", agentIds(raw));
    }

    static String agentId(String raw) {
        if (raw == null || raw.isBlank() || raw.contains(",")) {
            throw TrafficQueryException.invalidRange("agent_id must contain one agent id");
        }
        return raw.trim();
    }

    static Long optionalWindowId(String raw) {
        if (raw == null || raw.isBlank()) {
            return null;
        }
        try {
            long id = Long.parseLong(raw);
            if (id >= 0) {
                return id;
            }
        } catch (NumberFormatException ignored) {
            // Use the same query error for malformed and out-of-range ids.
        }
        throw TrafficQueryException.invalidRange("window_id must be a non-negative integer");
    }

    static TimeRange range(String fromRaw, String toRaw) {
        Instant from = instant(fromRaw, "from");
        Instant to = instant(toRaw, "to");
        if (!from.isBefore(to)) {
            throw TrafficQueryException.invalidRange("from must be before to");
        }
        if (Duration.between(from, to).compareTo(MAX_RANGE) > 0) {
            throw TrafficQueryException.invalidRange("range must not exceed 30 days");
        }
        return new TimeRange(from, to);
    }

    static Instant instant(String raw, String field) {
        if (raw == null || raw.isBlank()) {
            throw TrafficQueryException.invalidRange(field + " is required");
        }
        try {
            return OffsetDateTime.parse(raw.trim()).toInstant();
        } catch (DateTimeParseException ex) {
            throw TrafficQueryException.invalidRange(field + " must be an ISO-8601 timestamp with an offset");
        }
    }

    static int limit(String raw, int defaultValue, int max) {
        if (raw == null || raw.isBlank()) {
            return defaultValue;
        }
        int value;
        try {
            value = Integer.parseInt(raw.trim());
        } catch (NumberFormatException ex) {
            throw TrafficQueryException.invalidRange("limit must be an integer");
        }
        if (value < 1 || value > max) {
            throw TrafficQueryException.invalidRange("limit must be between 1 and " + max);
        }
        return value;
    }

    static Dimension dimension(String raw, Dimension defaultValue, String parameter) {
        if (raw == null || raw.isBlank()) {
            return defaultValue;
        }
        return switch (raw.trim()) {
            case "rule" -> Dimension.RULE;
            case "action" -> Dimension.ACTION;
            case "dst_port" -> Dimension.DST_PORT;
            case "src_prefix" -> Dimension.SRC_PREFIX;
            default -> throw TrafficQueryException.invalidDimension(
                    parameter + " must be one of rule|action|dst_port|src_prefix");
        };
    }

    static Interval interval(String raw) {
        if (raw == null || raw.isBlank()) {
            return Interval.ONE_MINUTE;
        }
        return switch (raw.trim()) {
            case "1m" -> Interval.ONE_MINUTE;
            case "5m" -> Interval.FIVE_MINUTES;
            case "1h" -> Interval.ONE_HOUR;
            default -> throw TrafficQueryException.invalidRange("interval must be one of 1m|5m|1h");
        };
    }

    static void assertBucketBudget(TimeRange range, Interval interval) {
        long spanNanos = Duration.between(range.from(), range.to()).toNanos();
        long buckets = (spanNanos + interval.nanos() - 1) / interval.nanos();
        if (buckets > MAX_POINTS) {
            throw TrafficQueryException.invalidRange(
                    "time bucket count exceeds 2000; narrow the range or increase interval");
        }
    }

    static QueryFilters filters(Map<String, String> query) {
        Integer direction = optionalRange(query, "direction", 1, 2);
        Integer family = optionalOneOf(query, "family", 4, 6);
        Integer action = optionalRange(query, "action", 0, 1);
        Integer reason = optionalInt(query, "reason");
        Integer ruleIndex = optionalInt(query, "rule_index");
        Integer dstPort = optionalRange(query, "dst_port", 0, 65535);
        Integer protocol = optionalRange(query, "protocol", 0, 255);

        byte[] dstAddr = null;
        Integer dstAddrFamily = null;
        String rawAddr = query.get("dst_addr");
        if (rawAddr != null && !rawAddr.isBlank()) {
            IpFormat.ParsedAddress parsed = IpFormat.parseAddress(rawAddr);
            dstAddr = parsed.bytes();
            dstAddrFamily = parsed.family();
            if (family != null && !family.equals(dstAddrFamily)) {
                throw TrafficQueryException.invalidRange("dst_addr family does not match family filter");
            }
        }
        return new QueryFilters(direction, family, action, reason, ruleIndex, dstPort, protocol,
                dstAddr, dstAddrFamily);
    }

    static Integer optionalInt(Map<String, String> query, String parameter) {
        String raw = query.get(parameter);
        if (raw == null || raw.isBlank()) {
            return null;
        }
        try {
            return Integer.parseInt(raw.trim());
        } catch (NumberFormatException ex) {
            throw TrafficQueryException.invalidRange(parameter + " must be an integer");
        }
    }

    static Integer optionalRange(Map<String, String> query, String parameter, int min, int max) {
        Integer value = optionalInt(query, parameter);
        if (value != null && (value < min || value > max)) {
            throw TrafficQueryException.invalidRange(
                    parameter + " must be between " + min + " and " + max);
        }
        return value;
    }

    /** Enumerated integer filter (e.g. {@code family} is exactly 4 or 6, not a 4..6 range). */
    static Integer optionalOneOf(Map<String, String> query, String parameter, int... allowed) {
        Integer value = optionalInt(query, parameter);
        if (value == null) {
            return null;
        }
        for (int candidate : allowed) {
            if (value == candidate) {
                return value;
            }
        }
        StringBuilder choices = new StringBuilder();
        for (int i = 0; i < allowed.length; i++) {
            if (i > 0) {
                choices.append('|');
            }
            choices.append(allowed[i]);
        }
        throw TrafficQueryException.invalidRange(parameter + " must be one of " + choices);
    }
}
