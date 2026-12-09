package dev.train0.cc.control.query;

import static org.assertj.core.api.Assertions.assertThat;

import java.net.URI;
import java.net.URLEncoder;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.sql.Connection;
import java.time.Duration;
import java.time.Instant;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;
import java.util.stream.IntStream;

import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.TestInstance;
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.jdbc.core.ConnectionCallback;
import org.springframework.jdbc.core.JdbcTemplate;

import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;

/**
 * Seeds a realistic 1000-window corpus and measures {@code /summary} latency plus the query plans the
 * repository produces. Requires {@code CC_IT_PG=1} and a migrated control database.
 */
@SpringBootTest(webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT,
        properties = {"spring.grpc.server.port=0"})
@EnabledIfEnvironmentVariable(named = "CC_IT_PG", matches = "1")
@TestInstance(TestInstance.Lifecycle.PER_CLASS)
class QueryLatencyTest {

    private static final ObjectMapper JSON = new ObjectMapper();

    private static final List<String> AGENTS = IntStream.range(0, 20)
            .mapToObj(i -> String.format("agent-perf-%02d", i))
            .toList();
    private static final Instant BASE = Instant.parse("2026-10-01T00:00:00Z");
    private static final int WINDOW_COUNT = 1000;
    private static final int REPORTS_PER_WINDOW = 30;
    private static final int SAMPLES_PER_WINDOW = 20;
    private static final int[] DST_PORTS = {80, 443, 8080, 53};
    private static final String AGENT_IDS_CSV = String.join(",", AGENTS);

    private final HttpClient http = HttpClient.newBuilder()
            .connectTimeout(Duration.ofSeconds(5))
            .build();

    @Value("${local.server.port}")
    private int port;

    private JdbcTemplate jdbc;

    @Autowired
    void setJdbc(JdbcTemplate jdbc) {
        this.jdbc = jdbc;
    }

    @BeforeAll
    void seedCorpus() {
        deleteCorpus();
        for (String agent : AGENTS) {
            jdbc.update("""
                    insert into control.agent (agent_id, machine_id, cert_fingerprint, status, reported_cursor)
                    values (?, ?, ?, 'active', 0)
                    """, agent, "machine-" + agent, hex(agent.getBytes(StandardCharsets.UTF_8)));
        }

        List<Object[]> windows = new ArrayList<>(WINDOW_COUNT);
        List<Object[]> reports = new ArrayList<>(WINDOW_COUNT * REPORTS_PER_WINDOW);
        List<Object[]> samples = new ArrayList<>(WINDOW_COUNT * SAMPLES_PER_WINDOW);
        for (int k = 0; k < WINDOW_COUNT; k++) {
            String agent = AGENTS.get(k % AGENTS.size());
            long windowId = k / AGENTS.size() + 1L;
            Instant start = BASE.plusSeconds(k * 43L * 60L);
            windows.add(new Object[] {
                    agent, windowId, OffsetDateTime.ofInstant(start, ZoneOffset.UTC),
                    200L + (k % 100), (short) (k % 7), (short) 24, (short) 56});
            for (int i = 0; i < REPORTS_PER_WINDOW; i++) {
                int family = i < 15 ? 4 : 6;
                reports.add(new Object[] {
                        agent, windowId, hash(k * 100 + i), 10L + (i * 3L),
                        (short) (1 + i % 2), (short) family, (short) (i % 2), (i % 3 == 0 ? 5 : 0),
                        7 + (i % 5), prefix(family, k, i),
                        address(family, i), DST_PORTS[i % DST_PORTS.length],
                        (short) (i % 5 == 0 ? 17 : 6)});
                if (i < SAMPLES_PER_WINDOW) {
                    samples.add(new Object[] {
                            agent, windowId, hash(k * 100 + i),
                            "10.%d.%d.1:1234 -> 10.9.8.%d:8080 TCP"
                                    .formatted(k % 200, i, i % 200),
                            100L + i});
                }
            }
        }

        jdbc.batchUpdate("""
                insert into control.report_window (agent_id, window_id, window_ms, complete, window_start,
                    truncated, row_count, config_version, src_prefix_v4_bits, src_prefix_v6_bits)
                values (?, ?, 1000, true, ?, false, ?, ?, ?, ?)
                """, windows);
        jdbc.batchUpdate("""
                insert into control.report (agent_id, window_id, key_hash, packets,
                    first_seen_offset_ns, last_seen_offset_ns, sample_dropped, degraded, direction, family,
                    action, reason, rule_index, src_prefix, dst_addr, dst_port, protocol)
                values (?, ?, ?, ?, 0, 0, false, false, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """, reports);
        jdbc.batchUpdate("""
                insert into control.report_sample (agent_id, window_id, key_hash, five_tuple, ts_offset_ns)
                values (?, ?, ?, ?, ?)
                """, samples);

        jdbc.execute("ANALYZE control.report");
        jdbc.execute("ANALYZE control.report_window");
        jdbc.execute("ANALYZE control.report_sample");
    }

    @AfterAll
    void deleteCorpus() {
        jdbc.update("delete from control.report_sample where agent_id like 'agent-perf-%'");
        jdbc.update("delete from control.report where agent_id like 'agent-perf-%'");
        jdbc.update("delete from control.report_window where agent_id like 'agent-perf-%'");
        jdbc.update("delete from control.agent where agent_id like 'agent-perf-%'");
    }

    @Test
    void summaryP95StaysUnder500MsForThirtyDaySrcPrefixQuery() throws Exception {
        URI uri = uri("/internal/v1/traffic/summary", params(
                "agent_ids", AGENT_IDS_CSV,
                "from", BASE.toString(),
                "to", BASE.plus(Duration.ofDays(30)).toString(),
                "group_by", "src_prefix"));

        for (int i = 0; i < 10; i++) {
            JsonNode body = getJson(uri);
            assertThat(body.get("items").size()).isGreaterThan(0);
        }

        List<Long> samples = new ArrayList<>(20);
        for (int i = 0; i < 20; i++) {
            long start = System.nanoTime();
            JsonNode body = getJson(uri);
            long elapsedMs = (System.nanoTime() - start) / 1_000_000L;
            assertThat(body.get("items").size()).isGreaterThan(0);
            samples.add(elapsedMs);
        }

        List<Long> sorted = samples.stream().sorted().toList();
        long p50 = sorted.get(9);
        long p95 = sorted.get((int) Math.ceil(0.95 * sorted.size()) - 1);
        long max = sorted.get(sorted.size() - 1);
        System.out.printf("summary 30d src_prefix latency over %d runs: p50=%dms p95=%dms max=%dms%n",
                sorted.size(), p50, p95, max);
        assertThat(p95)
                .as("summary P95 must stay below 500ms (p50=%dms, p95=%dms, max=%dms)", p50, p95, max)
                .isLessThan(500L);
    }

    @Test
    void explainPlansShowTheDeclaredIndexes() {
        List<String> selectiveWindowsPlan = explain("""
                explain (analyze, buffers)
                select rw.agent_id, rw.window_id, rw.window_start, rw.window_ms, rw.complete,
                       rw.truncated, rw.row_count, rw.config_version, rw.src_prefix_v4_bits,
                       rw.src_prefix_v6_bits
                from control.report_window rw
                where rw.window_start is not null
                  and rw.window_start >= ? and rw.window_start < ?
                  and rw.agent_id = any(?)
                order by rw.window_start desc, rw.agent_id asc, rw.window_id desc
                limit 201
                """, ts(BASE.plus(Duration.ofHours(5))), ts(BASE.plus(Duration.ofHours(6))),
                agentArray(AGENTS.get(0)));

        System.out.println("EXPLAIN selective windows (1h, 1 agent):");
        selectiveWindowsPlan.forEach(line -> System.out.println("  " + line));
        assertThat(String.join("\n", selectiveWindowsPlan)).contains("report_window_agent_start_idx");

        List<String> reportProbePlan = explain("""
                explain (analyze, buffers)
                select r.agent_id, r.window_id, sum(r.packets)
                from control.report r
                where r.agent_id = any(?) and r.action = ?
                group by r.agent_id, r.window_id
                """, agentArray(AGENTS.toArray(String[]::new)), 1);

        System.out.println("EXPLAIN report probe (agents + action filter):");
        reportProbePlan.forEach(line -> System.out.println("  " + line));
        assertThat(String.join("\n", reportProbePlan))
                .as("report_agent_action_idx should be usable for agent+action probes")
                .containsAnyOf("report_agent_action_idx", "Bitmap Index Scan");

        List<String> fullRangePlan = explain("""
                explain (analyze, buffers)
                select r.family, r.src_prefix, rw.src_prefix_v4_bits, rw.src_prefix_v6_bits,
                       coalesce(sum(r.packets), 0)::bigint as packets
                from control.report_window rw
                join control.report r on r.agent_id = rw.agent_id and r.window_id = rw.window_id
                where rw.window_start is not null
                  and rw.window_start >= ? and rw.window_start < ?
                  and rw.agent_id = any(?)
                group by 1, 2, 3, 4
                order by packets desc, r.family asc, r.src_prefix asc
                limit 100
                """, ts(BASE), ts(BASE.plus(Duration.ofDays(30))), agentArray(AGENTS.toArray(String[]::new)));

        System.out.println("EXPLAIN full 30d summary (all 1000 windows in range):");
        fullRangePlan.forEach(line -> System.out.println("  " + line));
    }

    private static OffsetDateTime ts(Instant instant) {
        return OffsetDateTime.ofInstant(instant, ZoneOffset.UTC);
    }

    // ------------------------------------------------------------------ helpers

    private List<String> explain(String sql, Object... args) {
        return jdbc.queryForList(sql, String.class, args);
    }

    private java.sql.Array agentArray(String... agents) {
        return jdbc.execute((ConnectionCallback<java.sql.Array>) (Connection connection) ->
                connection.createArrayOf("text", agents));
    }

    private JsonNode getJson(URI uri) throws Exception {
        HttpRequest request = HttpRequest.newBuilder(uri)
                .timeout(Duration.ofSeconds(30))
                .GET()
                .build();
        HttpResponse<String> response = http.send(request,
                HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
        assertThat(response.statusCode()).isEqualTo(200);
        return JSON.readTree(response.body());
    }

    private URI uri(String path, Map<String, String> query) {
        String suffix = query.entrySet().stream()
                .map(e -> URLEncoder.encode(e.getKey(), StandardCharsets.UTF_8) + "="
                        + URLEncoder.encode(e.getValue(), StandardCharsets.UTF_8))
                .collect(Collectors.joining("&"));
        return URI.create("http://localhost:" + port + path + "?" + suffix);
    }

    private static Map<String, String> params(String... keyValues) {
        Map<String, String> params = new LinkedHashMap<>();
        for (int i = 0; i < keyValues.length; i += 2) {
            params.put(keyValues[i], keyValues[i + 1]);
        }
        return params;
    }

    private static byte[] hash(int value) {
        byte[] bytes = new byte[32];
        Arrays.fill(bytes, (byte) 0x5a);
        bytes[0] = (byte) (value >>> 24);
        bytes[1] = (byte) (value >>> 16);
        bytes[2] = (byte) (value >>> 8);
        bytes[3] = (byte) value;
        bytes[31] = (byte) (value & 0x7f);
        return bytes;
    }

    private static String hex(byte[] bytes) {
        StringBuilder out = new StringBuilder(bytes.length * 2);
        for (byte value : bytes) {
            out.append("%02x".formatted(value));
        }
        return out.toString();
    }

    private static byte[] prefix(int family, int window, int row) {
        byte[] packed = new byte[16];
        if (family == 4) {
            packed[0] = 10;
            packed[1] = (byte) (window % 200);
            packed[2] = (byte) (row % 16);
        } else {
            packed[0] = 0x20;
            packed[1] = 0x01;
            packed[2] = 0x0d;
            packed[3] = (byte) 0xb8;
            packed[4] = (byte) (window % 200);
            packed[5] = (byte) (row % 16);
        }
        return packed;
    }

    private static byte[] address(int family, int row) {
        byte[] packed = new byte[16];
        if (family == 4) {
            packed[0] = 10;
            packed[1] = 9;
            packed[2] = 8;
            packed[3] = (byte) row;
        } else {
            packed[0] = 0x20;
            packed[1] = 0x01;
            packed[2] = 0x0d;
            packed[3] = (byte) 0xb8;
            packed[4] = (byte) 0xff;
            packed[5] = (byte) 0xff;
            packed[15] = (byte) row;
        }
        return packed;
    }
}
