package dev.train0.cc.control.query;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.URI;
import java.net.URLEncoder;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Instant;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.stream.Collectors;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.jdbc.core.JdbcTemplate;

import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;

/**
 * End-to-end tests for the internal traffic query API against a real Postgres.
 *
 * <p>Enabled only when {@code CC_IT_PG=1}; the datasource is configured through the same
 * environment variables as the control role.</p>
 */
@SpringBootTest(webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT,
        properties = {"spring.grpc.server.port=0"})
@EnabledIfEnvironmentVariable(named = "CC_IT_PG", matches = "1")
class TrafficQueryIT {

    private static final String AGENT_A = "agent-q1";
    private static final String AGENT_B = "agent-q2";

    private static final Instant W1 = Instant.parse("2026-11-20T10:00:00Z");
    private static final Instant W2 = Instant.parse("2026-11-20T10:05:00Z");
    private static final Instant W4 = Instant.parse("2026-11-20T10:07:30Z");
    private static final Instant W6 = Instant.parse("2026-11-20T10:02:00Z");

    private static final String FROM = "2026-11-20T10:00:00Z";
    private static final String TO = "2026-11-20T10:10:00Z";

    private static final ObjectMapper JSON = new ObjectMapper();

    private final HttpClient http = HttpClient.newBuilder()
            .connectTimeout(java.time.Duration.ofSeconds(5))
            .build();

    @Value("${local.server.port}")
    private int port;

    private JdbcTemplate jdbc;

    @org.springframework.beans.factory.annotation.Autowired
    void setJdbc(JdbcTemplate jdbc) {
        this.jdbc = jdbc;
    }

    @BeforeEach
    void seed() {
        cleanup();
        insertAgent(AGENT_A);
        insertAgent(AGENT_B);

        // Window 1001: 10:00:00 on agent A, config version 3, /24 + /56 prefixes.
        insertWindow(AGENT_A, 1001L, W1, 3L, 24, 56, true, 3);
        // Window 1002: 10:05:00 on agent A, config version 2.
        insertWindow(AGENT_A, 1002L, W2, 2L, 24, 56, true, 1);
        // Window 1003: 10:07:30 on agent A, truncated window.
        insertWindow(AGENT_A, 1003L, W4, 3L, 24, 56, true, 1);
        // Window 1004: no window_start yet, must never be returned.
        insertWindowWithoutStart(AGENT_A, 1004L, 3L, 24, 56);
        // Window 2001: 10:00:00 on agent B, config version 4.
        insertWindow(AGENT_B, 2001L, W1, 4L, 24, 56, true, 2);
        // Window 2002: 10:02:00 on agent B with a shorter prefix length.
        insertWindow(AGENT_B, 2002L, W6, 4L, 16, 48, true, 1);

        // rule 7: pass, packets 100 + 50 + 30 + 45 + 11; rule 9: 25 + 200; rule 11: 225.
        insertReport(AGENT_A, 1001L, hash(0x01), 100L, 1, 4, 0, 0, 7,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 8080, 6);
        insertReport(AGENT_A, 1001L, hash(0x02), 50L, 1, 4, 0, 0, 7,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 443, 6);
        insertReport(AGENT_A, 1001L, hash(0x03), 25L, 2, 6, 1, 5, 9,
                ipv6("2001:db8::"), ipv6("2001:db8::99"), 53, 17);
        insertReport(AGENT_A, 1002L, hash(0x04), 200L, 2, 4, 1, 5, 9,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 53, 17);
        insertReport(AGENT_B, 2001L, hash(0x05), 30L, 1, 4, 0, 0, 7,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 8080, 6);
        insertReport(AGENT_B, 2001L, hash(0x0a), 225L, 2, 4, 1, 5, 11,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 53, 17);
        insertReport(AGENT_A, 1003L, hash(0x06), 45L, 1, 4, 0, 0, 7,
                ipv4("10.1.3.0"), ipv4("10.9.8.7"), 8080, 6);
        // Window without window_start: excluded by every time-range query.
        insertReport(AGENT_A, 1004L, hash(0x07), 999L, 1, 4, 0, 0, 7,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 8080, 6);
        insertReport(AGENT_B, 2002L, hash(0x08), 11L, 1, 4, 0, 0, 7,
                ipv4("10.1.2.0"), ipv4("10.9.8.7"), 8080, 6);

        insertSample(AGENT_A, 1001L, hash(0x01), "10.1.2.3:1234 -> 10.9.8.7:8080 TCP", 100L);
        insertSample(AGENT_A, 1001L, hash(0x01), "10.1.2.3:1235 -> 10.9.8.7:8080 TCP", 200L);
        insertSample(AGENT_A, 1001L, hash(0x02), "10.1.2.4:1111 -> 10.9.8.7:443 TCP", 300L);
        insertSample(AGENT_A, 1001L, hash(0x03), "2001:db8::5:5555 -> 2001:db8::99:53 UDP", 400L);
        // Deliberately orphaned sample: no matching control.report row.
        insertSample(AGENT_A, 1001L, hash(0x09), "orphan-sample", 450L);
        insertSample(AGENT_A, 1002L, hash(0x04), "10.1.2.5:2222 -> 10.9.8.7:53 UDP", 100L);
        insertSample(AGENT_A, 1002L, hash(0x04), "10.1.2.5:2223 -> 10.9.8.7:53 UDP", 200L);
        insertSample(AGENT_A, 1002L, hash(0x04), "10.1.2.5:2224 -> 10.9.8.7:53 UDP", 300L);
        insertSample(AGENT_B, 2001L, hash(0x05), "10.1.2.9:3333 -> 10.9.8.7:8080 TCP", 100L);
    }

    @AfterEach
    void cleanup() {
        jdbc.update("delete from control.report_sample where agent_id in (?, ?)", AGENT_A, AGENT_B);
        jdbc.update("delete from control.report where agent_id in (?, ?)", AGENT_A, AGENT_B);
        jdbc.update("delete from control.report_window where agent_id in (?, ?)", AGENT_A, AGENT_B);
        jdbc.update("delete from control.agent where agent_id in (?, ?)", AGENT_A, AGENT_B);
    }

    // ------------------------------------------------------------------ summary

    @Test
    void summaryGroupsByRule() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "group_by", "rule"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(3);

        assertThat(items.get(0).get("group_by").asText()).isEqualTo("rule");
        assertThat(items.get(0).get("rule_index").asInt()).isEqualTo(7);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(236L);
        assertThat(items.get(0).get("samples").asLong()).isEqualTo(4L);
        assertThat(items.get(0).has("src_prefix")).isFalse();

        assertThat(items.get(1).get("rule_index").asInt()).isEqualTo(9);
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(225L);
        assertThat(items.get(1).get("samples").asLong()).isEqualTo(4L);

        assertThat(items.get(2).get("rule_index").asInt()).isEqualTo(11);
        assertThat(items.get(2).get("packets").asLong()).isEqualTo(225L);
        assertThat(items.get(2).get("samples").asLong()).isZero();
        assertThat(items.get(2).has("rule_index")).isTrue();
        assertThat(items.get(2).has("src_prefix")).isFalse();
        assertThat(items.get(2).has("action")).isFalse();
        assertThat(resp.body().get("next_cursor").isNull()).isTrue();
    }

    @Test
    void summaryGroupsByActionAndKeepsZeroValue() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "group_by", "action"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(2);

        assertThat(items.get(0).get("group_by").asText()).isEqualTo("action");
        assertThat(items.get(0).get("action").asInt()).isEqualTo(1);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(450L);
        assertThat(items.get(0).get("samples").asLong()).isEqualTo(4L);

        assertThat(items.get(1).get("action").asInt()).isZero();
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(236L);
        assertThat(items.get(1).has("rule_index")).isFalse();
    }

    @Test
    void summaryGroupsByDstPort() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "group_by", "dst_port"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(3);
        assertThat(items.get(0).get("dst_port").asInt()).isEqualTo(53);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(450L);
        assertThat(items.get(0).get("samples").asLong()).isEqualTo(4L);
        assertThat(items.get(1).get("dst_port").asInt()).isEqualTo(8080);
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(186L);
        assertThat(items.get(1).get("samples").asLong()).isEqualTo(3L);
        assertThat(items.get(2).get("dst_port").asInt()).isEqualTo(443);
        assertThat(items.get(2).get("packets").asLong()).isEqualTo(50L);
        assertThat(items.get(2).get("samples").asLong()).isEqualTo(1L);
    }

    @Test
    void summaryGroupsBySrcPrefixWithFamilyAndBits() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(4);

        assertThat(items.get(0).get("src_prefix").asText()).isEqualTo("10.1.2.0/24");
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(605L);
        assertThat(items.get(0).get("samples").asLong()).isEqualTo(7L);

        assertThat(items.get(1).get("src_prefix").asText()).isEqualTo("10.1.3.0/24");
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(45L);
        assertThat(items.get(1).get("samples").asLong()).isZero();

        assertThat(items.get(2).get("src_prefix").asText()).isEqualTo("2001:db8::/56");
        assertThat(items.get(2).get("packets").asLong()).isEqualTo(25L);
        assertThat(items.get(2).get("samples").asLong()).isEqualTo(1L);

        // Same address bytes, different prefix length: kept apart by the window-level bits.
        assertThat(items.get(3).get("src_prefix").asText()).isEqualTo("10.1.2.0/16");
        assertThat(items.get(3).get("packets").asLong()).isEqualTo(11L);
        assertThat(items.get(3).has("dst_port")).isFalse();
    }

    @Test
    void summaryTreatsRangeAsHalfOpen() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B,
                "from", "2026-11-20T10:00:00Z", "to", "2026-11-20T10:05:00Z",
                "group_by", "rule"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(3);
        assertThat(items.get(0).get("rule_index").asInt()).isEqualTo(11);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(225L);
        assertThat(items.get(1).get("rule_index").asInt()).isEqualTo(7);
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(191L);
        assertThat(items.get(2).get("rule_index").asInt()).isEqualTo(9);
        assertThat(items.get(2).get("packets").asLong()).isEqualTo(25L);
    }

    @Test
    void summaryAppliesOptionalFilters() throws Exception {
        Resp resp = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO,
                "group_by", "rule", "action", "1", "dst_port", "53"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(2);
        assertThat(items.get(0).get("rule_index").asInt()).isEqualTo(9);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(225L);
        assertThat(items.get(1).get("rule_index").asInt()).isEqualTo(11);
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(225L);
    }

    // ------------------------------------------------------------------ topn

    @Test
    void topnRanksStablyAndHonoursLimit() throws Exception {
        Resp resp = get("/internal/v1/traffic/topn", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "limit", "2"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(2);
        assertThat(items.get(0).get("rank").asInt()).isEqualTo(1);
        assertThat(items.get(0).get("group_by").asText()).isEqualTo("rule");
        assertThat(items.get(0).get("rule_index").asInt()).isEqualTo(7);
        assertThat(items.get(0).get("packets").asLong()).isEqualTo(236L);
        assertThat(items.get(0).get("samples").asLong()).isEqualTo(4L);
        assertThat(items.get(1).get("rank").asInt()).isEqualTo(2);
        assertThat(items.get(1).get("rule_index").asInt()).isEqualTo(9);
        assertThat(items.get(1).get("packets").asLong()).isEqualTo(225L);
    }

    // ------------------------------------------------------------------ timeseries

    @Test
    void timeseriesUsesOneMinuteUtcBuckets() throws Exception {
        Resp resp = get("/internal/v1/traffic/timeseries", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "interval", "1m"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode points = resp.body().get("points");
        assertThat(points.size()).isEqualTo(5);

        assertPoint(points.get(0), "2026-11-20T10:00:00Z", "10.1.2.0/24", 405L, 4L);
        assertPoint(points.get(1), "2026-11-20T10:00:00Z", "2001:db8::/56", 25L, 1L);
        assertPoint(points.get(2), "2026-11-20T10:02:00Z", "10.1.2.0/16", 11L, 0L);
        assertPoint(points.get(3), "2026-11-20T10:05:00Z", "10.1.2.0/24", 200L, 3L);
        assertPoint(points.get(4), "2026-11-20T10:07:00Z", "10.1.3.0/24", 45L, 0L);
    }

    @Test
    void timeseriesAlignsFiveMinuteBuckets() throws Exception {
        Resp resp = get("/internal/v1/traffic/timeseries", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "interval", "5m"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode points = resp.body().get("points");
        assertThat(points.size()).isEqualTo(5);
        assertPoint(points.get(0), "2026-11-20T10:00:00Z", "10.1.2.0/16", 11L, 0L);
        assertPoint(points.get(1), "2026-11-20T10:00:00Z", "10.1.2.0/24", 405L, 4L);
        assertPoint(points.get(2), "2026-11-20T10:00:00Z", "2001:db8::/56", 25L, 1L);
        assertPoint(points.get(3), "2026-11-20T10:05:00Z", "10.1.2.0/24", 200L, 3L);
        assertPoint(points.get(4), "2026-11-20T10:05:00Z", "10.1.3.0/24", 45L, 0L);
    }

    @Test
    void timeseriesAlignsOneHourBuckets() throws Exception {
        Resp resp = get("/internal/v1/traffic/timeseries", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "interval", "1h"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode points = resp.body().get("points");
        assertThat(points.size()).isEqualTo(4);
        assertPoint(points.get(0), "2026-11-20T10:00:00Z", "10.1.2.0/16", 11L, 0L);
        assertPoint(points.get(1), "2026-11-20T10:00:00Z", "10.1.2.0/24", 605L, 7L);
        assertPoint(points.get(2), "2026-11-20T10:00:00Z", "10.1.3.0/24", 45L, 0L);
        assertPoint(points.get(3), "2026-11-20T10:00:00Z", "2001:db8::/56", 25L, 1L);
    }

    @Test
    void timeseriesRejectsTooManyBuckets() throws Exception {
        // 2001 minutes at one-minute resolution exceeds the 2000 point budget.
        Resp resp = get("/internal/v1/traffic/timeseries", params(
                "agent_ids", AGENT_A, "from", "2026-11-20T10:00:00Z",
                "to", "2026-11-21T19:21:00Z", "interval", "1m"));

        assertThat(resp.status()).isEqualTo(400);
        assertThat(resp.body().get("code").asText()).isEqualTo("invalid_range");
    }

    // ------------------------------------------------------------------ windows

    @Test
    void windowsAreOrderedAndPaginatedWithKeysetCursor() throws Exception {
        Resp first = get("/internal/v1/traffic/windows", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO, "limit", "2"));

        assertThat(first.status()).isEqualTo(200);
        JsonNode items = first.body().get("items");
        assertThat(items.size()).isEqualTo(2);
        assertThat(items.get(0).get("agent_id").asText()).isEqualTo(AGENT_A);
        assertThat(items.get(0).get("window_id").asLong()).isEqualTo(1003L);
        assertThat(items.get(0).get("window_start").asText()).isEqualTo("2026-11-20T10:07:30Z");
        assertThat(items.get(0).get("window_ms").asInt()).isEqualTo(1000);
        assertThat(items.get(0).has("config_version")).isTrue();
        assertThat(items.get(1).get("window_id").asLong()).isEqualTo(1002L);
        String cursor = first.body().get("next_cursor").asText();
        assertThat(cursor).isNotBlank();

        // Full walk: no duplicates, no gaps, null cursor on the last page.
        List<Long> seen = new ArrayList<>();
        String pageCursor = cursor;
        Resp page = first;
        int pages = 1;
        while (pageCursor != null) {
            for (JsonNode item : page.body().get("items")) {
                seen.add(item.get("window_id").asLong());
            }
            page = get("/internal/v1/traffic/windows", params(
                    "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO,
                    "limit", "2", "cursor", pageCursor));
            assertThat(page.status()).isEqualTo(200);
            pages++;
            JsonNode next = page.body().get("next_cursor");
            pageCursor = next == null || next.isNull() ? null : next.asText();
        }
        for (JsonNode item : page.body().get("items")) {
            seen.add(item.get("window_id").asLong());
        }
        assertThat(pages).isEqualTo(3);
        assertThat(seen).containsExactly(1003L, 1002L, 2002L, 1001L, 2001L);
        assertThat(Set.copyOf(seen)).hasSize(5);
    }

    @Test
    void windowsSkipRowsWithoutWindowStart() throws Exception {
        Resp resp = get("/internal/v1/traffic/windows", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(5);
        for (JsonNode item : items) {
            assertThat(item.get("window_id").asLong()).isNotEqualTo(1004L);
            assertThat(item.get("window_start").asText()).isNotBlank();
        }
        assertThat(items.get(4).get("agent_id").asText()).isEqualTo(AGENT_B);
        assertThat(items.get(4).get("window_id").asLong()).isEqualTo(2001L);
        assertThat(items.get(2).get("config_version").asLong()).isEqualTo(4L);
        assertThat(items.get(2).get("src_prefix_v4_bits").asInt()).isEqualTo(16);
        assertThat(items.get(2).get("src_prefix_v6_bits").asInt()).isEqualTo(48);
        assertThat(items.get(4).get("complete").asBoolean()).isTrue();
        assertThat(items.get(4).get("truncated").asBoolean()).isFalse();
        assertThat(items.get(4).get("row_count").asInt()).isEqualTo(2);
    }

    // ------------------------------------------------------------------ samples

    @Test
    void samplesJoinReportDimensionsAndSkipOrphans() throws Exception {
        Resp resp = get("/internal/v1/traffic/samples", params(
                "agent_ids", AGENT_A + "," + AGENT_B,
                "window_start", "2026-11-20T10:00:00Z"));

        assertThat(resp.status()).isEqualTo(200);
        JsonNode items = resp.body().get("items");
        assertThat(items.size()).isEqualTo(5);

        JsonNode first = items.get(0);
        assertThat(first.get("agent_id").asText()).isEqualTo(AGENT_A);
        assertThat(first.get("window_id").asLong()).isEqualTo(1001L);
        assertThat(first.get("window_start").asText()).isEqualTo("2026-11-20T10:00:00Z");
        assertThat(first.get("key_hash").asText()).isEqualTo(hex(hash(0x01)));
        assertThat(first.get("ts_offset_ns").asLong()).isEqualTo(100L);
        assertThat(first.get("five_tuple").asText()).isEqualTo("10.1.2.3:1234 -> 10.9.8.7:8080 TCP");
        assertThat(first.get("direction").asInt()).isEqualTo(1);
        assertThat(first.get("family").asInt()).isEqualTo(4);
        assertThat(first.get("action").asInt()).isZero();
        assertThat(first.get("reason").asInt()).isZero();
        assertThat(first.get("rule_index").asInt()).isEqualTo(7);
        assertThat(first.get("src_prefix").asText()).isEqualTo("10.1.2.0/24");
        assertThat(first.get("dst_addr").asText()).isEqualTo("10.9.8.7");
        assertThat(first.get("dst_port").asInt()).isEqualTo(8080);
        assertThat(first.get("protocol").asInt()).isEqualTo(6);

        assertThat(items.get(1).get("key_hash").asText()).isEqualTo(hex(hash(0x01)));
        assertThat(items.get(1).get("ts_offset_ns").asLong()).isEqualTo(200L);
        assertThat(items.get(2).get("key_hash").asText()).isEqualTo(hex(hash(0x02)));
        assertThat(items.get(3).get("key_hash").asText()).isEqualTo(hex(hash(0x03)));
        assertThat(items.get(3).get("family").asInt()).isEqualTo(6);
        assertThat(items.get(3).get("src_prefix").asText()).isEqualTo("2001:db8::/56");
        assertThat(items.get(4).get("agent_id").asText()).isEqualTo(AGENT_B);

        for (JsonNode item : items) {
            assertThat(item.get("key_hash").asText()).isNotEqualTo(hex(hash(0x09)));
        }
    }

    @Test
    void samplesPaginateWithoutDuplicates() throws Exception {
        List<String> seen = new ArrayList<>();
        String cursor = null;
        int pages = 0;
        while (true) {
            Map<String, String> query = params(
                    "agent_ids", AGENT_A + "," + AGENT_B,
                    "window_start", "2026-11-20T10:00:00Z", "limit", "2");
            if (cursor != null) {
                query.put("cursor", cursor);
            }
            Resp resp = get("/internal/v1/traffic/samples", query);
            assertThat(resp.status()).isEqualTo(200);
            pages++;
            for (JsonNode item : resp.body().get("items")) {
                String key = item.get("agent_id").asText() + "|" + item.get("window_id").asLong()
                        + "|" + item.get("key_hash").asText() + "|" + item.get("ts_offset_ns").asLong();
                seen.add(key);
            }
            JsonNode next = resp.body().get("next_cursor");
            if (next == null || next.isNull()) {
                break;
            }
            cursor = next.asText();
        }
        assertThat(pages).isEqualTo(3);
        assertThat(seen).hasSize(5);
        assertThat(Set.copyOf(seen)).hasSize(5);
    }

    // ------------------------------------------------------------------ errors / framework

    @Test
    void invalidParametersMapToDocumentedCodes() throws Exception {
        List<String> fiftyOne = new ArrayList<>();
        for (int i = 0; i < 51; i++) {
            fiftyOne.add("agent-" + i);
        }

        Resp noAgents = get("/internal/v1/traffic/summary", params("from", FROM, "to", TO));
        assertThat(noAgents.status()).isEqualTo(400);
        assertThat(noAgents.body().get("code").asText()).isEqualTo("invalid_range");

        Resp tooMany = get("/internal/v1/traffic/summary",
                params("agent_ids", String.join(",", fiftyOne), "from", FROM, "to", TO));
        assertThat(tooMany.status()).isEqualTo(400);
        assertThat(tooMany.body().get("code").asText()).isEqualTo("too_many_agents");

        Resp badDimension = get("/internal/v1/traffic/summary",
                params("agent_ids", AGENT_A, "from", FROM, "to", TO, "group_by", "host"));
        assertThat(badDimension.status()).isEqualTo(400);
        assertThat(badDimension.body().get("code").asText()).isEqualTo("invalid_dimension");

        Resp emptyRange = get("/internal/v1/traffic/summary",
                params("agent_ids", AGENT_A, "from", FROM, "to", FROM));
        assertThat(emptyRange.status()).isEqualTo(400);
        assertThat(emptyRange.body().get("code").asText()).isEqualTo("invalid_range");

        Resp badLimit = get("/internal/v1/traffic/summary",
                params("agent_ids", AGENT_A, "from", FROM, "to", TO, "limit", "201"));
        assertThat(badLimit.status()).isEqualTo(400);
        assertThat(badLimit.body().get("code").asText()).isEqualTo("invalid_range");

        Resp badInterval = get("/internal/v1/traffic/timeseries",
                params("agent_ids", AGENT_A, "from", FROM, "to", TO, "interval", "10m"));
        assertThat(badInterval.status()).isEqualTo(400);
        assertThat(badInterval.body().get("code").asText()).isEqualTo("invalid_range");

        Resp badCursor = get("/internal/v1/traffic/windows",
                params("agent_ids", AGENT_A, "from", FROM, "to", TO, "cursor", "!!!not-base64!!!"));
        assertThat(badCursor.status()).isEqualTo(400);
        assertThat(badCursor.body().get("code").asText()).isEqualTo("invalid_range");

        Resp badAddress = get("/internal/v1/traffic/summary",
                params("agent_ids", AGENT_A, "from", FROM, "to", TO, "dst_addr", "999.1.2.3"));
        assertThat(badAddress.status()).isEqualTo(400);
        assertThat(badAddress.body().get("code").asText()).isEqualTo("invalid_range");
    }

    @Test
    void emptyResultsAreOkWithEmptyArrays() throws Exception {
        String laterFrom = "2026-11-20T11:00:00Z";
        String laterTo = "2026-11-20T11:05:00Z";

        Resp summary = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A, "from", laterFrom, "to", laterTo));
        assertThat(summary.status()).isEqualTo(200);
        assertThat(summary.body().get("items").size()).isZero();

        Resp windows = get("/internal/v1/traffic/windows", params(
                "agent_ids", AGENT_A, "from", laterFrom, "to", laterTo));
        assertThat(windows.status()).isEqualTo(200);
        assertThat(windows.body().get("items").size()).isZero();

        Resp samples = get("/internal/v1/traffic/samples", params(
                "agent_ids", AGENT_A, "window_start", laterFrom));
        assertThat(samples.status()).isEqualTo(200);
        assertThat(samples.body().get("items").size()).isZero();
    }

    @Test
    void requestIdIsEchoedOrGenerated() throws Exception {
        Resp echoed = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A, "from", FROM, "to", TO), Map.of("X-Request-Id", "req-it-123"));
        assertThat(echoed.requestIdHeader()).isEqualTo("req-it-123");
        assertThat(echoed.body().get("requestId").asText()).isEqualTo("req-it-123");

        Resp generated = get("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_A, "from", FROM, "to", TO));
        assertThat(generated.requestIdHeader()).matches("[0-9a-f-]{36}");
        assertThat(generated.body().get("requestId").asText()).isEqualTo(generated.requestIdHeader());
    }

    @Test
    void queriesDoNotModifyStoredRows() throws Exception {
        long reportsBefore = count("control.report");
        long windowsBefore = count("control.report_window");
        long samplesBefore = count("control.report_sample");

        for (String path : List.of("/internal/v1/traffic/summary", "/internal/v1/traffic/topn")) {
            Resp resp = get(path, params("agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO));
            assertThat(resp.status()).isEqualTo(200);
        }
        assertThat(get("/internal/v1/traffic/timeseries", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO)).status()).isEqualTo(200);
        assertThat(get("/internal/v1/traffic/windows", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "from", FROM, "to", TO)).status()).isEqualTo(200);
        assertThat(get("/internal/v1/traffic/samples", params(
                "agent_ids", AGENT_A + "," + AGENT_B, "window_start", FROM)).status()).isEqualTo(200);

        assertThat(count("control.report")).isEqualTo(reportsBefore);
        assertThat(count("control.report_window")).isEqualTo(windowsBefore);
        assertThat(count("control.report_sample")).isEqualTo(samplesBefore);
    }

    // ------------------------------------------------------------------ helpers

    private void assertPoint(JsonNode point, String bucketStart, String srcPrefix,
            long packets, long samples) {
        assertThat(point.get("bucket_start").asText()).isEqualTo(bucketStart);
        assertThat(point.get("group_by").asText()).isEqualTo("src_prefix");
        assertThat(point.get("src_prefix").asText()).isEqualTo(srcPrefix);
        assertThat(point.get("packets").asLong()).isEqualTo(packets);
        assertThat(point.get("samples").asLong()).isEqualTo(samples);
    }

    private long count(String table) {
        Long value = jdbc.queryForObject("select count(*) from " + table, Long.class);
        assertThat(value).isNotNull();
        return value;
    }

    private void insertAgent(String agentId) {
        jdbc.update("""
                insert into control.agent (agent_id, machine_id, cert_fingerprint, status, reported_cursor)
                values (?, ?, ?, 'active', 0)
                """, agentId, "machine-" + agentId, hex(hash(agentId.hashCode())));
    }

    private void insertWindow(String agentId, long windowId, Instant start, long configVersion,
            int v4Bits, int v6Bits, boolean complete, int rowCount) {
        jdbc.update("""
                insert into control.report_window (agent_id, window_id, window_ms, complete, window_start,
                    truncated, row_count, config_version, src_prefix_v4_bits, src_prefix_v6_bits)
                values (?, ?, 1000, ?, ?, false, ?, ?, ?, ?)
                """, agentId, windowId, complete, OffsetDateTime.ofInstant(start, ZoneOffset.UTC),
                rowCount, configVersion, (short) v4Bits, (short) v6Bits);
    }

    private void insertWindowWithoutStart(String agentId, long windowId, long configVersion,
            int v4Bits, int v6Bits) {
        jdbc.update("""
                insert into control.report_window (agent_id, window_id, window_ms, complete, window_start,
                    truncated, row_count, config_version, src_prefix_v4_bits, src_prefix_v6_bits)
                values (?, ?, 1000, false, null, false, 1, ?, ?, ?)
                """, agentId, windowId, configVersion, (short) v4Bits, (short) v6Bits);
    }

    private void insertReport(String agentId, long windowId, byte[] keyHash, long packets, int direction,
            int family, int action, int reason, int ruleIndex, byte[] srcPrefix, byte[] dstAddr,
            int dstPort, int protocol) {
        jdbc.update("""
                insert into control.report (agent_id, window_id, key_hash, packets,
                    first_seen_offset_ns, last_seen_offset_ns, sample_dropped, degraded, direction, family,
                    action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol)
                values (?, ?, ?, ?, 0, 0, false, false, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, agentId, windowId, keyHash, packets, (short) direction, (short) family,
                (short) action, reason, ruleIndex, srcPrefix, dstAddr, dstPort, (short) protocol);
    }

    private void insertSample(String agentId, long windowId, byte[] keyHash, String fiveTuple,
            long tsOffsetNs) {
        jdbc.update("""
                insert into control.report_sample (agent_id, window_id, key_hash, five_tuple, ts_offset_ns)
                values (?, ?, ?, ?, ?)
                """, agentId, windowId, keyHash, fiveTuple, tsOffsetNs);
    }

    private Resp get(String path, Map<String, String> query) throws Exception {
        return get(path, query, Map.of());
    }

    private Resp get(String path, Map<String, String> query, Map<String, String> headers)
            throws Exception {
        StringBuilder url = new StringBuilder("http://localhost:").append(port).append(path);
        String suffix = query.entrySet().stream()
                .map(e -> encode(e.getKey()) + "=" + encode(e.getValue()))
                .collect(Collectors.joining("&"));
        if (!suffix.isEmpty()) {
            url.append('?').append(suffix);
        }
        HttpRequest.Builder request = HttpRequest.newBuilder(URI.create(url.toString()))
                .timeout(java.time.Duration.ofSeconds(15))
                .GET();
        headers.forEach(request::header);
        HttpResponse<String> response = http.send(request.build(),
                HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
        return new Resp(response.statusCode(), JSON.readTree(response.body()),
                response.headers().firstValue("X-Request-Id").orElse(null));
    }

    private static Map<String, String> params(String... keyValues) {
        if (keyValues.length % 2 != 0) {
            throw new IllegalArgumentException("expected even number of parameters");
        }
        Map<String, String> params = new LinkedHashMap<>();
        for (int i = 0; i < keyValues.length; i += 2) {
            params.put(keyValues[i], keyValues[i + 1]);
        }
        return params;
    }

    private static String encode(String value) {
        return URLEncoder.encode(value, StandardCharsets.UTF_8);
    }

    private static byte[] hash(int fill) {
        byte[] bytes = new byte[32];
        Arrays.fill(bytes, (byte) fill);
        return bytes;
    }

    private static String hex(byte[] bytes) {
        StringBuilder out = new StringBuilder(bytes.length * 2);
        for (byte value : bytes) {
            out.append(Character.forDigit((value >> 4) & 0x0f, 16));
            out.append(Character.forDigit(value & 0x0f, 16));
        }
        return out.toString();
    }

    private static byte[] ipv4(String literal) {
        byte[] packed = new byte[16];
        String[] parts = literal.split("\\.");
        for (int i = 0; i < parts.length; i++) {
            packed[i] = (byte) Integer.parseInt(parts[i]);
        }
        return packed;
    }

    private static byte[] ipv6(String literal) {
        try {
            return java.net.InetAddress.getByName(literal).getAddress();
        } catch (java.net.UnknownHostException e) {
            throw new IllegalArgumentException("bad ipv6 literal: " + literal, e);
        }
    }

    private record Resp(int status, JsonNode body, String requestIdHeader) {
    }
}
