package dev.train0.cc.control.query;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import java.nio.charset.StandardCharsets;
import java.time.Instant;
import java.util.Arrays;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;

/** Contract tests for the pure request parsing layer (no Spring, no database). */
class TrafficQueryParameterTest {

    private static TrafficQueryException errorOf(Runnable action) {
        try {
            action.run();
        } catch (TrafficQueryException ex) {
            return ex;
        }
        throw new AssertionError("expected a TrafficQueryException");
    }

    private static void assertInvalidRange(Runnable action) {
        TrafficQueryException ex = errorOf(action);
        assertThat(ex.code()).isEqualTo("invalid_range");
        assertThat(ex.status().value()).isEqualTo(400);
    }

    private static void assertInvalidDimension(Runnable action) {
        TrafficQueryException ex = errorOf(action);
        assertThat(ex.code()).isEqualTo("invalid_dimension");
        assertThat(ex.status().value()).isEqualTo(400);
    }

    // ---- time range -------------------------------------------------------------------------

    @Test
    void isoRangeIsNormalizedToUtc() {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(
                "2026-11-20T18:00:00+08:00", "2026-11-20T11:00:00Z");
        assertThat(range.from()).isEqualTo(Instant.parse("2026-11-20T10:00:00Z"));
        assertThat(range.to()).isEqualTo(Instant.parse("2026-11-20T11:00:00Z"));
    }

    @Test
    void rangeRequiresBothBoundsAndOffset() {
        assertInvalidRange(() -> TrafficQueryParser.range(null, "2026-11-20T11:00:00Z"));
        assertInvalidRange(() -> TrafficQueryParser.range("2026-11-20T10:00:00Z", null));
        assertInvalidRange(() -> TrafficQueryParser.range(" ", "2026-11-20T11:00:00Z"));
        assertInvalidRange(() -> TrafficQueryParser.range("2026-11-20T10:00:00", "2026-11-20T11:00:00Z"));
        assertInvalidRange(() -> TrafficQueryParser.range("yesterday", "2026-11-20T11:00:00Z"));
    }

    @Test
    void rangeRejectsEmptyAndInvertedSpans() {
        assertInvalidRange(() -> TrafficQueryParser.range(
                "2026-11-20T10:00:00Z", "2026-11-20T10:00:00Z"));
        assertInvalidRange(() -> TrafficQueryParser.range(
                "2026-11-20T11:00:00Z", "2026-11-20T10:00:00Z"));
    }

    @Test
    void rangeAcceptsExactlyThirtyDaysAndRejectsOneSecondMore() {
        TrafficQueryParser.TimeRange ok = TrafficQueryParser.range(
                "2026-11-01T00:00:00Z", "2026-12-01T00:00:00Z");
        assertThat(ok.to()).isAfter(ok.from());
        assertInvalidRange(() -> TrafficQueryParser.range(
                "2026-11-01T00:00:00Z", "2026-12-01T00:00:01Z"));
    }

    // ---- agent ids --------------------------------------------------------------------------

    @Test
    void agentIdsAreRequiredAndDeduplicatedInOrder() {
        assertThat(TrafficQueryParser.agentIds("agent-1,agent-2,agent-1"))
                .containsExactly("agent-1", "agent-2");
        assertThat(TrafficQueryParser.agentIdsCsv(" agent-2 , agent-1 "))
                .isEqualTo("agent-2,agent-1");
        assertInvalidRange(() -> TrafficQueryParser.agentIds(null));
        assertInvalidRange(() -> TrafficQueryParser.agentIds(""));
        assertInvalidRange(() -> TrafficQueryParser.agentIds(" , "));
        assertInvalidRange(() -> TrafficQueryParser.agentIds("agent-1,,agent-2"));
        assertInvalidRange(() -> TrafficQueryParser.agentIds(","));
    }

    @Test
    void fiftyAgentsPassButFiftyOneFail() {
        String fifty = joinAgents(50);
        assertThat(TrafficQueryParser.agentIds(fifty)).hasSize(50);

        TrafficQueryException ex = errorOf(() -> TrafficQueryParser.agentIds(joinAgents(51)));
        assertThat(ex.code()).isEqualTo("too_many_agents");
        assertThat(ex.status().value()).isEqualTo(400);
    }

    private static String joinAgents(int count) {
        return java.util.stream.IntStream.range(0, count)
                .mapToObj(i -> "agent-" + i)
                .reduce((a, b) -> a + "," + b)
                .orElseThrow();
    }

    // ---- dimensions, limits, interval -------------------------------------------------------

    @Test
    void dimensionWhitelistAndDefault() {
        assertThat(TrafficQueryParser.dimension(null, Dimension.SRC_PREFIX, "group_by"))
                .isEqualTo(Dimension.SRC_PREFIX);
        assertThat(TrafficQueryParser.dimension(" ", Dimension.RULE, "group_by")).isEqualTo(Dimension.RULE);
        assertThat(TrafficQueryParser.dimension("rule", Dimension.SRC_PREFIX, "group_by"))
                .isEqualTo(Dimension.RULE);
        assertThat(TrafficQueryParser.dimension("action", Dimension.SRC_PREFIX, "group_by"))
                .isEqualTo(Dimension.ACTION);
        assertThat(TrafficQueryParser.dimension("dst_port", Dimension.SRC_PREFIX, "group_by"))
                .isEqualTo(Dimension.DST_PORT);
        assertThat(TrafficQueryParser.dimension("src_prefix", Dimension.RULE, "group_by"))
                .isEqualTo(Dimension.SRC_PREFIX);
        assertInvalidDimension(() -> TrafficQueryParser.dimension("host", Dimension.RULE, "group_by"));
        assertInvalidDimension(() -> TrafficQueryParser.dimension("RULE", Dimension.RULE, "by"));
    }

    @Test
    void limitBoundsAndDefaults() {
        assertThat(TrafficQueryParser.limit(null, 100, 200)).isEqualTo(100);
        assertThat(TrafficQueryParser.limit("", 100, 200)).isEqualTo(100);
        assertThat(TrafficQueryParser.limit("1", 100, 200)).isEqualTo(1);
        assertThat(TrafficQueryParser.limit("200", 100, 200)).isEqualTo(200);
        assertInvalidRange(() -> TrafficQueryParser.limit("0", 100, 200));
        assertInvalidRange(() -> TrafficQueryParser.limit("-1", 100, 200));
        assertInvalidRange(() -> TrafficQueryParser.limit("201", 100, 200));
        assertInvalidRange(() -> TrafficQueryParser.limit("abc", 100, 200));

        assertThat(TrafficQueryParser.limit(null, 20, 100)).isEqualTo(20);
        assertThat(TrafficQueryParser.limit("100", 20, 100)).isEqualTo(100);
        assertInvalidRange(() -> TrafficQueryParser.limit("101", 20, 100));
    }

    @Test
    void intervalWhitelistAndBucketBudget() {
        assertThat(TrafficQueryParser.interval(null)).isEqualTo(TrafficQueryParser.Interval.ONE_MINUTE);
        assertThat(TrafficQueryParser.interval("5m")).isEqualTo(TrafficQueryParser.Interval.FIVE_MINUTES);
        assertThat(TrafficQueryParser.interval("1h")).isEqualTo(TrafficQueryParser.Interval.ONE_HOUR);
        assertInvalidRange(() -> TrafficQueryParser.interval("10m"));
        assertInvalidRange(() -> TrafficQueryParser.interval("1d"));

        TrafficQueryParser.TimeRange exactly2000 = TrafficQueryParser.range(
                "2026-01-01T00:00:00Z", "2026-01-02T09:20:00Z");
        TrafficQueryParser.assertBucketBudget(exactly2000, TrafficQueryParser.Interval.ONE_MINUTE);

        TrafficQueryParser.TimeRange overBudget = TrafficQueryParser.range(
                "2026-01-01T00:00:00Z", "2026-01-02T09:21:00Z");
        assertInvalidRange(() -> TrafficQueryParser.assertBucketBudget(
                overBudget, TrafficQueryParser.Interval.ONE_MINUTE));

        TrafficQueryParser.TimeRange thirtyDays = TrafficQueryParser.range(
                "2026-11-01T00:00:00Z", "2026-12-01T00:00:00Z");
        assertInvalidRange(() -> TrafficQueryParser.assertBucketBudget(
                thirtyDays, TrafficQueryParser.Interval.ONE_MINUTE));
        // 5m allows up to 2000 * 5m = ~6.9 days; 30 days only fits in hourly buckets.
        TrafficQueryParser.TimeRange sixDays = TrafficQueryParser.range(
                "2026-11-01T00:00:00Z", "2026-11-07T00:00:00Z");
        TrafficQueryParser.assertBucketBudget(sixDays, TrafficQueryParser.Interval.FIVE_MINUTES);
        assertInvalidRange(() -> TrafficQueryParser.assertBucketBudget(
                thirtyDays, TrafficQueryParser.Interval.FIVE_MINUTES));
        TrafficQueryParser.assertBucketBudget(thirtyDays, TrafficQueryParser.Interval.ONE_HOUR);
    }

    // ---- optional filters -------------------------------------------------------------------

    @Test
    void filterRangesAreEnforced() {
        assertThat(TrafficQueryParser.filters(Map.of("direction", "1")).direction()).isEqualTo(1);
        assertThat(TrafficQueryParser.filters(Map.of("family", "4")).family()).isEqualTo(4);
        assertThat(TrafficQueryParser.filters(Map.of("action", "0")).action()).isZero();
        assertThat(TrafficQueryParser.filters(Map.of("dst_port", "65535")).dstPort()).isEqualTo(65535);
        assertThat(TrafficQueryParser.filters(Map.of("protocol", "255")).protocol()).isEqualTo(255);
        assertThat(TrafficQueryParser.filters(Map.of("reason", "-7")).reason()).isEqualTo(-7);
        assertThat(TrafficQueryParser.filters(Map.of("rule_index", "100000")).ruleIndex())
                .isEqualTo(100000);

        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("direction", "3")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("family", "5")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("action", "2")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("dst_port", "65536")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("protocol", "256")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("reason", "abc")));
    }

    @Test
    void dstAddrMustBeALiteralMatchingTheFamilyFilter() {
        TrafficQueryParser.QueryFilters v4 = TrafficQueryParser.filters(Map.of("dst_addr", "10.9.8.7"));
        assertThat(v4.dstAddrFamily()).isEqualTo(4);
        assertThat(v4.dstAddr()).hasSize(16);
        assertThat(Arrays.copyOf(v4.dstAddr(), 4)).containsExactly((byte) 10, (byte) 9, (byte) 8, (byte) 7);
        assertThat(Arrays.copyOfRange(v4.dstAddr(), 4, 16)).containsOnly((byte) 0);

        TrafficQueryParser.QueryFilters v6 = TrafficQueryParser.filters(Map.of("dst_addr", "2001:db8::1"));
        assertThat(v6.dstAddrFamily()).isEqualTo(6);
        assertThat(v6.dstAddr()).hasSize(16);

        assertInvalidRange(() -> TrafficQueryParser.filters(
                Map.of("dst_addr", "10.9.8.7", "family", "6")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("dst_addr", "not-an-ip")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("dst_addr", "300.1.2.3")));
        assertInvalidRange(() -> TrafficQueryParser.filters(Map.of("dst_addr", "10.1.2")));
    }

    // ---- cursors ----------------------------------------------------------------------------

    @Test
    void windowCursorRoundTrips() {
        String encoded = CursorCodec.encodeWindows(Instant.parse("2026-11-20T10:00:00.123456Z"),
                "agent-1", 42);
        assertThat(encoded).doesNotContain("=").doesNotContain("/").doesNotContain("+");
        CursorCodec.WindowsCursor cursor = CursorCodec.decodeWindows(encoded);
        assertThat(cursor.windowStart()).isEqualTo(Instant.parse("2026-11-20T10:00:00.123456Z"));
        assertThat(cursor.agentId()).isEqualTo("agent-1");
        assertThat(cursor.windowId()).isEqualTo(42);
    }

    @Test
    void sampleCursorRoundTrips() {
        String hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        String encoded = CursorCodec.encodeSamples("agent-1", 42, hash, 123456);
        CursorCodec.SamplesCursor cursor = CursorCodec.decodeSamples(encoded);
        assertThat(cursor.agentId()).isEqualTo("agent-1");
        assertThat(cursor.windowId()).isEqualTo(42);
        assertThat(cursor.keyHashHex()).isEqualTo(hash);
        assertThat(cursor.tsOffsetNs()).isEqualTo(123456);
    }

    @Test
    void malformedCursorsFailWithInvalidRange() {
        assertInvalidRange(() -> CursorCodec.decodeWindows("!!!not-base64!!!"));
        assertInvalidRange(() -> CursorCodec.decodeWindows(""));
        assertInvalidRange(() -> CursorCodec.decodeWindows(null));
        assertInvalidRange(() -> CursorCodec.decodeSamples("abc"));

        // Valid base64url but not a versioned cursor object.
        assertInvalidRange(() -> CursorCodec.decodeWindows(cursorOf("{\"t\":1,\"a\":\"x\",\"w\":2}")));
        assertInvalidRange(() -> CursorCodec.decodeWindows(
                cursorOf("{\"v\":2,\"t\":1,\"a\":\"x\",\"w\":2}")));
        assertInvalidRange(() -> CursorCodec.decodeWindows(cursorOf("{\"v\":1,\"t\":1,\"w\":2}")));
        assertInvalidRange(() -> CursorCodec.decodeWindows(
                cursorOf("{\"v\":1,\"t\":\"now\",\"a\":\"x\",\"w\":2}")));
        assertInvalidRange(() -> CursorCodec.decodeSamples(
                cursorOf("{\"v\":1,\"a\":\"x\",\"w\":1,\"k\":\"zz\",\"ts\":0}")));
        assertInvalidRange(() -> CursorCodec.decodeSamples(
                cursorOf("{\"v\":1,\"a\":\"x\",\"w\":1,\"ts\":0}")));
    }

    private static String cursorOf(String json) {
        return Base64.getUrlEncoder().withoutPadding()
                .encodeToString(json.getBytes(StandardCharsets.UTF_8));
    }

    // ---- misc -------------------------------------------------------------------------------

    @Test
    void optionalIntRejectsNonNumericValues() {
        assertThat(TrafficQueryParser.optionalInt(Map.of("reason", ""), "reason")).isNull();
        assertThat(TrafficQueryParser.optionalInt(Map.of(), "reason")).isNull();
        assertInvalidRange(() -> TrafficQueryParser.optionalInt(Map.of("reason", "1.5"), "reason"));
    }

    @Test
    void errorsCarryShortDetailsWithoutSql() {
        TrafficQueryException ex = errorOf(() -> TrafficQueryParser.range("bad", "worse"));
        assertThat(ex.detail()).isNotBlank().doesNotContainIgnoringCase("select");
        assertThat(ex.status().value()).isEqualTo(400);
    }
}
