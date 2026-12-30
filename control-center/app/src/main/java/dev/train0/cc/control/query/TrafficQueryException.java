package dev.train0.cc.control.query;

import org.springframework.http.HttpStatus;

/**
 * Classified query error: {@code code} is part of the frozen API contract, {@code detail} is a short
 * human readable sentence that must never contain SQL, table names or stack traces.
 */
public class TrafficQueryException extends RuntimeException {

    private final HttpStatus status;
    private final String code;
    private final String detail;

    private TrafficQueryException(HttpStatus status, String code, String detail) {
        super(detail);
        this.status = status;
        this.code = code;
        this.detail = detail;
    }

    static TrafficQueryException invalidRange(String detail) {
        return new TrafficQueryException(HttpStatus.BAD_REQUEST, "invalid_range", detail);
    }

    static TrafficQueryException agentNotFound() {
        return new TrafficQueryException(HttpStatus.NOT_FOUND, "agent_not_found", "agent does not exist");
    }

    static TrafficQueryException tooManyAgents(String detail) {
        return new TrafficQueryException(HttpStatus.BAD_REQUEST, "too_many_agents", detail);
    }

    static TrafficQueryException invalidDimension(String detail) {
        return new TrafficQueryException(HttpStatus.BAD_REQUEST, "invalid_dimension", detail);
    }

    static TrafficQueryException reportUnavailable(String detail) {
        return new TrafficQueryException(HttpStatus.SERVICE_UNAVAILABLE, "report_unavailable", detail);
    }

    public HttpStatus status() {
        return status;
    }

    public String code() {
        return code;
    }

    public String detail() {
        return detail;
    }
}
