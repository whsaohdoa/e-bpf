package dev.train0.cc.control.query;

import tools.jackson.core.JacksonException;
import tools.jackson.databind.JsonNode;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.node.ObjectNode;

import java.time.Instant;
import java.util.Base64;
import java.util.regex.Pattern;

/** Opaque base64url keyset cursors; versioned so incompatible payloads fail with {@code invalid_range}. */
final class CursorCodec {

    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final Pattern KEY_HASH_HEX = Pattern.compile("[0-9a-f]{64}");
    private static final int VERSION = 1;
    private static final int MAX_CURSOR_BYTES = 4096;

    private CursorCodec() {
    }

    record WindowsCursor(Instant windowStart, String agentId, long windowId) {
    }

    record SamplesCursor(String agentId, long windowId, String keyHashHex, long tsOffsetNs) {
    }

    static String encodeWindows(Instant windowStart, String agentId, long windowId) {
        ObjectNode node = MAPPER.createObjectNode();
        node.put("v", VERSION);
        node.put("t", epochMicros(windowStart));
        node.put("a", agentId);
        node.put("w", windowId);
        return encode(node);
    }

    static WindowsCursor decodeWindows(String cursor) {
        JsonNode node = decode(cursor);
        JsonNode start = required(node, "t");
        JsonNode agent = required(node, "a");
        JsonNode window = required(node, "w");
        if (!start.isIntegralNumber() || !agent.isTextual() || !window.isIntegralNumber()) {
            throw invalidCursor();
        }
        return new WindowsCursor(fromEpochMicros(start.asLong()), agent.asText(), window.asLong());
    }

    static String encodeSamples(String agentId, long windowId, String keyHashHex, long tsOffsetNs) {
        ObjectNode node = MAPPER.createObjectNode();
        node.put("v", VERSION);
        node.put("a", agentId);
        node.put("w", windowId);
        node.put("k", keyHashHex);
        node.put("ts", tsOffsetNs);
        return encode(node);
    }

    static SamplesCursor decodeSamples(String cursor) {
        JsonNode node = decode(cursor);
        JsonNode agent = required(node, "a");
        JsonNode window = required(node, "w");
        JsonNode keyHash = required(node, "k");
        JsonNode offset = required(node, "ts");
        if (!agent.isTextual() || !window.isIntegralNumber() || !keyHash.isTextual()
                || !offset.isIntegralNumber() || !KEY_HASH_HEX.matcher(keyHash.asText()).matches()) {
            throw invalidCursor();
        }
        return new SamplesCursor(agent.asText(), window.asLong(), keyHash.asText(), offset.asLong());
    }

    private static String encode(JsonNode node) {
        try {
            return Base64.getUrlEncoder().withoutPadding().encodeToString(MAPPER.writeValueAsBytes(node));
        } catch (JacksonException ex) {
            throw new IllegalStateException("failed to encode cursor", ex);
        }
    }

    private static JsonNode decode(String cursor) {
        if (cursor == null || cursor.isBlank()) {
            throw invalidCursor();
        }
        try {
            byte[] bytes = Base64.getUrlDecoder().decode(cursor.trim());
            if (bytes.length > MAX_CURSOR_BYTES) {
                throw invalidCursor();
            }
            JsonNode node = MAPPER.readTree(bytes);
            if (node == null || !node.isObject() || !node.path("v").isIntegralNumber()
                    || node.path("v").asInt() != VERSION) {
                throw invalidCursor();
            }
            return node;
        } catch (IllegalArgumentException | JacksonException ex) {
            throw invalidCursor();
        }
    }

    private static JsonNode required(JsonNode node, String field) {
        JsonNode value = node.get(field);
        if (value == null || value.isNull()) {
            throw invalidCursor();
        }
        return value;
    }

    private static TrafficQueryException invalidCursor() {
        return TrafficQueryException.invalidRange("invalid cursor");
    }

    private static long epochMicros(Instant instant) {
        return Math.addExact(Math.multiplyExact(instant.getEpochSecond(), 1_000_000L),
                instant.getNano() / 1_000L);
    }

    private static Instant fromEpochMicros(long micros) {
        return Instant.ofEpochSecond(Math.floorDiv(micros, 1_000_000L),
                Math.floorMod(micros, 1_000_000L) * 1_000L);
    }
}
