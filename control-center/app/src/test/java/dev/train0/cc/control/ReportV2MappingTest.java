package dev.train0.cc.control;

import static dev.train0.cc.control.TestFixtures.AGENT_ID;
import static dev.train0.cc.control.TestFixtures.GROUP_G1;
import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.catchThrowableOfType;

import com.google.protobuf.ByteString;
import io.grpc.ManagedChannel;
import io.grpc.Status;
import io.grpc.StatusRuntimeException;
import io.probe.control.agent.v2.Action;
import io.probe.control.agent.v2.AgentControlGrpc;
import io.probe.control.agent.v2.Aggregate;
import io.probe.control.agent.v2.Direction;
import io.probe.control.agent.v2.Family;
import io.probe.control.agent.v2.ReportWindowsRequest;
import io.probe.control.agent.v2.WindowReport;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfEnvironmentVariable;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.boot.grpc.test.autoconfigure.LocalGrpcServerPort;
import org.springframework.boot.test.context.SpringBootTest;
import org.springframework.jdbc.core.JdbcTemplate;

/**
 * Database mapping of the report v2 dimensions (plan-proto-v2.md §5.2, acceptance V7).
 *
 * <p>The aggregate dimensions land on {@code control.report}, the window-level metadata
 * ({@code config_version} and the two source-prefix lengths) lands on {@code control.report_window}
 * only, and any illegal dimension rejects the whole request with no row written at all.
 */
@SpringBootTest(
        webEnvironment = SpringBootTest.WebEnvironment.RANDOM_PORT,
        properties = {"spring.grpc.server.port=0"})
@EnabledIfEnvironmentVariable(named = "CC_IT_PG", matches = "1")
class ReportV2MappingTest {

    private static final long WINDOW_ID = 4100L;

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
    void aggregateDimensionsAreStoredFieldByField() {
        byte[] srcPrefix = TestFixtures.ipv4(192, 168, 1, 0);
        byte[] dstAddr = TestFixtures.ipv4(203, 0, 113, 9);
        Aggregate aggregate = TestFixtures.aggregateBuilder(11)
                .setPackets(5)
                .setFirstSeenOffsetNs(1_000)
                .setLastSeenOffsetNs(900_000_000)
                .setSampleDropped(true)
                .setDegraded(true)
                .setDirection(Direction.DIRECTION_EGRESS)
                .setFamily(Family.FAMILY_IPV4)
                .setAction(Action.ACTION_BLOCK)
                .setReason(17)
                .setRuleIndex(3)
                .setSrcPrefix(ByteString.copyFrom(srcPrefix))
                .setDstAddr(ByteString.copyFrom(dstAddr))
                .setDstPort(8443)
                .setProtocol(17)
                .build();
        WindowReport window = TestFixtures.windowBuilder(WINDOW_ID)
                .setConfigVersion(42L)
                .setSrcPrefixV4Bits(24)
                .setSrcPrefixV6Bits(0)
                .addAggregates(aggregate)
                .build();

        stub.reportWindows(ReportWindowsRequest.newBuilder().addWindows(window).build());

        Map<String, Object> row = jdbc.queryForMap("""
                select direction, family, action, reason, rule_index, src_prefix, dst_addr,
                       dst_port, protocol, sample_dropped, degraded
                from control.report
                where agent_id = ? and window_id = ?
                """, AGENT_ID, WINDOW_ID);
        assertThat(((Number) row.get("direction")).intValue())
                .isEqualTo(Direction.DIRECTION_EGRESS_VALUE);
        assertThat(((Number) row.get("family")).intValue()).isEqualTo(Family.FAMILY_IPV4_VALUE);
        assertThat(((Number) row.get("action")).intValue()).isEqualTo(Action.ACTION_BLOCK_VALUE);
        assertThat(((Number) row.get("reason")).intValue()).isEqualTo(17);
        assertThat(((Number) row.get("rule_index")).intValue()).isEqualTo(3);
        // Raw 16-byte network-order arrays are stored verbatim; the control plane never re-masks.
        assertThat((byte[]) row.get("src_prefix")).isEqualTo(srcPrefix);
        assertThat((byte[]) row.get("dst_addr")).isEqualTo(dstAddr);
        assertThat(((Number) row.get("dst_port")).intValue()).isEqualTo(8443);
        assertThat(((Number) row.get("protocol")).intValue()).isEqualTo(17);
        assertThat(row.get("sample_dropped")).isEqualTo(true);
        assertThat(row.get("degraded")).isEqualTo(true);

        Map<String, Object> header = jdbc.queryForMap("""
                select config_version, src_prefix_v4_bits, src_prefix_v6_bits
                from control.report_window
                where agent_id = ? and window_id = ?
                """, AGENT_ID, WINDOW_ID);
        assertThat(((Number) header.get("config_version")).longValue()).isEqualTo(42L);
        assertThat(((Number) header.get("src_prefix_v4_bits")).intValue()).isEqualTo(24);
        assertThat(((Number) header.get("src_prefix_v6_bits")).intValue()).isZero();

        // Window-level metadata must never be duplicated onto the aggregate rows.
        assertThat(columnCount("report", "config_version")).isZero();
        assertThat(columnCount("report", "src_prefix_v4_bits")).isZero();
        assertThat(columnCount("report", "src_prefix_v6_bits")).isZero();
    }

    @Test
    void invalidDimensionRejectsTheWindowWithoutAnyRows() {
        for (WindowReport invalid : invalidWindows()) {
            StatusRuntimeException failure = catchThrowableOfType(
                    () -> stub.reportWindows(ReportWindowsRequest.newBuilder()
                            .addWindows(invalid)
                            .build()),
                    StatusRuntimeException.class);

            assertThat(failure).as("invalid v2 payload must fail the RPC").isNotNull();
            assertThat(failure.getStatus().getCode()).isEqualTo(Status.Code.INVALID_ARGUMENT);
            assertThat(TestFixtures.errorCode(failure)).isEqualTo("report.malformed");
            assertThat(count("control.report")).isZero();
            assertThat(count("control.report_window")).isZero();
            assertThat(count("control.report_sample")).isZero();
        }
    }

    @Test
    void mixedBatchPersistsNeitherTheValidNorTheInvalidWindow() {
        WindowReport valid = TestFixtures.windowBuilder(1)
                .addAggregates(TestFixtures.aggregate(1, 2, 0, 10))
                .build();
        WindowReport invalid = TestFixtures.windowBuilder(2)
                .addAggregates(TestFixtures.aggregateBuilder(2)
                        .setFamilyValue(5)
                        .build())
                .build();

        StatusRuntimeException failure = catchThrowableOfType(
                () -> stub.reportWindows(ReportWindowsRequest.newBuilder()
                        .addWindows(valid)
                        .addWindows(invalid)
                        .build()),
                StatusRuntimeException.class);

        assertThat(failure).isNotNull();
        assertThat(failure.getStatus().getCode()).isEqualTo(Status.Code.INVALID_ARGUMENT);
        assertThat(TestFixtures.errorCode(failure)).isEqualTo("report.malformed");
        // Validation runs before the repository transaction: the valid window is not persisted
        // either, so a batch is all-or-nothing instead of partially written.
        assertThat(count("control.report")).isZero();
        assertThat(count("control.report_window")).isZero();
        assertThat(count("control.report_sample")).isZero();
    }

    private static List<WindowReport> invalidWindows() {
        List<WindowReport> windows = new ArrayList<>();
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setDirectionValue(0).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setDirectionValue(3).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setFamilyValue(5).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setActionValue(2).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1)
                .setSrcPrefix(ByteString.copyFrom(new byte[15])).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1)
                .setSrcPrefix(ByteString.copyFrom(new byte[17])).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1)
                .setDstAddr(ByteString.copyFrom(new byte[15])).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setDstPort(65536).build()));
        windows.add(windowWith(TestFixtures.aggregateBuilder(1).setProtocol(256).build()));
        windows.add(TestFixtures.windowBuilder(1).setSrcPrefixV4Bits(33).build());
        windows.add(TestFixtures.windowBuilder(1).setSrcPrefixV6Bits(129).build());
        windows.add(TestFixtures.windowBuilder(1).setConfigVersion(-1L).build());
        // A window that carries IPv4 rows must publish a 1..32 length, not the "absent family" 0.
        windows.add(TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(0)
                .addAggregates(TestFixtures.aggregateBuilder(1).build())
                .build());
        windows.add(TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(24)
                .setSrcPrefixV6Bits(64)
                .addAggregates(TestFixtures.aggregateBuilder(1).build())
                .addAggregates(TestFixtures.aggregateBuilder(2)
                        .setFamily(Family.FAMILY_IPV6)
                        .build())
                .build());
        return windows;
    }

    private static WindowReport windowWith(Aggregate aggregate) {
        return TestFixtures.windowBuilder(1).addAggregates(aggregate).build();
    }

    private int count(String table) {
        Integer value = jdbc.queryForObject(
                "select count(*) from " + table + " where agent_id = ?", Integer.class, AGENT_ID);
        return value == null ? 0 : value;
    }

    private int columnCount(String table, String column) {
        Integer value = jdbc.queryForObject("""
                select count(*) from information_schema.columns
                where table_schema = 'control' and table_name = ? and column_name = ?
                """, Integer.class, table, column);
        return value == null ? 0 : value;
    }
}
