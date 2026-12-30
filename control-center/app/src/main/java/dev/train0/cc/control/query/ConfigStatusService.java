package dev.train0.cc.control.query;

import com.fasterxml.jackson.annotation.JsonProperty;
import dev.train0.cc.control.AgentPrincipal;
import dev.train0.cc.control.repo.AckRepository;
import dev.train0.cc.control.repo.AgentRepository;
import dev.train0.cc.control.repo.ConfigRepository;
import org.springframework.stereotype.Service;
import org.springframework.transaction.annotation.Isolation;
import org.springframework.transaction.annotation.Transactional;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;

import java.time.format.DateTimeFormatter;
import java.util.List;

@Service
public class ConfigStatusService {
    private final AgentRepository agents;
    private final ConfigRepository configs;
    private final AckRepository acks;
    private final ObjectMapper json;

    public ConfigStatusService(AgentRepository agents, ConfigRepository configs, AckRepository acks,
                               ObjectMapper json) {
        this.agents = agents;
        this.configs = configs;
        this.acks = acks;
        this.json = json;
    }

    @Transactional(readOnly = true, isolation = Isolation.REPEATABLE_READ)
    public ConfigStatus status(String rawAgentId, String requestId) {
        String agentId = TrafficQueryParser.agentId(rawAgentId);
        var agent = agents.configStatus(agentId).orElseThrow(TrafficQueryException::agentNotFound);
        var desired = AgentPrincipal.STATUS_ACTIVE.equals(agent.status()) ? configs.latest(agent.groupId()) : null;
        int desiredVersion = desired == null ? 0 : desired.version();
        Integer appliedVersion = agent.appliedVersion();
        var ack = desired == null ? null : acks.find(agentId, desiredVersion);
        String state;
        if (desired == null) {
            state = "no_config";
        } else if (appliedVersion != null && appliedVersion > desiredVersion) {
            // GetConfig never rolls back an agent, including after reassignment to another group.
            state = "ahead";
        } else if (appliedVersion != null && appliedVersion == desiredVersion) {
            // Heartbeat can confirm application even when the ACK was lost.
            state = "applied";
        } else {
            state = ack == null ? "awaiting_ack" : ack.result();
        }
        return new ConfigStatus(agentId, agent.machineId(), agent.groupId(), agent.status(),
                agent.capabilities() == null ? null : json.readTree(agent.capabilities()),
                desiredVersion, appliedVersion, state,
                ack == null ? null : new Ack(ack.result(),
                        ack.appliedAt() == null ? null : DateTimeFormatter.ISO_INSTANT.format(ack.appliedAt()),
                        DateTimeFormatter.ISO_INSTANT.format(ack.receivedAt()), ack.applyMs(),
                        ack.degradedFeatures(), ack.errorCode(), ack.errorDetail()), requestId);
    }

    public record ConfigStatus(
            @JsonProperty("agent_id") String agentId,
            @JsonProperty("machine_id") String machineId,
            @JsonProperty("group_id") String groupId,
            @JsonProperty("status") String status,
            @JsonProperty("capabilities") JsonNode capabilities,
            @JsonProperty("desired_version") int desiredVersion,
            @JsonProperty("applied_version") Integer appliedVersion,
            @JsonProperty("state") String state,
            @JsonProperty("ack") Ack ack,
            @JsonProperty("requestId") String requestId) {}

    public record Ack(
            @JsonProperty("result") String result,
            @JsonProperty("applied_at") String appliedAt,
            @JsonProperty("received_at") String receivedAt,
            @JsonProperty("apply_ms") Integer applyMs,
            @JsonProperty("degraded_features") List<String> degradedFeatures,
            @JsonProperty("error_code") String errorCode,
            @JsonProperty("error_detail") String errorDetail) {}
}
