package dev.train0.cc.control.query;

import static org.assertj.core.api.Assertions.assertThat;

import org.junit.jupiter.api.Test;
import org.springframework.dao.DataAccessResourceFailureException;
import org.springframework.http.HttpStatus;
import org.springframework.http.ResponseEntity;
import org.springframework.jdbc.BadSqlGrammarException;
import org.springframework.mock.web.MockHttpServletRequest;

/** Error envelope and HTTP mapping for the query controller only. */
class QueryExceptionHandlerTest {

    private final QueryExceptionHandler handler = new QueryExceptionHandler();

    private static MockHttpServletRequest requestWithId(String requestId) {
        MockHttpServletRequest request = new MockHttpServletRequest();
        if (requestId != null) {
            request.setAttribute(TrafficQueryController.REQUEST_ID_ATTRIBUTE, requestId);
        }
        return request;
    }

    @Test
    void invalidRangeMapsTo400AndEchoesRequestId() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleQuery(
                TrafficQueryException.invalidRange("from must be before to"),
                requestWithId("req-abc"));

        assertThat(response.getStatusCode()).isEqualTo(HttpStatus.BAD_REQUEST);
        assertThat(response.getHeaders().getFirst(TrafficQueryController.REQUEST_ID_HEADER))
                .isEqualTo("req-abc");
        TrafficQueryResponses.ErrorResponse body = response.getBody();
        assertThat(body).isNotNull();
        assertThat(body.code()).isEqualTo("invalid_range");
        assertThat(body.detail()).isEqualTo("from must be before to");
        assertThat(body.requestId()).isEqualTo("req-abc");
    }

    @Test
    void tooManyAgentsAndInvalidDimensionMapTo400() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> tooMany = handler.handleQuery(
                TrafficQueryException.tooManyAgents("too many"), requestWithId("r1"));
        assertThat(tooMany.getStatusCode()).isEqualTo(HttpStatus.BAD_REQUEST);
        assertThat(tooMany.getBody()).isNotNull();
        assertThat(tooMany.getBody().code()).isEqualTo("too_many_agents");

        ResponseEntity<TrafficQueryResponses.ErrorResponse> dimension = handler.handleQuery(
                TrafficQueryException.invalidDimension("bad dimension"), requestWithId("r2"));
        assertThat(dimension.getStatusCode()).isEqualTo(HttpStatus.BAD_REQUEST);
        assertThat(dimension.getBody()).isNotNull();
        assertThat(dimension.getBody().code()).isEqualTo("invalid_dimension");
    }

    @Test
    void unavailableStorageMapsTo503WithRetryableCode() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleQuery(
                TrafficQueryException.reportUnavailable("down"), requestWithId("r3"));
        assertThat(response.getStatusCode()).isEqualTo(HttpStatus.SERVICE_UNAVAILABLE);
        assertThat(response.getBody()).isNotNull();
        assertThat(response.getBody().code()).isEqualTo("report_unavailable");
    }

    @Test
    void springConnectionFailuresBecome503() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleUnavailable(
                new DataAccessResourceFailureException("connection refused"), requestWithId("r4"));
        assertThat(response.getStatusCode()).isEqualTo(HttpStatus.SERVICE_UNAVAILABLE);
        assertThat(response.getBody()).isNotNull();
        assertThat(response.getBody().code()).isEqualTo("report_unavailable");
        assertThat(response.getBody().detail()).doesNotContain("connection refused");
    }

    @Test
    void unexpectedSqlFailureBecomes500WithoutLeakingDetails() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleDataAccess(
                new BadSqlGrammarException("report", "select * from control.report", null),
                requestWithId("r5"));
        assertThat(response.getStatusCode()).isEqualTo(HttpStatus.INTERNAL_SERVER_ERROR);
        assertThat(response.getBody()).isNotNull();
        assertThat(response.getBody().code()).isEqualTo("internal_error");
        assertThat(response.getBody().detail()).isEqualTo("internal server error");
        assertThat(response.getBody().detail()).doesNotContain("control.report");
    }

    @Test
    void unexpectedExceptionBecomes500WithFixedDetail() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleUnexpected(
                new IllegalStateException("secret: select * from control.report"), requestWithId("r6"));
        assertThat(response.getStatusCode()).isEqualTo(HttpStatus.INTERNAL_SERVER_ERROR);
        assertThat(response.getBody()).isNotNull();
        assertThat(response.getBody().code()).isEqualTo("internal_error");
        assertThat(response.getBody().detail()).isEqualTo("internal server error");
        assertThat(response.getBody().detail()).doesNotContain("secret").doesNotContain("select");
    }

    @Test
    void missingRequestIdIsGeneratedForBodyAndHeader() {
        ResponseEntity<TrafficQueryResponses.ErrorResponse> response = handler.handleQuery(
                TrafficQueryException.invalidRange("bad"), requestWithId(null));

        String header = response.getHeaders().getFirst(TrafficQueryController.REQUEST_ID_HEADER);
        assertThat(header).isNotBlank();
        assertThat(response.getBody()).isNotNull();
        assertThat(response.getBody().requestId()).isEqualTo(header);
        assertThat(header).matches("[0-9a-f-]{36}");
    }
}
