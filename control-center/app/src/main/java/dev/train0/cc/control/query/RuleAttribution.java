package dev.train0.cc.control.query;

import com.google.protobuf.InvalidProtocolBufferException;
import dev.train0.cc.control.query.TrafficQueryResponses.RuleHit;
import dev.train0.cc.control.repo.ConfigRepository.StoredDocument;
import io.probe.control.agent.v2.ConfigDocument;

import java.util.HashMap;
import java.util.Map;

/** Resolves a reported rule index against the immutable document of the reported version. */
final class RuleAttribution {
    private final Map<Long, HistoricalDocument> documents = new HashMap<>();

    RuleAttribution(Map<Long, StoredDocument> storedDocuments) {
        storedDocuments.forEach((version, stored) -> {
            try {
                ConfigDocument document = ConfigDocument.parseFrom(stored.bytes());
                if (document.getSchemaVersion() == 1) {
                    documents.put(version, new HistoricalDocument(stored.groupId(), document));
                }
            } catch (InvalidProtocolBufferException ignored) {
                // Report the raw decision even if a historical document cannot be decoded.
            }
        });
    }

    RuleHit resolve(RuleDecision decision) {
        long version = decision.configVersion();
        long index = Integer.toUnsignedLong(decision.ruleIndex());
        String groupId = null;
        String ruleId = null;
        String attribution;
        if (version == 0) {
            attribution = "default_config";
        } else if (index == 0) {
            attribution = "no_rule";
        } else {
            HistoricalDocument historical = documents.get(version);
            if (historical != null && index <= historical.document().getRulesCount()) {
                var rule = historical.document().getRules((int) index - 1);
                if (rule.getRuleIndex() == index && !rule.getRuleId().isBlank()) {
                    groupId = historical.groupId();
                    ruleId = rule.getRuleId();
                }
            }
            attribution = ruleId == null ? "unresolved" : "matched";
        }
        return new RuleHit(version, index, groupId, ruleId, attribution, decision.action(),
                Integer.toUnsignedLong(decision.reason()), decision.packets());
    }

    private record HistoricalDocument(String groupId, ConfigDocument document) {}
}
