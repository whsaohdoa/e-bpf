package dev.train0.cc.control;

import static dev.train0.cc.control.TestFixtures.AGENT_ID;
import static dev.train0.cc.control.TestFixtures.GROUP_G1;
import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatThrownBy;

import io.grpc.ManagedChannel;
import io.probe.control.agent.v2.AgentControlGrpc;
import io.probe.control.agent.v2.ReportWindowsRequest;
import io.probe.control.agent.v2.ReportWindowsResponse;
import io.probe.control.agent.v2.WindowReport;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.boot.grpc.test.autoconfigure.LocalGrpcServerPort;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.dao.DataIntegrityViolationException;
import org.springframework.jdbc.core.JdbcTemplate;

/**
 * Sample intake of {@code ReportWindows} (design §8 E8-5, contract §5.5).
 *
 * <p>The control plane stores the 32 black-box {@code key_hash} bytes as sent, so these tests assert
 * the exact stored fields instead of recomputing anything: a sample row has to carry the same
 * {@code key_hash}, {@code five_tuple} and {@code ts_offset_ns} as the request, and a replay of the
 * same batch must not duplicate rows. The empty-tombstone cursor case (a complete window with no
 * aggregates and no samples still advances the cursor) is already covered by
 * {@link ReportCursorTest#windowWithoutAggregatesStillAdvancesTheCursor()} and is intentionally not
 * duplicated here.
 */
@SpringBootTest(
        webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT,
        properties = {"spring.grpc.server.port=0"})
@EnabledIfEnvironmentVariable(named = "CC_IT_PG", matches = "1")
class ReportSamplesTest {

    private static final long WINDOW_ID = 41L;

    @LocalGrpcServerPort
    private int grpcPort;

    @Autowired
    private JdbcTemplate jdbc;

    private ManagedChannel channel;
    private AgentControlGrpc.AgentControlBlockingStub stub;

    @BeforeEach
    void setUp() throws Exception {
        TestFixtures.assumeTlsAvailable();
        TestFixtures.seedAgent(jdbc, AgentPrincipal.STATUS_ACTIVE, GROUP_G1);
        channel = TestFixtures.channel(grpcPort);
        stub = TestFixtures.stub(channel);
    }

    @AfterEach
    void tearDown() {
        TestFixtures.shutdown(channel);
        TestFixtures.cleanup(jdbc);
    }

    @Test
    void samplesAreStoredFieldByField() {
        WindowReport window = TestFixtures.window(WINDOW_ID).toBuilder()
                .addAggregates(TestFixtures.aggregate(21, 7, 100, 900_000_000))
                .addSamples(TestFixtures.sample(21, "10.0.0.1:1234->10.0.0.2:80 tcp", 1_000))
                .addSamples(TestFixtures.sample(22, "10.0.0.3:5555->10.0.0.4:443 tcp", 2_000))
                .build();

        ReportWindowsResponse response = stub.reportWindows(request(window));

        assertThat(response.getAccepted()).isEqualTo(1);
        assertThat(response.getDuplicates()).isZero();
        assertThat(response.getRejected()).isZero();
        assertThat(count("control.report_sample")).isEqualTo(2);
        assertThat(count("control.report")).isEqualTo(1);
        assertThat(rowCount(WINDOW_ID)).isEqualTo(1);

        List<Map<String, Object>> samples = jdbc.queryForList("""
                select key_hash, five_tuple, ts_offset_ns
                from control.report_sample
                where agent_id = ? and window_id = ?
                order by ts_offset_ns
                """, AGENT_ID, WINDOW_ID);
        assertThat(samples).hasSize(2);
        assertSampleRow(samples.get(0), 21, "10.0.0.1:1234->10.0.0.2:80 tcp", 1_000L);
        assertSampleRow(samples.get(1), 22, "10.0.0.3:5555->10.0.0.4:443 tcp", 2_000L);
    }

    @Test
    void replayOfIdenticalSamplesIsAllDuplicates() {
        WindowReport window = TestFixtures.window(WINDOW_ID).toBuilder()
                .addAggregates(TestFixtures.aggregate(21, 7, 100, 900_000_000))
                .addSamples(TestFixtures.sample(21, "10.0.0.1:1234->10.0.0.2:80 tcp", 1_000))
                .addSamples(TestFixtures.sample(22, "10.0.0.3:5555->10.0.0.4:443 tcp", 2_000))
                .build();

        stub.reportWindows(request(window));
        ReportWindowsResponse replay = stub.reportWindows(request(window));

        assertThat(replay.getAccepted()).isZero();
        assertThat(replay.getDuplicates()).isEqualTo(1);
        assertThat(replay.getRejected()).isZero();
        assertThat(count("control.report_window")).isEqualTo(1);
        assertThat(count("control.report")).isEqualTo(1);
        assertThat(count("control.report_sample")).isEqualTo(2);
        assertThat(rowCount(WINDOW_ID)).as("replay must not inflate row_count").isEqualTo(1);
    }

    @Test
    void truncatedWindowAndSampleDroppedAggregateRoundTrip() {
        WindowReport window = TestFixtures.window(WINDOW_ID).toBuilder()
                .setTruncated(true)
                .addAggregates(TestFixtures.aggregate(21, 7, 100, 900_000_000).toBuilder()
                        .setSampleDropped(true)
                        .build())
                .build();

        ReportWindowsResponse response = stub.reportWindows(request(window));

        assertThat(response.getAccepted()).isEqualTo(1);
        assertThat(jdbc.queryForObject("""
                select truncated from control.report_window where agent_id = ? and window_id = ?
                """, Boolean.class, AGENT_ID, WINDOW_ID)).isTrue();
        assertThat(jdbc.queryForObject("""
                select sample_dropped from control.report where agent_id = ? and window_id = ?
                """, Boolean.class, AGENT_ID, WINDOW_ID)).isTrue();
        assertThat(count("control.report_sample")).isZero();
    }

    @Test
    void keyHashLengthIsEnforcedByTheSchema() {
        // A parent window first: control.report has a composite FK to report_window.
        stub.reportWindows(request(TestFixtures.window(WINDOW_ID)));

        assertThatThrownBy(() -> insertAggregate(31))
                .as("report.key_hash must reject 31 bytes")
                .isInstanceOf(DataIntegrityViolationException.class);
        assertThatThrownBy(() -> insertAggregate(33))
                .as("report.key_hash must reject 33 bytes")
                .isInstanceOf(DataIntegrityViolationException.class);
        assertThatThrownBy(() -> insertSample(31))
                .as("report_sample.key_hash must reject 31 bytes")
                .isInstanceOf(DataIntegrityViolationException.class);
        assertThatThrownBy(() -> insertSample(33))
                .as("report_sample.key_hash must reject 33 bytes")
                .isInstanceOf(DataIntegrityViolationException.class);

        insertSample(32);
        assertThat(count("control.report_sample")).isEqualTo(1);
    }

    @Test
    void windowNearLongMaxDoesNotOverflowTheRetentionCheck() {
        long cursor = Long.MAX_VALUE - 500;
        ReportWindowsResponse first = stub.reportWindows(request(TestFixtures.window(cursor)));
        assertThat(first.getAccepted()).isEqualTo(1);
        assertThat(first.getLastWindowId()).isEqualTo(cursor);

        // 400 behind the cursor: inside the retention window. The old
        // `windowId + WINDOW_RETENTION < cursor` comparison overflowed here and
        // rejected a fresh window, so this must be accepted, not rejected.
        long fresh = Long.MAX_VALUE - 100;
        ReportWindowsResponse nearMax = stub.reportWindows(request(TestFixtures.window(fresh)));
        assertThat(nearMax.getAccepted()).isEqualTo(1);
        assertThat(nearMax.getDuplicates()).isZero();
        assertThat(nearMax.getRejected()).isZero();
        assertThat(nearMax.getLastWindowId()).isEqualTo(fresh);

        // A window genuinely more than WINDOW_RETENTION behind the cursor is
        // still rejected, proving the overflow-safe form kept the old semantics.
        long stale = Long.MAX_VALUE - 5_000;
        ReportWindowsResponse tooOld = stub.reportWindows(request(TestFixtures.window(stale)));
        assertThat(tooOld.getAccepted()).isZero();
        assertThat(tooOld.getRejected()).isEqualTo(1);
        assertThat(tooOld.getRejectedWindows(0).getWindowId()).isEqualTo(stale);
        assertThat(tooOld.getRejectedWindows(0).getErrorCode()).isEqualTo("report.window_too_old");
        assertThat(tooOld.getLastWindowId()).isEqualTo(fresh);
    }

    private static ReportWindowsRequest request(WindowReport window) {
        return ReportWindowsRequest.newBuilder().addWindows(window).build();
    }

    private static void assertSampleRow(Map<String, Object> row, int keySeed, String fiveTuple,
            long tsOffsetNs) {
        assertThat((byte[]) row.get("key_hash"))
                .hasSize(32)
                .isEqualTo(TestFixtures.keyHash(keySeed).toByteArray());
        assertThat(row.get("five_tuple")).isEqualTo(fiveTuple);
        assertThat(((Number) row.get("ts_offset_ns")).longValue()).isEqualTo(tsOffsetNs);
    }

    private void insertAggregate(int keyHashLength) {
        // Every v2 dimension is NOT NULL, so the schema probe has to supply legal values; only the
        // key-hash width varies, which is what the CHECK constraint under test rejects.
        jdbc.update("""
                insert into control.report
                    (agent_id, window_id, key_hash, packets, first_seen_offset_ns,
                     last_seen_offset_ns, direction, family, action, reason, rule_index,
                     src_prefix, dst_addr, dst_port, protocol)
                values (?, ?, ?, 0, 0, 0, 1, 4, 0, 0, 0, ?, ?, 0, 0)
                """, AGENT_ID, WINDOW_ID, new byte[keyHashLength], new byte[16], new byte[16]);
    }

    private void insertSample(int keyHashLength) {
        jdbc.update("""
                insert into control.report_sample
                    (agent_id, window_id, key_hash, five_tuple, ts_offset_ns)
                values (?, ?, ?, 'schema-check', 0)
                """, AGENT_ID, WINDOW_ID, new byte[keyHashLength]);
    }

    private int count(String table) {
        Integer value = jdbc.queryForObject("select count(*) from " + table + " where agent_id = ?",
                Integer.class, AGENT_ID);
        return value == null ? 0 : value;
    }

    private int rowCount(long windowId) {
        Integer value = jdbc.queryForObject("""
                select row_count from control.report_window where agent_id = ? and window_id = ?
                """, Integer.class, AGENT_ID, windowId);
        return value == null ? 0 : value;
    }
}
