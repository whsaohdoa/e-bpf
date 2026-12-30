package dev.train0.cc.control.query;

import java.time.Instant;

/** Internal row types shared by the query repository and service. */
record GroupRow(String key, Integer ruleIndex, Integer action, Integer dstPort, String srcPrefix) {
}

record GroupAggregate(GroupRow group, long packets) {
}

record BucketAggregate(Instant bucketStart, GroupRow group, long packets) {
}

record WindowRow(String agentId, long windowId, Instant windowStart, int windowMs, boolean complete,
                 boolean truncated, int rowCount, long configVersion, int srcPrefixV4Bits, int srcPrefixV6Bits) {
    WindowKey key() {
        return new WindowKey(agentId, windowId);
    }
}

record WindowKey(String agentId, long windowId) {}

record RuleDecision(long configVersion, int ruleIndex, int action, int reason, long packets) {}

/**
 * One {@code report_sample} row joined with its {@code report} dimension row. Dimension fields are null
 * when the report row is missing (data inconsistency); such rows are skipped by the service.
 */
record SampleRow(String agentId, long windowId, Instant windowStart, byte[] keyHash, String fiveTuple,
                 long tsOffsetNs, Integer direction, Integer family, Integer action, Integer reason,
                 Integer ruleIndex, byte[] srcPrefix, int srcPrefixV4Bits, int srcPrefixV6Bits,
                 byte[] dstAddr, Integer dstPort, Integer protocol) {
}
