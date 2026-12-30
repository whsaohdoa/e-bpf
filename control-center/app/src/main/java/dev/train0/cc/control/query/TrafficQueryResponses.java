package dev.train0.cc.control.query;

import com.fasterxml.jackson.annotation.JsonInclude;
import com.fasterxml.jackson.annotation.JsonProperty;

import java.util.List;

/** Wire DTOs. Property names are part of the frozen contract in {@code docs/query-api.md}. */
public final class TrafficQueryResponses {

    private TrafficQueryResponses() {
    }

    public record ItemsResponse<T>(
            @JsonProperty("items") List<T> items,
            @JsonProperty("next_cursor") String nextCursor,
            @JsonProperty("requestId") String requestId) {
    }

    public record PointsResponse<T>(
            @JsonProperty("points") List<T> points,
            @JsonProperty("next_cursor") String nextCursor,
            @JsonProperty("requestId") String requestId) {
    }

    @JsonInclude(JsonInclude.Include.NON_NULL)
    public record SummaryItem(
            @JsonProperty("group_by") String groupBy,
            @JsonProperty("rule_index") Integer ruleIndex,
            @JsonProperty("action") Integer action,
            @JsonProperty("dst_port") Integer dstPort,
            @JsonProperty("src_prefix") String srcPrefix,
            @JsonProperty("packets") long packets,
            @JsonProperty("samples") long samples) {
    }

    @JsonInclude(JsonInclude.Include.NON_NULL)
    public record TimeseriesPoint(
            @JsonProperty("bucket_start") String bucketStart,
            @JsonProperty("group_by") String groupBy,
            @JsonProperty("rule_index") Integer ruleIndex,
            @JsonProperty("action") Integer action,
            @JsonProperty("dst_port") Integer dstPort,
            @JsonProperty("src_prefix") String srcPrefix,
            @JsonProperty("packets") long packets,
            @JsonProperty("samples") long samples) {
    }

    @JsonInclude(JsonInclude.Include.NON_NULL)
    public record TopNItem(
            @JsonProperty("rank") int rank,
            @JsonProperty("group_by") String groupBy,
            @JsonProperty("rule_index") Integer ruleIndex,
            @JsonProperty("action") Integer action,
            @JsonProperty("dst_port") Integer dstPort,
            @JsonProperty("src_prefix") String srcPrefix,
            @JsonProperty("packets") long packets,
            @JsonProperty("samples") long samples) {
    }

    public record WindowItem(
            @JsonProperty("agent_id") String agentId,
            @JsonProperty("window_id") long windowId,
            @JsonProperty("window_start") String windowStart,
            @JsonProperty("window_ms") int windowMs,
            @JsonProperty("complete") boolean complete,
            @JsonProperty("truncated") boolean truncated,
            @JsonProperty("row_count") int rowCount,
            @JsonProperty("config_version") long configVersion,
            @JsonProperty("src_prefix_v4_bits") int srcPrefixV4Bits,
            @JsonProperty("src_prefix_v6_bits") int srcPrefixV6Bits) {
    }

    public record WindowRuleItem(
            @JsonProperty("window") WindowItem window,
            @JsonProperty("rule_hits") List<RuleHit> ruleHits) {}

    public record RuleHit(
            @JsonProperty("config_version") long configVersion,
            @JsonProperty("rule_index") long ruleIndex,
            @JsonProperty("group_id") String groupId,
            @JsonProperty("rule_id") String ruleId,
            @JsonProperty("attribution") String attribution,
            @JsonProperty("action") int action,
            @JsonProperty("reason") long reason,
            @JsonProperty("packets") long packets) {}

    public record RuleSummaryItem(
            @JsonProperty("group_id") String groupId,
            @JsonProperty("rule_id") String ruleId,
            @JsonProperty("attribution") String attribution,
            @JsonProperty("action") int action,
            @JsonProperty("reason") long reason,
            @JsonProperty("packets") long packets,
            @JsonProperty("versions") List<RuleHit> versions) {}

    public record SampleItem(
            @JsonProperty("agent_id") String agentId,
            @JsonProperty("window_id") long windowId,
            @JsonProperty("window_start") String windowStart,
            @JsonProperty("key_hash") String keyHash,
            @JsonProperty("five_tuple") String fiveTuple,
            @JsonProperty("ts_offset_ns") long tsOffsetNs,
            @JsonProperty("direction") Integer direction,
            @JsonProperty("family") Integer family,
            @JsonProperty("action") Integer action,
            @JsonProperty("reason") Integer reason,
            @JsonProperty("rule_index") Integer ruleIndex,
            @JsonProperty("src_prefix") String srcPrefix,
            @JsonProperty("dst_addr") String dstAddr,
            @JsonProperty("dst_port") Integer dstPort,
            @JsonProperty("protocol") Integer protocol) {
    }

    /** Error body; {@code requestId} stays camelCase like the existing control-plane error envelope. */
    public record ErrorResponse(
            @JsonProperty("code") String code,
            @JsonProperty("detail") String detail,
            @JsonProperty("requestId") String requestId) {
    }
}
