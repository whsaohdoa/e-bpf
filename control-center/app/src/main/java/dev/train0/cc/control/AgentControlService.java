package dev.train0.cc.control;

import com.google.protobuf.ByteString;
import com.google.protobuf.Timestamp;
import dev.train0.cc.control.repo.AckRepository;
import dev.train0.cc.control.repo.AgentRepository;
import dev.train0.cc.control.repo.ConfigRepository;
import dev.train0.cc.control.repo.ReportRepository;
import io.grpc.Status;
import io.grpc.stub.StreamObserver;
import io.probe.control.agent.v2.AckConfigRequest;
import io.probe.control.agent.v2.AckConfigResponse;
import io.probe.control.agent.v2.AckResult;
import io.probe.control.agent.v2.Action;
import io.probe.control.agent.v2.AgentControlGrpc;
import io.probe.control.agent.v2.AgentStatus;
import io.probe.control.agent.v2.Aggregate;
import io.probe.control.agent.v2.Capabilities;
import io.probe.control.agent.v2.ConfigEnvelope;
import io.probe.control.agent.v2.ConfigNotification;
import io.probe.control.agent.v2.ConfigState;
import io.probe.control.agent.v2.DefaultAction;
import io.probe.control.agent.v2.Direction;
import io.probe.control.agent.v2.Family;
import io.probe.control.agent.v2.GetConfigRequest;
import io.probe.control.agent.v2.GetConfigResponse;
import io.probe.control.agent.v2.GetCursorRequest;
import io.probe.control.agent.v2.GetCursorResponse;
import io.probe.control.agent.v2.HeartbeatRequest;
import io.probe.control.agent.v2.HeartbeatResponse;
import io.probe.control.agent.v2.RegisterRequest;
import io.probe.control.agent.v2.RegisterResponse;
import io.probe.control.agent.v2.RejectedWindow;
import io.probe.control.agent.v2.ReportWindowsRequest;
import io.probe.control.agent.v2.ReportWindowsResponse;
import io.probe.control.agent.v2.WatchRequest;
import io.probe.control.agent.v2.WindowReport;
import java.time.Instant;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import java.util.Optional;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.grpc.server.service.GrpcService;

/**
 * Agent-facing gRPC service of the control plane.
 *
 * <p>Each mutating RPC delegates the whole transaction to one repository method: the response
 * message is assembled only after that method returns, which means after the commit - a client can
 * never observe a success for a write that rolled back. The repository layer owns JDBC, this class
 * owns the protocol: request validation, error codes and protobuf assembly.
 *
 * <p>Identity comes exclusively from {@link AgentPrincipal} published by the mTLS interceptor;
 * nothing in the request payload influences which agent row is touched.
 */
@GrpcService
@ConditionalOnProperty(name = "cc.role", havingValue = "control")
public class AgentControlService extends AgentControlGrpc.AgentControlImplBase {

    /** Heartbeat interval while the agent has not applied the newest config yet. */
    static final int LAGGING_HEARTBEAT_INTERVAL_MS = 1000;

    /** Heartbeat interval once the agent is up to date. */
    static final int IDLE_HEARTBEAT_INTERVAL_MS = 5000;

    /** Hard limit from the contract: one ReportWindows call carries at most 1000 windows. */
    static final int MAX_WINDOWS_PER_BATCH = 1000;

    /** Contract §2.7: non-report messages are capped at 1 MiB before any business logic runs. */
    static final int MAX_REQUEST_BYTES = 1024 * 1024;

    /** Error code for a non-report message above {@link #MAX_REQUEST_BYTES}. */
    static final String REQUEST_TOO_LARGE = "request.too_large";

    /** Error code attached to a rejected window in {@code ReportWindowsResponse}. */
    static final String WINDOW_TOO_OLD = "report.window_too_old";

    /** Train 0 control plane view: schema 1, pass-only forwarding, no rule enforcement. */
    private static final Capabilities EFFECTIVE_CAPABILITIES = Capabilities.newBuilder()
            .addConfigSchema(1)
            .addDefaultAction(DefaultAction.DEFAULT_ACTION_PASS)
            .setRulesExecution(false)
            .build();

    private static final int MAX_ERROR_DETAIL_CHARS = 512;

    /** Fixed width of the opaque aggregate key hash (contract §4.5 / plan-proto-v2.md §4.5). */
    private static final int KEY_HASH_BYTES = 32;

    /** Fixed width of the raw address columns; IPv4 is left-aligned, never re-encoded. */
    private static final int ADDRESS_BYTES = 16;

    private final AgentRepository agents;
    private final AckRepository acks;
    private final ReportRepository reports;
    private final ConfigRepository configs;

    public AgentControlService(AgentRepository agents, AckRepository acks, ReportRepository reports,
            ConfigRepository configs) {
        this.agents = agents;
        this.acks = acks;
        this.reports = reports;
        this.configs = configs;
    }

    @Override
    public void register(RegisterRequest request, StreamObserver<RegisterResponse> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "Register");
        AgentPrincipal principal = requirePrincipal();
        String machineId = request.getMachineId();
        if (machineId.isBlank()) {
            throw new AgentRpcException(Status.Code.INVALID_ARGUMENT, "request.invalid",
                    "machine_id must not be blank");
        }

        AgentRepository.RegisterOutcome outcome = agents.register(
                principal.agentId(), machineId, blankToNull(request.getAgentVersion()),
                blankToNull(request.getBootId()), capabilitiesJson(request.getCapabilities()));
        if (outcome == null) {
            throw new IllegalStateException("agent row vanished: " + principal.agentId());
        }
        if (outcome.machineConflict()) {
            throw new AgentRpcException(Status.Code.FAILED_PRECONDITION, "agent.machine_conflict",
                    "agent is already bound to a different machine_id");
        }

        ConfigRepository.DesiredConfig desired = outcome.desired();
        RegisterResponse response = RegisterResponse.newBuilder()
                .setAgentId(principal.agentId())
                .setMachineId(outcome.machineId())
                .setGroupId(emptyIfNull(outcome.groupId()))
                .setStatus(agentStatus(outcome.status()))
                .setDesiredVersion(desired == null ? 0 : desired.version())
                .setDesiredSha256(desired == null ? ByteString.EMPTY : shaBytes(desired.contentSha256()))
                .setHeartbeatIntervalMs(LAGGING_HEARTBEAT_INTERVAL_MS)
                .setIdleHeartbeatIntervalMs(IDLE_HEARTBEAT_INTERVAL_MS)
                .setServerTime(serverTime())
                .setEffectiveCapabilities(EFFECTIVE_CAPABILITIES.toBuilder()
                        .setFragmentConfig(request.getCapabilities().getFragmentConfig()))
                .build();
        responseObserver.onNext(response);
        responseObserver.onCompleted();
    }

    @Override
    public void heartbeat(HeartbeatRequest request, StreamObserver<HeartbeatResponse> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "Heartbeat");
        AgentPrincipal principal = requirePrincipal();
        AgentRepository.HeartbeatOutcome outcome = agents.heartbeat(principal.agentId(),
                request.getCurrentVersion(), configStateText(request.getConfigState()));
        if (outcome == null) {
            throw new IllegalStateException("agent row vanished: " + principal.agentId());
        }

        ConfigRepository.DesiredConfig desired = outcome.desired();
        boolean lagging = desired != null && desired.version() > request.getCurrentVersion();
        HeartbeatResponse response = HeartbeatResponse.newBuilder()
                .setDesiredVersion(desired == null ? 0 : desired.version())
                .setDesiredSha256(desired == null ? ByteString.EMPTY : shaBytes(desired.contentSha256()))
                .setHeartbeatIntervalMs(
                        lagging ? LAGGING_HEARTBEAT_INTERVAL_MS : IDLE_HEARTBEAT_INTERVAL_MS)
                .setIdleHeartbeatIntervalMs(IDLE_HEARTBEAT_INTERVAL_MS)
                .setServerTime(serverTime())
                .build();
        responseObserver.onNext(response);
        responseObserver.onCompleted();
    }

    @Override
    public void getConfig(GetConfigRequest request, StreamObserver<GetConfigResponse> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "GetConfig");
        AgentPrincipal principal = requirePrincipal();
        // A pending agent has no group assignment that can be trusted with config content yet:
        // answering "up to date" is the only safe answer and leaks nothing about other groups.
        if (principal.pending()) {
            responseObserver.onNext(GetConfigResponse.newBuilder().setUpToDate(true).build());
            responseObserver.onCompleted();
            return;
        }

        ConfigRepository.DesiredConfig desired = configs.latest(principal.groupId());
        if (desired == null || desired.version() <= request.getCurrentVersion()) {
            responseObserver.onNext(GetConfigResponse.newBuilder().setUpToDate(true).build());
            responseObserver.onCompleted();
            return;
        }

        ConfigEnvelope envelope = ConfigEnvelope.newBuilder()
                .setVersion(desired.version())
                .setSchemaVersion(desired.schemaVersion())
                .setContentSha256(shaBytes(desired.contentSha256()))
                .setDocument(ByteString.copyFrom(desired.document()))
                .setPublishedAt(fromMillis(desired.publishedAt().toEpochMilli()))
                .build();
        responseObserver.onNext(GetConfigResponse.newBuilder()
                .setUpToDate(false)
                .setConfig(envelope)
                .build());
        responseObserver.onCompleted();
    }

    @Override
    public void ackConfig(AckConfigRequest request, StreamObserver<AckConfigResponse> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "AckConfig");
        AgentPrincipal principal = requirePrincipal();
        String result = ackResultText(request.getResult());

        AckRepository.AckOutcome outcome = acks.record(
                principal.agentId(), request.getVersion(), request.getContentSha256().toByteArray(),
                result, instantOrNull(request.hasAppliedAt(), request.getAppliedAt()),
                request.getApplyMs(), request.getDegradedFeaturesList().toArray(String[]::new),
                blankToNull(request.getErrorCode()),
                truncate(blankToNull(request.getErrorDetail()), MAX_ERROR_DETAIL_CHARS));
        if (outcome == null) {
            throw new IllegalStateException("agent row vanished: " + principal.agentId());
        }
        switch (outcome.status()) {
            case VERSION_UNKNOWN -> throw new AgentRpcException(Status.Code.FAILED_PRECONDITION,
                    "ack.version_unknown", "acked version is ahead of the newest published version");
            case INVALID_CONTENT_HASH -> throw new AgentRpcException(Status.Code.INVALID_ARGUMENT,
                    "request.invalid", "content_sha256 must be the 32 bytes of the acked version");
            case RECORDED -> {
                // Recorded; the response is assembled below from the committed state.
            }
        }

        AckConfigResponse response = AckConfigResponse.newBuilder()
                .setRecorded(true)
                .setDesiredVersion(outcome.desiredVersion())
                .setReceivedAt(outcome.receivedAt() == null ? Timestamp.getDefaultInstance()
                        : fromMillis(outcome.receivedAt().toEpochMilli()))
                .setServerTime(serverTime())
                .build();
        responseObserver.onNext(response);
        responseObserver.onCompleted();
    }

    @Override
    public void reportWindows(ReportWindowsRequest request,
            StreamObserver<ReportWindowsResponse> responseObserver) {
        AgentPrincipal principal = requirePrincipal();
        List<WindowReport> windows = request.getWindowsList();
        if (windows.size() > MAX_WINDOWS_PER_BATCH) {
            throw new AgentRpcException(Status.Code.RESOURCE_EXHAUSTED, "report.batch_too_large",
                    "batch carries " + windows.size() + " windows, maximum is "
                            + MAX_WINDOWS_PER_BATCH);
        }
        validateWindowShape(windows);

        ReportRepository.Intake intake = reports.recordWindows(principal.agentId(),
                toPayloads(windows));

        ReportWindowsResponse.Builder response = ReportWindowsResponse.newBuilder()
                .setAccepted(intake.accepted())
                .setDuplicates(intake.duplicates())
                .setRejected(intake.rejected())
                .setLastWindowId(intake.lastWindowId())
                .setServerTime(serverTime());
        for (long windowId : intake.rejectedWindowIds()) {
            response.addRejectedWindows(RejectedWindow.newBuilder()
                    .setWindowId(windowId)
                    .setErrorCode(WINDOW_TOO_OLD));
        }
        responseObserver.onNext(response.build());
        responseObserver.onCompleted();
    }

    @Override
    public void getCursor(GetCursorRequest request, StreamObserver<GetCursorResponse> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "GetCursor");
        AgentPrincipal principal = requirePrincipal();
        Optional<Long> lastWindowId = reports.maxWindowId(principal.agentId());
        GetCursorResponse.Builder response = GetCursorResponse.newBuilder().setServerTime(serverTime());
        // Absent means "this agent never delivered a window"; zero would be a valid window id.
        lastWindowId.ifPresent(response::setLastWindowId);
        responseObserver.onNext(response.build());
        responseObserver.onCompleted();
    }

    @Override
    public void watch(WatchRequest request, StreamObserver<ConfigNotification> responseObserver) {
        requireWithinRequestSizeLimit(request.getSerializedSize(), "Watch");
        // Train 0 has no push channel; the agent falls back to heartbeat polling (design §6.8).
        responseObserver.onError(Status.UNIMPLEMENTED
                .withDescription("no push channel: Watch is not implemented by this control plane")
                .asRuntimeException());
    }

    /**
     * Enforces the 1 MiB business cap for non-report messages before any lookup or validation runs.
     * Inbound messages are already capped at 4 MiB by the transport (application.yml), so anything
     * reaching this method passed the codec; exactly 1 MiB is still accepted here. No
     * {@code x-retry-after-ms} hint is attached: retrying the same oversized message cannot help.
     */
    private static void requireWithinRequestSizeLimit(int serializedSize, String method) {
        if (serializedSize > MAX_REQUEST_BYTES) {
            throw new AgentRpcException(Status.Code.RESOURCE_EXHAUSTED, REQUEST_TOO_LARGE,
                    method + ": message exceeds 1 MiB");
        }
    }

    private static AgentPrincipal requirePrincipal() {
        AgentPrincipal principal = AgentPrincipal.CONTEXT_KEY.get();
        if (principal == null) {
            throw new IllegalStateException("agent identity interceptor did not run");
        }
        return principal;
    }

    /**
     * Full v2 shape validation for every window of the batch (plan-proto-v2.md §4.2, §4.3, §5.2).
     *
     * <p>Everything is checked here, before {@link ReportRepository#recordWindows} opens its
     * transaction, so one bad field rejects the whole RPC with {@code INVALID_ARGUMENT} against a
     * database that was never touched: no window of the batch can be left partially written
     * (acceptance V7). Dimensions are validated, never derived - {@code key_hash} stays opaque and
     * the control plane does not parse the 5-tuple.
     */
    static void validateWindowShape(List<WindowReport> windows) {
        long previousWindowId = 0;
        for (WindowReport window : windows) {
            if (window.getWindowId() <= 0 || window.getWindowMs() <= 0
                    || window.getWindowId() <= previousWindowId) {
                throw malformed("window_id and window_ms must be positive and window_id strictly "
                        + "increasing");
            }
            previousWindowId = window.getWindowId();
            // proto3 uint64 reaches Java as a signed long, so a value above 2^63-1 arrives negative
            // and would be stored as an illegal "huge" version instead of the intended one.
            if (window.getConfigVersion() < 0) {
                throw malformed(window.getWindowId() + ": config_version must be non-negative");
            }
            // Window metadata is stored once and drives the CIDR rendering of src_prefix; an
            // out-of-range length is a protocol error, not something to clamp.
            requireUnsignedAtMost(window.getWindowId(), window.getSrcPrefixV4Bits(), 32,
                    "src_prefix_v4_bits");
            requireUnsignedAtMost(window.getWindowId(), window.getSrcPrefixV6Bits(), 128,
                    "src_prefix_v6_bits");
            boolean hasIpv4 = false;
            boolean hasIpv6 = false;
            for (Aggregate aggregate : window.getAggregatesList()) {
                validateAggregate(window.getWindowId(), aggregate);
                if (aggregate.getFamilyValue() == Family.FAMILY_IPV4_VALUE) {
                    hasIpv4 = true;
                } else {
                    hasIpv6 = true;
                }
            }
            // §4.2: a window may carry both families. The data plane buckets every packet of the
            // interval into one window, so a mixed window is the normal case, and the two prefix
            // lengths travel side by side in the window header (report_window.src_prefix_v{4,6}_bits).
            // The shared prefix length is 1..32 (v4) / 1..128 (v6) when that family is present, and
            // may be 0 only for a window that has no aggregate of that family.
            if (hasIpv4 && window.getSrcPrefixV4Bits() == 0) {
                throw malformed(window.getWindowId()
                        + ": src_prefix_v4_bits must be 1..32 for a window with IPv4 aggregates");
            }
            if (hasIpv6 && window.getSrcPrefixV6Bits() == 0) {
                throw malformed(window.getWindowId()
                        + ": src_prefix_v6_bits must be 1..128 for a window with IPv6 aggregates");
            }
        }
    }

    /**
     * Aggregate dimension validation. Enum fields are checked by number so an unknown wire value
     * (surfaced by protobuf-java as {@code UNRECOGNIZED}) is rejected too, and neither
     * {@code DIRECTION_UNSPECIFIED} nor {@code FAMILY_ANY} can reach a report row.
     */
    private static void validateAggregate(long windowId, Aggregate aggregate) {
        int direction = aggregate.getDirectionValue();
        if (direction != Direction.DIRECTION_INGRESS_VALUE
                && direction != Direction.DIRECTION_EGRESS_VALUE) {
            throw malformed(windowId + ": aggregate.direction must be DIRECTION_INGRESS or "
                    + "DIRECTION_EGRESS");
        }
        int family = aggregate.getFamilyValue();
        if (family != Family.FAMILY_IPV4_VALUE && family != Family.FAMILY_IPV6_VALUE) {
            throw malformed(windowId + ": aggregate.family must be FAMILY_IPV4 or FAMILY_IPV6");
        }
        int action = aggregate.getActionValue();
        if (action != Action.ACTION_PASS_VALUE && action != Action.ACTION_BLOCK_VALUE) {
            throw malformed(windowId + ": aggregate.action must be ACTION_PASS or ACTION_BLOCK");
        }
        // The key hash is opaque and never recomputed; only its width is checked so the
        // report/report_window key contract cannot be violated by a malformed agent.
        if (aggregate.getKeyHash().size() != KEY_HASH_BYTES) {
            throw malformed(windowId + ": aggregate.key_hash must be " + KEY_HASH_BYTES + " bytes");
        }
        // reason is a uint32 on the wire but a 0..255 code in the contract.
        requireUnsignedAtMost(windowId, aggregate.getReason(), 255, "aggregate.reason");
        // rule_index is 0 = no rule, otherwise 1-based; values above 2^31-1 arrive as a negative
        // int and do not fit the signed integer column.
        if (aggregate.getRuleIndex() < 0) {
            throw malformed(windowId + ": aggregate.rule_index must fit a signed 32-bit integer");
        }
        // Raw 16-byte network-order addresses, already masked by the agent: stored verbatim.
        if (aggregate.getSrcPrefix().size() != ADDRESS_BYTES) {
            throw malformed(windowId + ": aggregate.src_prefix must be " + ADDRESS_BYTES
                    + " bytes");
        }
        if (aggregate.getDstAddr().size() != ADDRESS_BYTES) {
            throw malformed(windowId + ": aggregate.dst_addr must be " + ADDRESS_BYTES + " bytes");
        }
        requireUnsignedAtMost(windowId, aggregate.getDstPort(), 65535, "aggregate.dst_port");
        requireUnsignedAtMost(windowId, aggregate.getProtocol(), 255, "aggregate.protocol");
    }

    /** Rejects a proto3 {@code uint32} value above {@code max}; the getter may be negative. */
    private static void requireUnsignedAtMost(long windowId, int value, long max, String field) {
        if (Integer.toUnsignedLong(value) > max) {
            throw malformed(windowId + ": " + field + " must be <= " + max);
        }
    }

    private static AgentRpcException malformed(String detail) {
        return new AgentRpcException(Status.Code.INVALID_ARGUMENT, "report.malformed", detail);
    }

    private static List<ReportRepository.WindowPayload> toPayloads(List<WindowReport> windows) {
        List<ReportRepository.WindowPayload> payloads = new ArrayList<>(windows.size());
        for (WindowReport window : windows) {
            List<ReportRepository.AggregatePayload> aggregates = new ArrayList<>(
                    window.getAggregatesCount());
            for (Aggregate aggregate : window.getAggregatesList()) {
                aggregates.add(new ReportRepository.AggregatePayload(
                        aggregate.getKeyHash().toByteArray(), aggregate.getPackets(),
                        aggregate.getFirstSeenOffsetNs(), aggregate.getLastSeenOffsetNs(),
                        aggregate.getSampleDropped(), aggregate.getDegraded(),
                        aggregate.getDirectionValue(), aggregate.getFamilyValue(),
                        aggregate.getActionValue(), aggregate.getReason(),
                        aggregate.getRuleIndex(), aggregate.getSrcPrefix().toByteArray(),
                        aggregate.getDstAddr().toByteArray(), aggregate.getDstPort(),
                        aggregate.getProtocol()));
            }
            List<ReportRepository.SamplePayload> samples = new ArrayList<>(window.getSamplesCount());
            for (var sample : window.getSamplesList()) {
                samples.add(new ReportRepository.SamplePayload(sample.getKeyHash().toByteArray(),
                        sample.getFiveTuple(), sample.getTsOffsetNs()));
            }
            payloads.add(new ReportRepository.WindowPayload(window.getWindowId(),
                    window.getWindowMs(), window.getComplete(),
                    instantOrNull(window.hasWindowStart(), window.getWindowStart()),
                    window.getTruncated(), window.getConfigVersion(),
                    window.getSrcPrefixV4Bits(), window.getSrcPrefixV6Bits(),
                    aggregates, samples));
        }
        return payloads;
    }

    private static String ackResultText(AckResult result) {
        return switch (result) {
            case ACK_RESULT_APPLIED -> "applied";
            case ACK_RESULT_REJECTED -> "rejected";
            case ACK_RESULT_FAILED -> "failed";
            case ACK_RESULT_UNSPECIFIED, UNRECOGNIZED -> throw new AgentRpcException(
                    Status.Code.INVALID_ARGUMENT, "request.invalid",
                    "result must not be ACK_RESULT_UNSPECIFIED");
        };
    }

    private static String configStateText(ConfigState configState) {
        return switch (configState) {
            case CONFIG_STATE_MISSING -> "missing";
            case CONFIG_STATE_APPLYING -> "applying";
            case CONFIG_STATE_APPLIED -> "applied";
            case CONFIG_STATE_REJECTED -> "rejected";
            case CONFIG_STATE_UNSPECIFIED, UNRECOGNIZED -> null;
        };
    }

    private static AgentStatus agentStatus(String status) {
        if (status == null) {
            return AgentStatus.AGENT_STATUS_UNSPECIFIED;
        }
        return switch (status) {
            case AgentPrincipal.STATUS_ACTIVE -> AgentStatus.AGENT_STATUS_ACTIVE;
            case AgentPrincipal.STATUS_PENDING -> AgentStatus.AGENT_STATUS_PENDING;
            case AgentPrincipal.STATUS_REVOKED -> AgentStatus.AGENT_STATUS_REVOKED;
            default -> AgentStatus.AGENT_STATUS_UNSPECIFIED;
        };
    }

    /** Serializes the client capabilities into the {@code jsonb} column without an ObjectMapper. */
    private static String capabilitiesJson(Capabilities capabilities) {
        StringBuilder json = new StringBuilder("{\"config_schema\":[");
        for (int i = 0; i < capabilities.getConfigSchemaCount(); i++) {
            if (i > 0) {
                json.append(',');
            }
            json.append(capabilities.getConfigSchema(i));
        }
        json.append("],\"default_action\":[");
        for (int i = 0; i < capabilities.getDefaultActionCount(); i++) {
            if (i > 0) {
                json.append(',');
            }
            json.append(capabilities.getDefaultAction(i).getNumber());
        }
        return json.append("],\"rules_execution\":")
                .append(capabilities.getRulesExecution())
                .append(",\"fragment_config\":")
                .append(capabilities.getFragmentConfig())
                .append('}')
                .toString();
    }

    private static ByteString shaBytes(String sha256Hex) {
        return ByteString.copyFrom(HexFormat.of().parseHex(sha256Hex));
    }

    private static Instant instantOrNull(boolean present, Timestamp timestamp) {
        return present ? Instant.ofEpochSecond(timestamp.getSeconds(), timestamp.getNanos()) : null;
    }

    /** Current control-plane time as a proto timestamp; protobuf-java-util is not a dependency. */
    private static Timestamp serverTime() {
        return fromMillis(System.currentTimeMillis());
    }

    private static Timestamp fromMillis(long millis) {
        return Timestamp.newBuilder()
                .setSeconds(Math.floorDiv(millis, 1000L))
                .setNanos((int) Math.floorMod(millis, 1000L) * 1_000_000)
                .build();
    }

    private static String blankToNull(String value) {
        return value == null || value.isBlank() ? null : value;
    }

    private static String emptyIfNull(String value) {
        return value == null ? "" : value;
    }

    private static String truncate(String value, int maxChars) {
        return value != null && value.length() > maxChars ? value.substring(0, maxChars) : value;
    }
}
