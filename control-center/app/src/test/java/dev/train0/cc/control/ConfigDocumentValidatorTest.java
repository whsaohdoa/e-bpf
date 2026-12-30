package dev.train0.cc.control;

import static org.assertj.core.api.Assertions.assertThat;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verifyNoInteractions;

import com.google.protobuf.CodedOutputStream;
import com.google.protobuf.TextFormat;
import io.grpc.Status;
import io.probe.control.agent.v2.ConfigDocument;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.util.Base64;
import java.util.Map;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.springframework.jdbc.core.JdbcTemplate;

/**
 * One accepting case plus one rejection per row of the design §7 validation table. Documents are
 * written as textproto so a test cannot drift from the wire format the validator actually sees.
 */
class ConfigDocumentValidatorTest {

    private static final String VALID_DOCUMENT = """
            schema_version: 1
            window_ms: 10000
            grace_ms: 2000
            src_prefix_v4: 24
            src_prefix_v6: 64
            default_action: DEFAULT_ACTION_PASS
            rules {
              rule_index: 1
              rule_id: "r-8080"
              priority: 10
              enabled: true
              match {
                family: FAMILY_IPV4
                protocol: L4_PROTOCOL_TCP
                src_prefix: "10.0.1.0/24"
                dst_addr: "10.0.2.5"
                dst_ports: 8080
              }
              action: ACTION_BLOCK
            }
            """;

    private final ConfigDocumentValidator validator = new ConfigDocumentValidator();

    @Test
    void acceptsTheContractVector() {
        ConfigDocument defaulted = document(VALID_DOCUMENT);
        validator.validate(defaulted);
        assertThat(defaulted.getFragPolicy()).isZero();
        assertThat(defaulted.hasFragTtlMs()).isFalse();
    }

    @ParameterizedTest
    @ValueSource(strings = {"frag_policy: 0 frag_ttl_ms: 1",
            "frag_policy: 1 frag_ttl_ms: 4294967295"})
    void acceptsExplicitFragmentPoliciesAndUnsignedTtlBoundaries(String fields) {
        validator.validate(document(VALID_DOCUMENT + fields));
    }

    @Test
    void rejectsInvalidFragmentPolicyAndZeroTtl() {
        assertRejected(VALID_DOCUMENT + "frag_policy: 2", "config.invalid_document", "frag_policy");
        assertRejected(VALID_DOCUMENT + "frag_policy: 4294967295", "config.invalid_document", "frag_policy");
        assertRejected(VALID_DOCUMENT + "frag_ttl_ms: 0", "config.invalid_document", "frag_ttl_ms");
    }

    @Test
    void rejectsOversizedTtlInTextprotoAndOverflowInBinaryPublish() throws IOException {
        JdbcTemplate jdbc = mock(JdbcTemplate.class);
        var controller = new ConfigPublishController(new ConfigPublisher(validator, jdbc));
        assertInvalidPublish(controller, "document_textproto",
                VALID_DOCUMENT + "frag_ttl_ms: 4294967296", "4294967296");
        for (var field : Map.of(ConfigDocument.FRAG_POLICY_FIELD_NUMBER, "frag_policy",
                ConfigDocument.FRAG_TTL_MS_FIELD_NUMBER, "frag_ttl_ms").entrySet()) {
            ByteArrayOutputStream bytes = new ByteArrayOutputStream();
            document(VALID_DOCUMENT).writeTo(bytes);
            CodedOutputStream wire = CodedOutputStream.newInstance(bytes);
            wire.writeUInt64(field.getKey(), 4_294_967_297L);
            wire.flush();
            assertInvalidPublish(controller, "document_base64",
                    Base64.getEncoder().encodeToString(bytes.toByteArray()), field.getValue());
        }
        verifyNoInteractions(jdbc);
    }

    private static void assertInvalidPublish(ConfigPublishController controller, String key,
            String value, String field) {
        var response = controller.publish(Map.of("group_id", "test", "published_by", "test", key, value));
        assertThat(response.getStatusCode().value()).isEqualTo(400);
        assertThat(response.getBody()).containsEntry("error_code", "config.invalid_document");
        assertThat(response.getBody().get("detail").toString()).contains(field);
    }

    @Test
    void rejectsUnknownSchemaVersion() {
        assertRejected(VALID_DOCUMENT.replace("schema_version: 1", "schema_version: 2"),
                "config.schema_unsupported", "schema_version");
    }

    @Test
    void rejectsWindowOutsideRange() {
        assertRejected(VALID_DOCUMENT.replace("window_ms: 10000", "window_ms: 999"),
                "config.invalid_document", "window_ms");
    }

    @Test
    void rejectsGraceLargerThanWindow() {
        assertRejected(VALID_DOCUMENT
                        .replace("window_ms: 10000", "window_ms: 1000")
                        .replace("grace_ms: 2000", "grace_ms: 1001"),
                "config.invalid_document", "grace_ms");
    }

    @Test
    void rejectsIpv4PrefixTooLong() {
        assertRejected(VALID_DOCUMENT.replace("src_prefix_v4: 24", "src_prefix_v4: 33"),
                "config.invalid_document", "src_prefix_v4");
    }

    @Test
    void rejectsIpv6PrefixTooLong() {
        assertRejected(VALID_DOCUMENT.replace("src_prefix_v6: 64", "src_prefix_v6: 129"),
                "config.invalid_document", "src_prefix_v6");
    }

    @Test
    void rejectsDropDefaultAction() {
        assertRejected(VALID_DOCUMENT.replace("DEFAULT_ACTION_PASS", "DEFAULT_ACTION_DROP"),
                "config.unsupported_default_action", "default_action");
    }

    @Test
    void rejectsMoreThanTwentyRules() {
        assertRejected(documentWithRules(21), "config.invalid_document", "rules count");
    }

    @Test
    void rejectsWrongRuleIndex() {
        assertRejected(documentWithRules(2).replace("rule_index: 2", "rule_index: 3"),
                "config.invalid_document", "rule_index");
    }

    @Test
    void rejectsMalformedRuleId() {
        assertRejected(documentWithRules(1).replace("\"r-1\"", "\"R-1\""),
                "config.invalid_document", "rule_id");
    }

    @Test
    void rejectsDuplicateRuleId() {
        assertRejected(documentWithRules(2).replace("\"r-2\"", "\"r-1\""),
                "config.invalid_document", "rule_id");
    }

    @Test
    void rejectsPriorityOutsideRange() {
        assertRejected(documentWithRules(1).replace("priority: 1", "priority: 0"),
                "config.invalid_document", "priority");
    }

    @Test
    void rejectsDuplicatePriority() {
        assertRejected(documentWithRules(2).replace("priority: 2", "priority: 1"),
                "config.invalid_document", "priority");
    }

    @Test
    void rejectsDstPortOutsideRange() {
        assertRejected(VALID_DOCUMENT.replace("dst_ports: 8080", "dst_ports: 65536"),
                "config.invalid_document", "dst_ports");
    }

    @Test
    void rejectsDstAddressCidrsAndFamilyConflicts() {
        assertRejected(VALID_DOCUMENT.replace("dst_addr: \"10.0.2.5\"", "dst_addr: \"10.0.2.0/24\""),
                "config.invalid_document", "single address");
        assertRejected(VALID_DOCUMENT.replace("dst_addr: \"10.0.2.5\"", "dst_addr: \"fd00:99::1\""),
                "config.invalid_document", "address family");
        assertRejected(VALID_DOCUMENT.replace("FAMILY_IPV4", "FAMILY_ANY")
                        .replace("dst_addr: \"10.0.2.5\"", "dst_addr: \"fd00:99::1\""),
                "config.invalid_document", "conflicting address families");
    }

    @Test
    void rejectsIcmpDestinationPortsAndTooManyPorts() {
        assertRejected(VALID_DOCUMENT.replace("L4_PROTOCOL_TCP", "L4_PROTOCOL_ICMP"),
                "config.invalid_document", "ICMP");
        String ports = VALID_DOCUMENT.replace("dst_ports: 8080",
                "dst_ports: 1\n                dst_ports: 2\n                dst_ports: 3\n                dst_ports: 4\n                dst_ports: 5\n                dst_ports: 6\n                dst_ports: 7\n                dst_ports: 8\n                dst_ports: 9");
        assertRejected(ports, "config.invalid_document", "at most 8");
    }

    private static void assertRejected(String textproto, String errorCode, String detailContains) {
        AgentRpcException failure = null;
        try {
            new ConfigDocumentValidator().validate(document(textproto));
        } catch (AgentRpcException e) {
            failure = e;
        }
        assertThat(failure)
                .as("expected %s mentioning %s", errorCode, detailContains)
                .isNotNull();
        assertThat(failure.code()).isEqualTo(Status.Code.INVALID_ARGUMENT);
        assertThat(failure.errorCode()).isEqualTo(errorCode);
        assertThat(failure.detail()).contains(detailContains);
    }

    private static ConfigDocument document(String textproto) {
        try {
            return TextFormat.parse(textproto, ConfigDocument.class);
        } catch (TextFormat.ParseException e) {
            throw new IllegalArgumentException("test fixture is not valid textproto", e);
        }
    }

    private static String documentWithRules(int ruleCount) {
        StringBuilder text = new StringBuilder("""
                schema_version: 1
                window_ms: 10000
                grace_ms: 2000
                src_prefix_v4: 24
                src_prefix_v6: 64
                default_action: DEFAULT_ACTION_PASS
                """);
        for (int i = 0; i < ruleCount; i++) {
            text.append("rules {\n")
                    .append("  rule_index: ").append(i + 1).append('\n')
                    .append("  rule_id: \"r-").append(i + 1).append("\"\n")
                    .append("  priority: ").append(i + 1).append('\n')
                    .append("  match { family: FAMILY_IPV4 protocol: L4_PROTOCOL_TCP "
                            + "dst_ports: 8080 }\n")
                    .append("}\n");
        }
        return text.toString();
    }
}
