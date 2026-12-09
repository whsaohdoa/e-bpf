package dev.train0.cc.control;

import static org.assertj.core.api.Assertions.assertThat;
import static org.assertj.core.api.Assertions.assertThatCode;
import static org.assertj.core.api.Assertions.catchThrowable;

import com.google.protobuf.ByteString;
import io.grpc.Status;
import io.probe.control.agent.v2.Action;
import io.probe.control.agent.v2.Aggregate;
import io.probe.control.agent.v2.Direction;
import io.probe.control.agent.v2.Family;
import io.probe.control.agent.v2.WindowReport;
import java.util.List;
import org.junit.jupiter.api.Test;

/**
 * Pure unit coverage of {@link AgentControlService#validateWindowShape}: every illegal v2 dimension
 * must fail the whole request with {@code INVALID_ARGUMENT}/{@code report.malformed} before the
 * repository is reached. These tests need no database and no TLS, so they guard the validation
 * matrix even when the {@code CC_IT_PG} integration tests are skipped; the "nothing was written"
 * half of acceptance V7 lives in {@link ReportV2MappingTest}.
 */
class ReportValidationTest {

    @Test
    void validIngressIpv4WindowPassesValidation() {
        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(
                TestFixtures.windowBuilder(1)
                        .addAggregates(validAggregate())
                        .build())))
                .doesNotThrowAnyException();
    }

    @Test
    void directionUnspecifiedIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setDirectionValue(0)
                .build()), "direction");
    }

    @Test
    void unknownDirectionValueIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setDirectionValue(3)
                .build()), "direction");
    }

    @Test
    void egressDirectionIsAccepted() {
        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(windowWith(
                TestFixtures.aggregateBuilder(1)
                        .setDirection(Direction.DIRECTION_EGRESS)
                        .build()))))
                .doesNotThrowAnyException();
    }

    @Test
    void unknownFamilyValueIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setFamilyValue(5)
                .build()), "family");
    }

    @Test
    void ipv6FamilyIsAccepted() {
        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(
                TestFixtures.windowBuilder(1)
                        .setSrcPrefixV4Bits(0)
                        .setSrcPrefixV6Bits(64)
                        .addAggregates(TestFixtures.aggregateBuilder(1)
                                .setFamily(Family.FAMILY_IPV6)
                                .build())
                        .build())))
                .doesNotThrowAnyException();
    }

    @Test
    void zeroPrefixBitsAreAllowedWhenTheFamilyIsAbsent() {
        WindowReport window = TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(0)
                .setSrcPrefixV6Bits(64)
                .addAggregates(TestFixtures.aggregateBuilder(1)
                        .setFamily(Family.FAMILY_IPV6)
                        .build())
                .build();

        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(window)))
                .doesNotThrowAnyException();
    }

    @Test
    void unknownActionValueIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setActionValue(2)
                .build()), "action");
    }

    @Test
    void blockActionIsAccepted() {
        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(windowWith(
                TestFixtures.aggregateBuilder(1)
                        .setAction(Action.ACTION_BLOCK)
                        .build()))))
                .doesNotThrowAnyException();
    }

    @Test
    void keyHashMustStay32Bytes() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setKeyHash(ByteString.copyFrom(new byte[31]))
                .build()), "key_hash");
    }

    @Test
    void srcPrefixMustBeExactly16Bytes() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setSrcPrefix(ByteString.copyFrom(new byte[15]))
                .build()), "src_prefix");
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setSrcPrefix(ByteString.copyFrom(new byte[17]))
                .build()), "src_prefix");
    }

    @Test
    void dstAddrMustBeExactly16Bytes() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setDstAddr(ByteString.copyFrom(new byte[15]))
                .build()), "dst_addr");
    }

    @Test
    void dstPortAbove16BitsIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setDstPort(65536)
                .build()), "dst_port");
    }

    @Test
    void protocolAbove8BitsIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setProtocol(256)
                .build()), "protocol");
    }

    @Test
    void reasonAbove8BitsIsRejected() {
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setReason(256)
                .build()), "reason");
    }

    @Test
    void ruleIndexThatDoesNotFitSigned32BitsIsRejected() {
        // A proto3 uint32 above 2^31-1 arrives as a negative Java int and cannot fit the column.
        assertRejected(windowWith(TestFixtures.aggregateBuilder(1)
                .setRuleIndex(-1)
                .build()), "rule_index");
    }

    @Test
    void srcPrefixV4BitsAbove32IsRejected() {
        assertRejected(TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(33)
                .build(), "src_prefix_v4_bits");
    }

    @Test
    void srcPrefixV6BitsAbove128IsRejected() {
        assertRejected(TestFixtures.windowBuilder(1)
                .setSrcPrefixV6Bits(129)
                .build(), "src_prefix_v6_bits");
    }

    @Test
    void negativeConfigVersionIsRejected() {
        // proto3 uint64 above 2^63-1 arrives as a negative Java long; it cannot be a version.
        assertRejected(TestFixtures.windowBuilder(1)
                .setConfigVersion(-1L)
                .build(), "config_version");
    }

    @Test
    void ipv4WindowWithZeroV4BitsIsRejected() {
        assertRejected(TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(0)
                .addAggregates(validAggregate())
                .build(), "src_prefix_v4_bits");
    }

    @Test
    void ipv6WindowWithZeroV6BitsIsRejected() {
        assertRejected(TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(0)
                .setSrcPrefixV6Bits(0)
                .addAggregates(TestFixtures.aggregateBuilder(1)
                        .setFamily(Family.FAMILY_IPV6)
                        .build())
                .build(), "src_prefix_v6_bits");
    }

    @Test
    void mixedFamiliesInOneWindowPassValidation() {
        // The data plane buckets every packet of one interval into the same window id, so an IPv4
        // aggregate and an IPv6 aggregate of the same interval share one WindowReport; each family
        // keeps its own prefix length in the window header.
        WindowReport window = TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(24)
                .setSrcPrefixV6Bits(64)
                .addAggregates(validAggregate())
                .addAggregates(TestFixtures.aggregateBuilder(2)
                        .setFamily(Family.FAMILY_IPV6)
                        .build())
                .build();

        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(window)))
                .doesNotThrowAnyException();
    }

    @Test
    void mixedFamilyWindowWithZeroBitsForAPresentFamilyIsRejected() {
        // Accepting the mix must not weaken the per-family prefix check.
        WindowReport window = TestFixtures.windowBuilder(1)
                .setSrcPrefixV4Bits(0)
                .setSrcPrefixV6Bits(64)
                .addAggregates(validAggregate())
                .addAggregates(TestFixtures.aggregateBuilder(2)
                        .setFamily(Family.FAMILY_IPV6)
                        .build())
                .build();

        assertRejected(window, "src_prefix_v4_bits");
    }

    @Test
    void boundaryValuesAreAccepted() {
        Aggregate ipv4 = TestFixtures.aggregateBuilder(1)
                .setDirection(Direction.DIRECTION_EGRESS)
                .setFamily(Family.FAMILY_IPV4)
                .setAction(Action.ACTION_BLOCK)
                .setReason(255)
                .setRuleIndex(Integer.MAX_VALUE)
                .setSrcPrefix(ByteString.copyFrom(new byte[16]))
                .setDstAddr(ByteString.copyFrom(new byte[16]))
                .setDstPort(65535)
                .setProtocol(255)
                .setSampleDropped(true)
                .setDegraded(true)
                .build();
        Aggregate ipv6 = TestFixtures.aggregateBuilder(2)
                .setFamily(Family.FAMILY_IPV6)
                .build();

        assertThatCode(() -> AgentControlService.validateWindowShape(List.of(
                TestFixtures.windowBuilder(1)
                        .setSrcPrefixV4Bits(32)
                        .addAggregates(ipv4)
                        .build(),
                TestFixtures.windowBuilder(2)
                        .setSrcPrefixV4Bits(0)
                        .setSrcPrefixV6Bits(128)
                        .addAggregates(ipv6)
                        .build())))
                .doesNotThrowAnyException();
    }

    @Test
    void oneInvalidWindowRejectsTheWholeBatch() {
        List<WindowReport> batch = List.of(
                TestFixtures.windowBuilder(1).addAggregates(validAggregate()).build(),
                windowWith(TestFixtures.aggregateBuilder(2)
                        .setFamilyValue(5)
                        .build(), 2));

        assertRejected(batch, "family");
    }

    private static Aggregate validAggregate() {
        return TestFixtures.aggregateBuilder(1)
                .setPackets(3)
                .setFirstSeenOffsetNs(0)
                .setLastSeenOffsetNs(10)
                .build();
    }

    private static WindowReport windowWith(Aggregate aggregate) {
        return windowWith(aggregate, 1);
    }

    private static WindowReport windowWith(Aggregate aggregate, long windowId) {
        return TestFixtures.windowBuilder(windowId).addAggregates(aggregate).build();
    }

    private static void assertRejected(WindowReport window, String field) {
        assertRejected(List.of(window), field);
    }

    private static void assertRejected(List<WindowReport> windows, String field) {
        Throwable thrown = catchThrowable(
                () -> AgentControlService.validateWindowShape(windows));

        assertThat(thrown)
                .as("illegal v2 report payload must be rejected")
                .isInstanceOf(AgentRpcException.class);
        AgentRpcException failure = (AgentRpcException) thrown;
        assertThat(failure.code()).isEqualTo(Status.Code.INVALID_ARGUMENT);
        assertThat(failure.errorCode()).isEqualTo("report.malformed");
        assertThat(failure.getMessage()).contains(field);
    }
}
