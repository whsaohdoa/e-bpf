package dev.train0.cc.control;

import com.google.protobuf.CodedInputStream;
import com.google.protobuf.WireFormat;
import io.grpc.Status;
import io.probe.control.agent.v2.ConfigDocument;
import io.probe.control.agent.v2.DefaultAction;
import io.probe.control.agent.v2.Rule;
import io.probe.control.agent.v2.RuleMatch;
import java.io.IOException;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.UnknownHostException;
import java.util.HashSet;
import java.util.Set;
import java.util.regex.Pattern;
import org.springframework.stereotype.Component;

/**
 * Contract §6.2 checks that proto cannot express, following the design §7 table. Every
 * rejection is {@code INVALID_ARGUMENT} with a stable {@code config.*} code, and the detail names
 * the offending field so an agent operator can fix the document without diffing protos.
 *
 * <p>Order is intentional: document-level fields first, then rules in declaration order. The
 * first violation wins, which keeps the error deterministic for identical input.
 */
@Component
class ConfigDocumentValidator {

    static final int MAX_RULES = 20;
    static final int MIN_WINDOW_MS = 1_000;
    static final int MAX_WINDOW_MS = 60_000;
    static final int MAX_SRC_PREFIX_V4 = 32;
    static final int MAX_SRC_PREFIX_V6 = 128;
    static final int MIN_PRIORITY = 1;
    static final int MAX_PRIORITY = 1_000;
    static final int MAX_RULE_PORTS = 8;

    private static final Pattern RULE_ID = Pattern.compile("^[a-z0-9][a-z0-9._-]{0,31}$");
    private static final Pattern IPV6_LITERAL = Pattern.compile("[0-9A-Fa-f:.]+");

    // The generated uint32 decoder truncates wider varints. Check the two fragment fields
    // before decoding the binary publish request so that overflow cannot become DROP or a TTL.
    static void validateFragmentWireValues(byte[] bytes) throws IOException {
        CodedInputStream input = CodedInputStream.newInstance(bytes);
        int tag;
        while ((tag = input.readTag()) != 0) {
            String field = switch (WireFormat.getTagFieldNumber(tag)) {
                case ConfigDocument.FRAG_POLICY_FIELD_NUMBER -> "frag_policy";
                case ConfigDocument.FRAG_TTL_MS_FIELD_NUMBER -> "frag_ttl_ms";
                default -> null;
            };
            if (field == null) {
                if (!input.skipField(tag)) {
                    return;
                }
                continue;
            }
            if (WireFormat.getTagWireType(tag) != WireFormat.WIRETYPE_VARINT) {
                throw reject("config.invalid_document", field + " must be encoded as uint32");
            }
            int start = input.getTotalBytesRead();
            input.readUInt64();
            for (int i = start + 4; i < input.getTotalBytesRead(); i++) {
                int overflowBits = i == start + 4 ? 0x70 : 0x7f;
                if ((bytes[i] & overflowBits) != 0) {
                    throw reject("config.invalid_document", field + " exceeds uint32");
                }
            }
        }
    }

    void validate(ConfigDocument doc) {
        if (doc.getSchemaVersion() != 1) {
            // Only schema 1 exists in Train 0. A newer document must be rejected instead of
            // being interpreted with the old semantics (contract appendix B).
            throw reject("config.schema_unsupported",
                    "schema_version must be 1 but was " + doc.getSchemaVersion());
        }
        if (doc.getWindowMs() < MIN_WINDOW_MS || doc.getWindowMs() > MAX_WINDOW_MS) {
            throw reject("config.invalid_document",
                    "window_ms must be within 1000..60000 but was " + doc.getWindowMs());
        }
        if (doc.getGraceMs() > doc.getWindowMs()) {
            throw reject("config.invalid_document",
                    "grace_ms must be <= window_ms (" + doc.getWindowMs() + ") but was "
                            + doc.getGraceMs());
        }
        if (doc.getSrcPrefixV4() > MAX_SRC_PREFIX_V4) {
            throw reject("config.invalid_document",
                    "src_prefix_v4 must be within 0..32 but was " + doc.getSrcPrefixV4());
        }
        if (doc.getSrcPrefixV6() > MAX_SRC_PREFIX_V6) {
            throw reject("config.invalid_document",
                    "src_prefix_v6 must be within 0..128 but was " + doc.getSrcPrefixV6());
        }
        if (doc.getDefaultAction() != DefaultAction.DEFAULT_ACTION_PASS) {
            // Train 0 only ships allow-by-default; a DROP default would silently blackhole
            // traffic when an agent loses its config, so it stays unsupported for now.
            throw reject("config.unsupported_default_action",
                    "default_action must be DEFAULT_ACTION_PASS but was " + doc.getDefaultAction());
        }
        if (Integer.compareUnsigned(doc.getFragPolicy(), 1) > 0) {
            throw reject("config.invalid_document",
                    "frag_policy must be within 0..1 but was "
                            + Integer.toUnsignedString(doc.getFragPolicy()));
        }
        // The Java int carries the full unsigned 32-bit range, including negative bit patterns.
        if (doc.hasFragTtlMs() && doc.getFragTtlMs() == 0) {
            throw reject("config.invalid_document", "frag_ttl_ms must be positive");
        }
        if (doc.getRulesCount() > MAX_RULES) {
            throw reject("config.invalid_document",
                    "rules count must be <= " + MAX_RULES + " but was " + doc.getRulesCount());
        }

        Set<String> seenRuleIds = new HashSet<>();
        Set<Integer> seenPriorities = new HashSet<>();
        for (int i = 0; i < doc.getRulesCount(); i++) {
            Rule rule = doc.getRules(i);
            String path = "rules[" + i + "].";
            if (rule.getRuleIndex() != i + 1) {
                throw reject("config.invalid_document",
                        path + "rule_index must be " + (i + 1) + " but was " + rule.getRuleIndex());
            }
            if (!RULE_ID.matcher(rule.getRuleId()).matches()) {
                throw reject("config.invalid_document",
                        path + "rule_id must match ^[a-z0-9][a-z0-9._-]{0,31}$ but was \""
                                + rule.getRuleId() + "\"");
            }
            if (!seenRuleIds.add(rule.getRuleId())) {
                throw reject("config.invalid_document",
                        path + "rule_id is already used by an earlier rule: " + rule.getRuleId());
            }
            if (rule.getPriority() < MIN_PRIORITY || rule.getPriority() > MAX_PRIORITY) {
                throw reject("config.invalid_document",
                        path + "priority must be within 1..1000 but was " + rule.getPriority());
            }
            if (!seenPriorities.add(rule.getPriority())) {
                throw reject("config.invalid_document",
                        path + "priority is already used by an earlier rule: " + rule.getPriority());
            }
            RuleMatch match = rule.getMatch();
            int family = match.getFamilyValue();
            if (family != 0 && family != 4 && family != 6) {
                throw reject("config.invalid_document",
                        path + "match.family must be FAMILY_ANY, FAMILY_IPV4 or FAMILY_IPV6 but was "
                                + family);
            }
            int protocol = match.getProtocolValue();
            if (protocol != 0 && protocol != 1 && protocol != 6 && protocol != 17 && protocol != 58) {
                throw reject("config.invalid_document",
                        path + "match.protocol must be ANY, ICMP, TCP, UDP or ICMPV6 but was "
                                + protocol);
            }
            Address src = match.getSrcPrefix().isEmpty()
                    ? null
                    : parseAddress(path + "match.src_prefix", match.getSrcPrefix(), false);
            Address dst = match.getDstAddr().isEmpty()
                    ? null
                    : parseAddress(path + "match.dst_addr", match.getDstAddr(), true);
            if ((src != null && family != 0 && src.family() != family)
                    || (dst != null && family != 0 && dst.family() != family)) {
                throw reject("config.invalid_document",
                        path + "match.family conflicts with an address family");
            }
            if (src != null && dst != null && src.family() != dst.family()) {
                throw reject("config.invalid_document",
                        path + "match.src_prefix and match.dst_addr have conflicting address families");
            }
            if (match.getDstPortsCount() > MAX_RULE_PORTS) {
                throw reject("config.invalid_document",
                        path + "match.dst_ports must contain at most " + MAX_RULE_PORTS + " ports");
            }
            for (int j = 0; j < match.getDstPortsCount(); j++) {
                int port = match.getDstPorts(j);
                if (port < 1 || port > 65_535) {
                    throw reject("config.invalid_document",
                            path + "match.dst_ports[" + j + "] must be within 1..65535 but was "
                                    + port);
                }
            }
            if ((protocol == 1 || protocol == 58) && match.getDstPortsCount() != 0) {
                throw reject("config.invalid_document",
                        path + "match.dst_ports cannot be used with ICMP or ICMPV6");
            }
            int action = rule.getActionValue();
            if (action != 0 && action != 1) {
                throw reject("config.invalid_document",
                        path + "action must be ACTION_PASS or ACTION_BLOCK but was " + action);
            }
        }
    }

    private static Address parseAddress(String field, String text, boolean single) {
        if (text.isEmpty() || text.indexOf('%') >= 0) {
            throw reject("config.invalid_document", field + " must be an IPv4/IPv6 literal");
        }
        String[] parts = text.split("/", -1);
        if (parts.length > 2 || (single && parts.length != 1)) {
            throw reject("config.invalid_document",
                    field + (single ? " must be a single address" : " has an invalid prefix"));
        }
        String literal = parts[0];
        if (literal.startsWith("[") || literal.endsWith("]")) {
            if (!literal.startsWith("[") || !literal.endsWith("]")) {
                throw reject("config.invalid_document", field + " has an invalid bracketed address");
            }
            literal = literal.substring(1, literal.length() - 1);
        }
        if (literal.isEmpty()) {
            throw reject("config.invalid_document", field + " must be an IPv4/IPv6 literal");
        }
        int family;
        byte[] bytes;
        if (literal.indexOf(':') < 0) {
            String[] octets = literal.split("\\.", -1);
            if (octets.length != 4) {
                throw reject("config.invalid_document", field + " is not a valid IPv4 address");
            }
            bytes = new byte[4];
            for (int i = 0; i < octets.length; i++) {
                if (!octets[i].matches("0|[1-9][0-9]{0,2}")) {
                    throw reject("config.invalid_document", field + " is not a valid IPv4 address");
                }
                int value;
                try {
                    value = Integer.parseInt(octets[i]);
                } catch (NumberFormatException e) {
                    value = -1;
                }
                if (value > 255) {
                    throw reject("config.invalid_document", field + " is not a valid IPv4 address");
                }
                bytes[i] = (byte) value;
            }
            family = 4;
        } else {
            if (!IPV6_LITERAL.matcher(literal).matches()) {
                throw reject("config.invalid_document", field + " is not a valid IPv6 address");
            }
            try {
                InetAddress address = InetAddress.getByName(literal);
                if (!(address instanceof Inet6Address)) {
                    throw new UnknownHostException(literal);
                }
                bytes = address.getAddress();
                family = 6;
            } catch (UnknownHostException e) {
                throw reject("config.invalid_document", field + " is not a valid IPv6 address");
            }
        }
        int maxPrefix = family == 4 ? 32 : 128;
        int prefix = maxPrefix;
        if (parts.length == 2) {
            if (parts[1].isEmpty() || !parts[1].matches("[0-9]+")) {
                throw reject("config.invalid_document", field + " has an invalid prefix length");
            }
            try {
                prefix = Integer.parseInt(parts[1]);
            } catch (NumberFormatException e) {
                prefix = -1;
            }
            if (prefix < 0 || prefix > maxPrefix) {
                throw reject("config.invalid_document", field + " has an invalid prefix length");
            }
        }
        return new Address(family, prefix, bytes);
    }

    private record Address(int family, int prefix, byte[] bytes) {
    }

    private static AgentRpcException reject(String errorCode, String detail) {
        return new AgentRpcException(Status.Code.INVALID_ARGUMENT, errorCode, detail);
    }
}
