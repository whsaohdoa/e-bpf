package dev.train0.cc.control.repo;

import java.time.Instant;
import java.sql.Timestamp;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import org.springframework.jdbc.core.JdbcTemplate;
import org.springframework.stereotype.Repository;
import org.springframework.transaction.annotation.Transactional;

/**
 * JDBC access to the report intake tables ({@code report_window}, {@code report},
 * {@code report_sample}) plus the per-agent cursor exposed by {@code GetCursor}.
 *
 * <p>Intake is idempotent by construction: the agent may replay a window after a lost response, so
 * every insert is {@code on conflict do nothing} and the affected row count is what distinguishes a
 * first delivery from a duplicate. The window header is written before its aggregates because the
 * composite foreign key on {@code control.report} makes the order mandatory; a window with zero
 * aggregates is still a real window (the cursor has to advance over it).
 *
 * <p>The batch shape (count and ordering) is validated by {@code AgentControlService} before this
 * repository is called, so a bad batch never opens a transaction; everything below the service is
 * plain JDBC.
 */
@Repository
public class ReportRepository {

    /** A window this far behind the agent's stored cursor is expired and is never stored. */
    static final long WINDOW_RETENTION = 1000;

    private final JdbcTemplate jdbc;

    public ReportRepository(JdbcTemplate jdbc) {
        this.jdbc = jdbc;
    }

    /**
     * Highest window id this agent ever delivered.
     *
     * @return empty when the agent never delivered a window, which {@code GetCursor} reports as an
     *         absent optional field rather than as zero
     */
    public Optional<Long> maxWindowId(String agentId) {
        Long max = jdbc.queryForObject(
                "select max(window_id) from control.report_window where agent_id = ?",
                Long.class, agentId);
        return Optional.ofNullable(max);
    }

    /**
     * Stores one validated batch and reports what happened to every window.
     *
     * <p>Runs in one transaction so that a replay cannot observe a half-written window: the header,
     * its aggregates and its samples commit together, and the cursor update is guaranteed to be at
     * least as high as every window stored by this batch.
     *
     * @return counts that satisfy {@code accepted + duplicates + rejected == windows.size()}
     */
    @Transactional
    public Intake recordWindows(String agentId, List<WindowPayload> windows) {
        long cursor = jdbc.queryForObject("""
                select coalesce(max(window_id), 0)
                from control.report_window
                where agent_id = ?
                """, Long.class, agentId);

        int accepted = 0;
        int duplicates = 0;
        List<Long> rejectedWindowIds = new ArrayList<>();
        long highestWindowId = 0;
        for (WindowPayload window : windows) {
            // "More than WINDOW_RETENTION behind the cursor" must not be written as
            // `windowId + WINDOW_RETENTION < cursor`: since E8-4 a window id is
            // `boot_epoch << 40 | mono_window` and can reach 2^63-1, so the addition
            // overflows to a negative value and would reject fresh windows. Compare
            // against the saturating lower bound instead (contract §5.5.1). The
            // cursor is never negative (`coalesce(max(window_id), 0)`), so the
            // subtraction itself cannot overflow below zero.
            long oldestRetained = cursor > WINDOW_RETENTION ? cursor - WINDOW_RETENTION : 0L;
            if (window.windowId() < oldestRetained) {
                rejectedWindowIds.add(window.windowId());
                continue;
            }

            // Window metadata (config_version and the two source-prefix lengths) is written once,
            // on the window row only; the aggregate rows below carry only their own dimensions.
            int headerRows = jdbc.update("""
                    insert into control.report_window
                        (agent_id, window_id, window_ms, complete, window_start, truncated,
                         config_version, src_prefix_v4_bits, src_prefix_v6_bits)
                    values (?, ?, ?, ?, ?::timestamptz, ?, ?, ?, ?)
                    on conflict (agent_id, window_id) do nothing
                    """,
                    agentId, window.windowId(), window.windowMs(), window.complete(),
                    window.windowStart() == null ? null : Timestamp.from(window.windowStart()),
                    window.truncated(), window.configVersion(), window.srcPrefixV4Bits(),
                    window.srcPrefixV6Bits());

            int aggregateRows = 0;
            for (AggregatePayload aggregate : window.aggregates()) {
                aggregateRows += jdbc.update("""
                        insert into control.report
                            (agent_id, window_id, key_hash, packets, first_seen_offset_ns,
                             last_seen_offset_ns, sample_dropped, degraded,
                             direction, family, action, reason, rule_index,
                             src_prefix, dst_addr, dst_port, protocol)
                        values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        on conflict (agent_id, window_id, key_hash) do nothing
                        """,
                        agentId, window.windowId(), aggregate.keyHash(), aggregate.packets(),
                        aggregate.firstSeenOffsetNs(), aggregate.lastSeenOffsetNs(),
                        aggregate.sampleDropped(), aggregate.degraded(), aggregate.direction(),
                        aggregate.family(), aggregate.action(), aggregate.reason(),
                        aggregate.ruleIndex(), aggregate.srcPrefix(), aggregate.dstAddr(),
                        aggregate.dstPort(), aggregate.protocol());
            }

            int sampleRows = 0;
            for (SamplePayload sample : window.samples()) {
                sampleRows += jdbc.update("""
                        insert into control.report_sample
                            (agent_id, window_id, key_hash, five_tuple, ts_offset_ns)
                        values (?, ?, ?, ?, ?)
                        on conflict (agent_id, window_id, key_hash, ts_offset_ns) do nothing
                        """,
                        agentId, window.windowId(), sample.keyHash(), sample.fiveTuple(),
                        sample.tsOffsetNs());
            }

            if (headerRows + aggregateRows + sampleRows == 0) {
                duplicates++;
            } else {
                accepted++;
                if (aggregateRows > 0) {
                    jdbc.update("""
                            update control.report_window
                            set row_count = row_count + ?
                            where agent_id = ? and window_id = ?
                            """, aggregateRows, agentId, window.windowId());
                }
            }
            highestWindowId = Math.max(highestWindowId, window.windowId());
        }

        if (accepted + duplicates > 0) {
            jdbc.update("""
                    update control.agent
                    set reported_cursor = GREATEST(reported_cursor, ?)
                    where agent_id = ?
                    """, highestWindowId, agentId);
        }

        long lastWindowId = jdbc.queryForObject("""
                select coalesce(max(window_id), 0)
                from control.report_window
                where agent_id = ?
                """, Long.class, agentId);
        return new Intake(accepted, duplicates, rejectedWindowIds.size(), rejectedWindowIds,
                lastWindowId);
    }

    /**
     * One window as sent by the agent, already converted out of the protobuf message so this class
     * never depends on the generated types. {@code configVersion} and the two prefix lengths are
     * window-level facts: they are written to {@code report_window} and never copied into
     * {@code report} rows (plan-proto-v2.md §5.2).
     *
     * @param windowStart display-only wall clock of the window start; may be {@code null}
     */
    public record WindowPayload(long windowId, int windowMs, boolean complete, Instant windowStart,
            boolean truncated, long configVersion, int srcPrefixV4Bits, int srcPrefixV6Bits,
            List<AggregatePayload> aggregates, List<SamplePayload> samples) {}

    /**
     * One aggregate row; {@code keyHash} is exactly the 32 opaque bytes from the contract, and the
     * dimension fields are query columns on {@code report}. {@code srcPrefix}/{@code dstAddr} are
     * 16 raw network-order bytes, already masked by the agent (never re-masked here).
     */
    public record AggregatePayload(byte[] keyHash, long packets, long firstSeenOffsetNs,
            long lastSeenOffsetNs, boolean sampleDropped, boolean degraded, int direction,
            int family, int action, int reason, int ruleIndex, byte[] srcPrefix, byte[] dstAddr,
            int dstPort, int protocol) {}

    /** One sample row; absent or empty {@code keyHash} is stored as sent. */
    public record SamplePayload(byte[] keyHash, String fiveTuple, long tsOffsetNs) {}

    /**
     * Outcome of one batch.
     *
     * @param lastWindowId highest window id now stored for the agent ({@code 0} when none)
     */
    public record Intake(int accepted, int duplicates, int rejected, List<Long> rejectedWindowIds,
            long lastWindowId) {}
}
