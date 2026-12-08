package dev.train0.cc.control;

import static org.assertj.core.api.Assertions.assertThat;

import io.grpc.Metadata;
import io.grpc.Status;
import io.grpc.StatusException;
import io.grpc.StatusRuntimeException;
import org.junit.jupiter.api.Test;

/**
 * Unit coverage of {@link AgentErrorHandler} (design §4.4, plan WP0b P1-1).
 *
 * <p>Agents branch on three things, so each assertion pins all that applies: the gRPC status, the
 * stable {@code x-error-code} trailer, and - only for failures that carry a backoff hint - the
 * {@code x-retry-after-ms} trailer. No server and no database are involved: the handler is a pure
 * function of the throwable, which is exactly why the {@code INTERNAL} path must not leak the
 * original message onto the wire.
 */
class AgentErrorHandlerTest {

    private final AgentErrorHandler handler = new AgentErrorHandler();

    @Test
    void hintedRpcFailureCarriesStatusErrorCodeAndRetryHint() {
        StatusException mapped = handler.handleException(new AgentRpcException(
                Status.Code.RESOURCE_EXHAUSTED, "server.busy", "control plane is busy", 1000));

        assertThat(mapped.getStatus().getCode()).isEqualTo(Status.Code.RESOURCE_EXHAUSTED);
        assertThat(mapped.getStatus().getDescription()).isEqualTo("control plane is busy");
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.ERROR_CODE_KEY))
                .isEqualTo("server.busy");
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.RETRY_AFTER_MS_KEY))
                .isEqualTo("1000");
    }

    @Test
    void unhintedRpcFailureHasNoRetryHint() {
        StatusException mapped = handler.handleException(new AgentRpcException(
                Status.Code.RESOURCE_EXHAUSTED, AgentControlService.REQUEST_TOO_LARGE,
                "Register: message exceeds 1 MiB"));

        assertThat(mapped.getStatus().getCode()).isEqualTo(Status.Code.RESOURCE_EXHAUSTED);
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.ERROR_CODE_KEY))
                .isEqualTo("request.too_large");
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.RETRY_AFTER_MS_KEY))
                .as("request.too_large must not invite a retry of the same message")
                .isNull();
    }

    @Test
    void statusExceptionIsPassedThroughUnchanged() {
        StatusException original = Status.UNIMPLEMENTED
                .withDescription("no push channel")
                .asException();

        assertThat(handler.handleException(original)).isSameAs(original);
    }

    @Test
    void statusRuntimeExceptionKeepsStatusAndTrailers() {
        Metadata trailers = new Metadata();
        trailers.put(RequestIdInterceptor.ERROR_CODE_KEY, "agent.revoked");
        StatusRuntimeException original = Status.FAILED_PRECONDITION
                .withDescription("revoked")
                .asRuntimeException(trailers);

        StatusException mapped = handler.handleException(original);

        assertThat(mapped.getStatus().getCode()).isEqualTo(Status.Code.FAILED_PRECONDITION);
        assertThat(mapped.getStatus().getDescription()).isEqualTo("revoked");
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.ERROR_CODE_KEY))
                .isEqualTo("agent.revoked");
    }

    @Test
    void uncheckedExceptionBecomesInternalWithoutLeakingTheMessage() {
        StatusException mapped = handler.handleException(
                new IllegalStateException("jdbc url=jdbc:postgresql://db:5432/control?password=secret"));

        assertThat(mapped.getStatus().getCode()).isEqualTo(Status.Code.INTERNAL);
        assertThat(mapped.getStatus().getDescription()).isEqualTo("internal server error");
        assertThat(mapped.getStatus().getDescription()).doesNotContain("secret");
        assertThat(mapped.getTrailers().get(RequestIdInterceptor.ERROR_CODE_KEY))
                .isEqualTo(AgentErrorHandler.SERVER_ERROR_CODE);
    }
}
