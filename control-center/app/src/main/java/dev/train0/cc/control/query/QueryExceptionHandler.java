package dev.train0.cc.control.query;

import jakarta.servlet.http.HttpServletRequest;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;
import org.springframework.dao.DataAccessException;
import org.springframework.dao.DataAccessResourceFailureException;
import org.springframework.dao.TransientDataAccessException;
import org.springframework.http.HttpStatus;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.RestControllerAdvice;

import java.util.UUID;

/**
 * Error mapping scoped to {@link TrafficQueryController} only, so the existing config/ingest controllers
 * keep their own behaviour. 503 means "storage unavailable, retryable"; 500 never leaks exception text.
 */
@RestControllerAdvice(assignableTypes = TrafficQueryController.class)
@ConditionalOnProperty(name = "cc.role", havingValue = "control")
public class QueryExceptionHandler {

    private static final Logger log = LoggerFactory.getLogger(QueryExceptionHandler.class);

    @ExceptionHandler(TrafficQueryException.class)
    public ResponseEntity<TrafficQueryResponses.ErrorResponse> handleQuery(TrafficQueryException ex,
                                                                          HttpServletRequest request) {
        return error(ex.status(), ex.code(), ex.detail(), request);
    }

    @ExceptionHandler({DataAccessResourceFailureException.class, TransientDataAccessException.class})
    public ResponseEntity<TrafficQueryResponses.ErrorResponse> handleUnavailable(DataAccessException ex,
                                                                                 HttpServletRequest request) {
        log.warn("traffic query storage unavailable: {}", ex.toString());
        return error(HttpStatus.SERVICE_UNAVAILABLE, "report_unavailable",
                "report store unavailable; retry later", request);
    }

    @ExceptionHandler(DataAccessException.class)
    public ResponseEntity<TrafficQueryResponses.ErrorResponse> handleDataAccess(DataAccessException ex,
                                                                                HttpServletRequest request) {
        log.error("traffic query data access failure", ex);
        return internal(request);
    }

    @ExceptionHandler(Exception.class)
    public ResponseEntity<TrafficQueryResponses.ErrorResponse> handleUnexpected(Exception ex,
                                                                               HttpServletRequest request) {
        log.error("traffic query failed", ex);
        return internal(request);
    }

    private static ResponseEntity<TrafficQueryResponses.ErrorResponse> internal(HttpServletRequest request) {
        return error(HttpStatus.INTERNAL_SERVER_ERROR, "internal_error", "internal server error", request);
    }

    private static ResponseEntity<TrafficQueryResponses.ErrorResponse> error(
            HttpStatus status, String code, String detail, HttpServletRequest request) {
        String requestId = requestId(request);
        return ResponseEntity.status(status)
                .header(TrafficQueryController.REQUEST_ID_HEADER, requestId)
                .body(new TrafficQueryResponses.ErrorResponse(code, detail, requestId));
    }

    private static String requestId(HttpServletRequest request) {
        Object attribute = request.getAttribute(TrafficQueryController.REQUEST_ID_ATTRIBUTE);
        if (attribute instanceof String value && !value.isBlank()) {
            return value;
        }
        return UUID.randomUUID().toString();
    }
}
