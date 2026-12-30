package dev.train0.cc.control.query;

import dev.train0.cc.control.query.TrafficQueryResponses.RuleHit;
import dev.train0.cc.control.query.TrafficQueryResponses.RuleSummaryItem;
import dev.train0.cc.control.repo.ConfigRepository;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Isolation;
import org.springframework.transaction.annotation.Transactional;

import java.time.Instant;
import java.time.format.DateTimeFormatter;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.stream.Collectors;
import java.util.stream.Stream;

/**
 * Query orchestration: parse/validate, run the two independent aggregations (packets and sample counts),
 * assemble DTOs. Read-only: no writes, no caching.
 */
@Service
public class TrafficQueryService {

    private static final Logger log = LoggerFactory.getLogger(TrafficQueryService.class);
    private static final DateTimeFormatter ISO = DateTimeFormatter.ISO_INSTANT;

    private final TrafficQueryRepository repository;
    private final ConfigRepository configs;

    public TrafficQueryService(TrafficQueryRepository repository, ConfigRepository configs) {
        this.repository = repository;
        this.configs = configs;
    }

    @Transactional(readOnly = true)
    public TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.SummaryItem> summary(
            Map<String, String> query, String requestId) {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(query.get("from"), query.get("to"));
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        Dimension dimension = TrafficQueryParser.dimension(query.get("group_by"), Dimension.SRC_PREFIX, "group_by");
        int limit = TrafficQueryParser.limit(query.get("limit"), 100, 200);
        TrafficQueryParser.QueryFilters filters = TrafficQueryParser.filters(query);

        List<GroupAggregate> aggregates = repository.aggregateGroups(
                dimension, filters, agentIds, range.from(), range.to(), limit);
        Map<String, Long> samples = repository.sampleCounts(
                dimension, null, filters, agentIds, range.from(), range.to());

        List<TrafficQueryResponses.SummaryItem> items = new ArrayList<>(aggregates.size());
        for (GroupAggregate aggregate : aggregates) {
            GroupRow group = aggregate.group();
            items.add(new TrafficQueryResponses.SummaryItem(
                    dimension.key(), group.ruleIndex(), group.action(), group.dstPort(), group.srcPrefix(),
                    aggregate.packets(), samples.getOrDefault(group.key(), 0L)));
        }
        return new TrafficQueryResponses.ItemsResponse<>(items, null, requestId);
    }

    @Transactional(readOnly = true)
    public TrafficQueryResponses.PointsResponse<TrafficQueryResponses.TimeseriesPoint> timeseries(
            Map<String, String> query, String requestId) {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(query.get("from"), query.get("to"));
        TrafficQueryParser.Interval interval = TrafficQueryParser.interval(query.get("interval"));
        TrafficQueryParser.assertBucketBudget(range, interval);
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        Dimension dimension = TrafficQueryParser.dimension(query.get("group_by"), Dimension.SRC_PREFIX, "group_by");
        TrafficQueryParser.QueryFilters filters = TrafficQueryParser.filters(query);

        List<BucketAggregate> aggregates = repository.aggregateBuckets(
                dimension, interval, filters, agentIds, range.from(), range.to(),
                TrafficQueryParser.MAX_POINTS + 1);
        if (aggregates.size() > TrafficQueryParser.MAX_POINTS) {
            throw TrafficQueryException.invalidRange(
                    "time bucket count exceeds 2000; narrow the range or increase interval");
        }
        Map<String, Long> samples = repository.sampleCounts(
                dimension, interval, filters, agentIds, range.from(), range.to());

        List<TrafficQueryResponses.TimeseriesPoint> points = new ArrayList<>(aggregates.size());
        for (BucketAggregate aggregate : aggregates) {
            GroupRow group = aggregate.group();
            String key = epochMicros(aggregate.bucketStart()) + "|" + group.key();
            points.add(new TrafficQueryResponses.TimeseriesPoint(
                    ISO.format(aggregate.bucketStart()), dimension.key(), group.ruleIndex(), group.action(),
                    group.dstPort(), group.srcPrefix(), aggregate.packets(), samples.getOrDefault(key, 0L)));
        }
        return new TrafficQueryResponses.PointsResponse<>(points, null, requestId);
    }

    @Transactional(readOnly = true)
    public TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.TopNItem> topn(
            Map<String, String> query, String requestId) {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(query.get("from"), query.get("to"));
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        Dimension dimension = TrafficQueryParser.dimension(query.get("by"), Dimension.RULE, "by");
        int limit = TrafficQueryParser.limit(query.get("limit"), 20, 100);
        TrafficQueryParser.QueryFilters filters = TrafficQueryParser.filters(query);

        List<GroupAggregate> aggregates = repository.aggregateGroups(
                dimension, filters, agentIds, range.from(), range.to(), limit);
        Map<String, Long> samples = repository.sampleCounts(
                dimension, null, filters, agentIds, range.from(), range.to());

        List<TrafficQueryResponses.TopNItem> items = new ArrayList<>(aggregates.size());
        int rank = 1;
        for (GroupAggregate aggregate : aggregates) {
            GroupRow group = aggregate.group();
            items.add(new TrafficQueryResponses.TopNItem(
                    rank++, dimension.key(), group.ruleIndex(), group.action(), group.dstPort(),
                    group.srcPrefix(), aggregate.packets(), samples.getOrDefault(group.key(), 0L)));
        }
        return new TrafficQueryResponses.ItemsResponse<>(items, null, requestId);
    }

    @Transactional(readOnly = true)
    public TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.WindowItem> windows(
            Map<String, String> query, String requestId) {
        WindowPage page = windowPage(query);
        return new TrafficQueryResponses.ItemsResponse<>(
                page.rows().stream().map(TrafficQueryService::toWindowItem).toList(),
                page.nextCursor(), requestId);
    }

    @Transactional(readOnly = true, isolation = Isolation.REPEATABLE_READ)
    public TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.WindowRuleItem> windowRules(
            Map<String, String> query, String requestId) {
        WindowPage page = windowPage(query);
        Map<WindowKey, List<RuleDecision>> decisions = repository.windowDecisions(page.rows());
        RuleAttribution attribution = attribution(decisions.values().stream().flatMap(List::stream));
        var items = page.rows().stream().map(row -> new TrafficQueryResponses.WindowRuleItem(
                toWindowItem(row), decisions.getOrDefault(row.key(), List.of()).stream()
                        .map(attribution::resolve).toList())).toList();
        return new TrafficQueryResponses.ItemsResponse<>(items, page.nextCursor(), requestId);
    }

    @Transactional(readOnly = true, isolation = Isolation.REPEATABLE_READ)
    public TrafficQueryResponses.ItemsResponse<RuleSummaryItem> ruleSummary(
            Map<String, String> query, String requestId) {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(query.get("from"), query.get("to"));
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        int limit = TrafficQueryParser.limit(query.get("limit"), 100, 200);
        List<RuleDecision> decisions = repository.rangeDecisions(agentIds, range.from(), range.to());
        RuleAttribution attribution = attribution(decisions.stream());
        var groups = decisions.stream().map(attribution::resolve)
                .collect(Collectors.groupingBy(RuleSummaryKey::of, LinkedHashMap::new, Collectors.toList()));
        var items = groups.entrySet().stream().map(entry -> {
            RuleSummaryKey key = entry.getKey();
            List<RuleHit> versions = entry.getValue();
            long packets = versions.stream().mapToLong(RuleHit::packets).reduce(0L, Math::addExact);
            return new RuleSummaryItem(key.groupId(), key.ruleId(), key.attribution(),
                    key.action(), key.reason(), packets, versions);
        }).sorted(Comparator.comparingLong(RuleSummaryItem::packets).reversed()).limit(limit).toList();
        return new TrafficQueryResponses.ItemsResponse<>(items, null, requestId);
    }

    private RuleAttribution attribution(Stream<RuleDecision> decisions) {
        var versions = decisions.filter(d -> d.configVersion() > 0 && d.ruleIndex() != 0)
                .map(RuleDecision::configVersion).collect(Collectors.toSet());
        return new RuleAttribution(configs.documents(versions));
    }

    private record RuleSummaryKey(String groupId, String ruleId, String attribution, int action, long reason,
                                  Long unresolvedVersion, Long unresolvedIndex) {
        static RuleSummaryKey of(RuleHit hit) {
            boolean unresolved = "unresolved".equals(hit.attribution());
            return new RuleSummaryKey(hit.groupId(), hit.ruleId(), hit.attribution(), hit.action(), hit.reason(),
                    unresolved ? hit.configVersion() : null, unresolved ? hit.ruleIndex() : null);
        }
    }

    private WindowPage windowPage(Map<String, String> query) {
        TrafficQueryParser.TimeRange range = TrafficQueryParser.range(query.get("from"), query.get("to"));
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        int limit = TrafficQueryParser.limit(query.get("limit"), 100, 200);
        CursorCodec.WindowsCursor cursor = decodeWindowsCursor(query.get("cursor"));

        List<WindowRow> rows = repository.windows(
                agentIds, range.from(), range.to(), limit + 1, cursor);
        boolean hasNext = rows.size() > limit;
        List<WindowRow> page = hasNext ? rows.subList(0, limit) : rows;

        String nextCursor = hasNext
                ? CursorCodec.encodeWindows(page.get(page.size() - 1).windowStart(),
                        page.get(page.size() - 1).agentId(), page.get(page.size() - 1).windowId())
                : null;
        return new WindowPage(page, nextCursor);
    }

    private record WindowPage(List<WindowRow> rows, String nextCursor) {}

    private static TrafficQueryResponses.WindowItem toWindowItem(WindowRow row) {
        return new TrafficQueryResponses.WindowItem(
                row.agentId(), row.windowId(), ISO.format(row.windowStart()), row.windowMs(),
                row.complete(), row.truncated(), row.rowCount(), row.configVersion(),
                row.srcPrefixV4Bits(), row.srcPrefixV6Bits());
    }

    @Transactional(readOnly = true)
    public TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.SampleItem> samples(
            Map<String, String> query, String requestId) {
        String agentIds = TrafficQueryParser.agentIdsCsv(query.get("agent_ids"));
        Instant windowStart = TrafficQueryParser.instant(query.get("window_start"), "window_start");
        int limit = TrafficQueryParser.limit(query.get("limit"), 100, 200);
        CursorCodec.SamplesCursor cursor = decodeSamplesCursor(query.get("cursor"));
        Long windowId = TrafficQueryParser.optionalWindowId(query.get("window_id"));

        List<SampleRow> rows = repository.samples(agentIds, windowStart, windowId, limit + 1, cursor);
        boolean hasMoreRaw = rows.size() > limit;

        List<TrafficQueryResponses.SampleItem> items = new ArrayList<>(Math.min(rows.size(), limit));
        for (SampleRow row : rows) {
            if (items.size() >= limit) {
                break;
            }
            if (row.family() == null) {
                log.warn("skipping sample row without report dimensions: agent_id={} window_id={} key_hash={}",
                        row.agentId(), row.windowId(), IpFormat.keyHashHex(row.keyHash()));
                continue;
            }
            items.add(toSampleItem(row));
        }

        String nextCursor = null;
        if (hasMoreRaw) {
            if (!items.isEmpty()) {
                TrafficQueryResponses.SampleItem last = items.get(items.size() - 1);
                nextCursor = CursorCodec.encodeSamples(last.agentId(), last.windowId(), last.keyHash(),
                        last.tsOffsetNs());
            } else {
                SampleRow lastRaw = rows.get(rows.size() - 1);
                nextCursor = CursorCodec.encodeSamples(lastRaw.agentId(), lastRaw.windowId(),
                        IpFormat.keyHashHex(lastRaw.keyHash()), lastRaw.tsOffsetNs());
            }
        }
        return new TrafficQueryResponses.ItemsResponse<>(items, nextCursor, requestId);
    }

    private static TrafficQueryResponses.SampleItem toSampleItem(SampleRow row) {
        int family = row.family();
        int bits = family == 4 ? row.srcPrefixV4Bits() : row.srcPrefixV6Bits();
        return new TrafficQueryResponses.SampleItem(
                row.agentId(), row.windowId(), ISO.format(row.windowStart()),
                IpFormat.keyHashHex(row.keyHash()), row.fiveTuple(), row.tsOffsetNs(),
                row.direction(), row.family(), row.action(), row.reason(), row.ruleIndex(),
                IpFormat.formatCidr(family, row.srcPrefix(), bits),
                IpFormat.formatAddress(family, row.dstAddr()),
                row.dstPort(), row.protocol());
    }

    private static CursorCodec.WindowsCursor decodeWindowsCursor(String raw) {
        if (raw == null || raw.isBlank()) {
            return null;
        }
        return CursorCodec.decodeWindows(raw);
    }

    private static CursorCodec.SamplesCursor decodeSamplesCursor(String raw) {
        if (raw == null || raw.isBlank()) {
            return null;
        }
        return CursorCodec.decodeSamples(raw);
    }

    private static long epochMicros(Instant instant) {
        return instant.getEpochSecond() * 1_000_000L + instant.getNano() / 1_000L;
    }
}
