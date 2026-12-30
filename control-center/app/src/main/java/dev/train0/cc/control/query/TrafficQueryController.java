package dev.train0.cc.control.query;

import dev.train0.cc.control.repo.AgentRepository;
import jakarta.servlet.http.HttpServletRequest;
import org.slf4j.MDC;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RequestHeader;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.RestController;

import java.util.Map;
import java.util.List;
import java.util.UUID;
import java.util.function.Function;

/**
 * Internal read-only traffic query endpoints. Handles binding, request id propagation and HTTP mapping
 * only; validation and SQL live in the service/repository.
 */
@RestController
@RequestMapping("/internal/v1")
@ConditionalOnProperty(name = "cc.role", havingValue = "control")
public class TrafficQueryController {

    static final String REQUEST_ID_HEADER = "X-Request-Id";
    static final String REQUEST_ID_ATTRIBUTE = "cc.query.requestId";

    private final TrafficQueryService service;
    private final ConfigStatusService configStatus;
    private final AgentRepository agents;

    public TrafficQueryController(TrafficQueryService service, ConfigStatusService configStatus,
                                  AgentRepository agents) {
        this.service = service;
        this.configStatus = configStatus;
        this.agents = agents;
    }

    @GetMapping("/agents/directory")
    public ResponseEntity<List<AgentRepository.AgentEntry>> directory(
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> agents.directory());
    }

    @GetMapping("/agents/config-status")
    public ResponseEntity<ConfigStatusService.ConfigStatus> configStatus(
            @RequestParam(name = "agent_id", required = false) String agentId,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> configStatus.status(agentId, id));
    }

    @GetMapping("/traffic/summary")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.SummaryItem>> summary(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.summary(query, id));
    }

    @GetMapping("/traffic/timeseries")
    public ResponseEntity<TrafficQueryResponses.PointsResponse<TrafficQueryResponses.TimeseriesPoint>> timeseries(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.timeseries(query, id));
    }

    @GetMapping("/traffic/topn")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.TopNItem>> topn(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.topn(query, id));
    }

    @GetMapping("/traffic/windows")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.WindowItem>> windows(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.windows(query, id));
    }

    @GetMapping("/traffic/window-rules")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.WindowRuleItem>> windowRules(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.windowRules(query, id));
    }

    @GetMapping("/traffic/rule-summary")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.RuleSummaryItem>> ruleSummary(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.ruleSummary(query, id));
    }

    @GetMapping("/traffic/samples")
    public ResponseEntity<TrafficQueryResponses.ItemsResponse<TrafficQueryResponses.SampleItem>> samples(
            @RequestParam Map<String, String> query,
            @RequestHeader(name = REQUEST_ID_HEADER, required = false) String requestId,
            HttpServletRequest request) {
        return respond(request, requestId, id -> service.samples(query, id));
    }

    private <T> ResponseEntity<T> respond(HttpServletRequest request, String headerRequestId,
                                          Function<String, T> action) {
        String requestId = resolveRequestId(headerRequestId);
        request.setAttribute(REQUEST_ID_ATTRIBUTE, requestId);
        MDC.put("request_id", requestId);
        try {
            return ResponseEntity.ok()
                    .header(REQUEST_ID_HEADER, requestId)
                    .body(action.apply(requestId));
        } finally {
            MDC.remove("request_id");
        }
    }

    static String resolveRequestId(String headerValue) {
        if (headerValue != null && !headerValue.isBlank()) {
            return headerValue.trim();
        }
        return UUID.randomUUID().toString();
    }
}
