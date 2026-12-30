package dev.train0.cc.api;

import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.http.CacheControl;
import org.springframework.http.MediaType;
import org.springframework.http.ResponseEntity;
import org.springframework.http.client.JdkClientHttpRequestFactory;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestHeader;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.client.RestClient;
import org.springframework.web.client.RestClientException;
import org.springframework.web.util.UriComponentsBuilder;

import java.net.URI;
import java.net.http.HttpClient;
import java.time.Duration;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.UUID;

/** Management-plane traffic reads for an isolated development deployment. */
@RestController
@RequestMapping("/api/traffic")
@ConditionalOnProperty(name = "cc.role", havingValue = "mgmt")
public class TrafficProxyController {
    private static final String REQUEST_ID = "X-Request-Id";
    private static final Map<String, String> ROUTES = Map.of(
            "agents", "/agents/directory",
            "config-status", "/agents/config-status",
            "summary", "/traffic/summary",
            "timeseries", "/traffic/timeseries",
            "windows", "/traffic/windows",
            "window-rules", "/traffic/window-rules",
            "rule-summary", "/traffic/rule-summary",
            "samples", "/traffic/samples");

    private final RestClient client;
    private final boolean devEnabled;
    private final URI controlOrigin;

    public TrafficProxyController(
            @Value("${CC_TRAFFIC_DEV_ENABLED:false}") boolean devEnabled,
            @Value("${CC_CONTROL_QUERY_URL:http://cc-control:8080}") URI controlOrigin) {
        var factory = new JdkClientHttpRequestFactory(HttpClient.newBuilder()
                .connectTimeout(Duration.ofSeconds(2)).build());
        factory.setReadTimeout(Duration.ofSeconds(5));
        this.client = RestClient.builder().requestFactory(factory).build();
        this.devEnabled = devEnabled;
        this.controlOrigin = controlOrigin;
    }

    @GetMapping("/{endpoint}")
    public ResponseEntity<?> query(@PathVariable String endpoint,
                                   @RequestParam Map<String, String> params,
                                   @RequestHeader(value = REQUEST_ID, required = false) String incomingId) {
        String requestId = incomingId == null || incomingId.isBlank() ? UUID.randomUUID().toString() : incomingId.trim();
        String route = ROUTES.get(endpoint);
        if (route == null) {
            return error(404, "not_found", requestId);
        }
        if (!devEnabled) {
            return error(403, "traffic_access_restricted", requestId);
        }

        var uri = UriComponentsBuilder.fromUri(controlOrigin).path("/internal/v1" + route);
        Map<String, String> values = new LinkedHashMap<>();
        params.forEach((name, value) -> {
            int index = values.size();
            uri.queryParam("{name" + index + "}", "{value" + index + "}");
            values.put("name" + index, name);
            values.put("value" + index, value);
        });
        try {
            return client.get().uri(uri.encode().buildAndExpand(values).toUri())
                    .accept(MediaType.APPLICATION_JSON).header(REQUEST_ID, requestId)
                    .exchange((request, response) -> {
                        MediaType type = response.getHeaders().getContentType();
                        int status = response.getStatusCode().value();
                        if (type == null || !MediaType.APPLICATION_JSON.isCompatibleWith(type)
                                || (status != 200 && status != 400 && status != 404 && status != 503)) {
                            return error(503, "report_unavailable", requestId);
                        }
                        return ResponseEntity.status(status).cacheControl(CacheControl.noStore())
                                .contentType(MediaType.APPLICATION_JSON).header(REQUEST_ID, requestId)
                                .body(response.getBody().readAllBytes());
                    });
        } catch (RestClientException | IllegalArgumentException e) {
            return error(503, "report_unavailable", requestId);
        }
    }

    private static ResponseEntity<?> error(int status, String code, String requestId) {
        return ResponseEntity.status(status).cacheControl(CacheControl.noStore())
                .header(REQUEST_ID, requestId).body(Map.of("code", code, "requestId", requestId));
    }
}
