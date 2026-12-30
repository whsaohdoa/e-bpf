//! Validation of a `ConfigEnvelope` and conversion to `probe_common::ProbeConfig`
//! (contract §5.3, §6.2, §6.3).
//!
//! The order of the six checks is itself part of the contract: the control
//! plane and the agent run the same sequence, so on the same bad input both
//! sides must name the same error code. Every check therefore returns
//! immediately, and a document that violates two rules reports the earlier one.
//!
//! E6-a executes rules: every `enabled` rule is mirrored into the frozen ABI
//! ([`RuleEntry`]) and installed together with the config, so a document that
//! carries rules is applied and acknowledged as `APPLIED` with no degraded
//! feature (E6-a plan §3.2-§3.4).

use std::{collections::HashSet, error::Error, fmt};

use probe_common::{
    ACTION_BLOCK, ACTION_PASS, CONFIG_VERSION, FAMILY_IPV4, FAMILY_IPV6, MAX_RULE_PORTS,
    ProbeConfig, RuleEntry,
};
use prost::{
    Message,
    encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field},
};
use sha2::{Digest, Sha256};

use crate::{
    cidr::{Cidr, parse_cidr},
    error::AckErrorCode,
    pb,
};

/// `AckConfigRequest.error_detail` is limited to 512 characters.
const DETAIL_MAX_CHARS: usize = 512;

/// At most 20 rules per document (contract §6.2).
const MAX_RULES: usize = 20;

/// `rule_id` is `^[a-z0-9][a-z0-9._-]{0,31}$` (contract §6.2).
const RULE_ID_PATTERN: &str = "^[a-z0-9][a-z0-9._-]{0,31}$";
const MAX_RULE_ID_BYTES: usize = 32;

/// A config the agent refuses to apply, with the code it will acknowledge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// Code the agent sends back in `AckConfigRequest.error_code` (§12.3).
    pub code: AckErrorCode,
    /// Human-readable reason, at most 512 characters (§12.3).
    pub detail: String,
}

impl Rejection {
    /// Builds a rejection, truncating `detail` to the contract's limit.
    pub fn new(code: AckErrorCode, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        let detail = if detail.chars().count() > DETAIL_MAX_CHARS {
            detail.chars().take(DETAIL_MAX_CHARS).collect()
        } else {
            detail
        };
        Self { code, detail }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl Error for Rejection {}

/// A config that passed all six checks.
#[derive(Debug, Clone)]
pub struct ValidatedConfig {
    /// What the data path will install. `version` is the ABI version, not the
    /// envelope's config version, and `config_generation` is 0 here: the apply
    /// orchestration stamps the monotonic generation right before the write
    /// (E6-a plan §3.3).
    pub probe_config: ProbeConfig,
    /// The enabled rules in ascending priority order, already mapped to the
    /// frozen ABI. `rule_index` keeps the document's 1-based position, so a
    /// disabled rule leaves a hole instead of shifting its neighbours.
    pub rules: Vec<RuleEntry>,
    /// The decoded document, kept for callers that need the original text
    /// fields (prefix lengths are already in `probe_config`).
    pub document: pb::ConfigDocument,
    /// Number of rules in the document, for the ack's diagnostics.
    pub rule_count: usize,
}

/// Runs the six checks of contract §5.3 and converts the document.
///
/// `current_version` is the version the agent currently has applied (0 when
/// none), and `supported_schemas` lists the document schema versions this
/// build understands.
pub fn validate(
    env: &pb::ConfigEnvelope,
    current_version: u64,
    supported_schemas: &[u32],
) -> Result<ValidatedConfig, Rejection> {
    // 1. The version must move forward, otherwise the agent would re-apply an
    //    older config after a reconnect.
    if env.version <= current_version {
        return Err(Rejection::new(
            AckErrorCode::StaleVersion,
            format!(
                "envelope version {} is not newer than the applied version {current_version}",
                env.version
            ),
        ));
    }

    // 2. Schema negotiation.
    if !supported_schemas.contains(&env.schema_version) {
        return Err(Rejection::new(
            AckErrorCode::SchemaUnsupported,
            format!(
                "schema {} is not supported (supported: {supported_schemas:?})",
                env.schema_version
            ),
        ));
    }

    // 3. Integrity, over the bytes as received: re-serialising first would make
    //    the hash depend on our own encoder.
    let hash_len = env.content_sha256.len();
    if hash_len != 32 {
        return Err(Rejection::new(
            AckErrorCode::HashMismatch,
            format!("content_sha256 is {hash_len} bytes, expected 32"),
        ));
    }
    let actual = Sha256::digest(&env.document);
    if actual.as_slice() != env.content_sha256.as_slice() {
        return Err(Rejection::new(
            AckErrorCode::HashMismatch,
            format!(
                "content_sha256 {} does not match document digest {}",
                hex(&env.content_sha256),
                hex(&actual)
            ),
        ));
    }

    // 4. Protobuf decoding.
    check_fragment_wire_values(&env.document)?;
    let document = pb::ConfigDocument::decode(env.document.as_slice()).map_err(|err| {
        Rejection::new(
            AckErrorCode::InvalidDocument,
            format!("document does not decode as ConfigDocument: {err}"),
        )
    })?;

    // 5. Value ranges.
    check_document(&document, env.schema_version)?;

    // 6. Capability trimming.
    if document.default_action != pb::DefaultAction::Pass as i32 {
        return Err(Rejection::new(
            AckErrorCode::UnsupportedDefaultAction,
            format!(
                "default_action {} is not supported in Train 0; only PASS is accepted",
                document.default_action
            ),
        ));
    }

    let rule_count = document.rules.len();
    // The generation is assigned by the apply orchestration, not here: this is
    // the mapping every caller sees, with 0 meaning "not installed yet".
    let (probe_config, rules) = to_data_plane(&document, 0);

    Ok(ValidatedConfig {
        probe_config,
        rules,
        document,
        rule_count,
    })
}

// Prost casts uint32 varints to u32. Reject out-of-range wire values before they can wrap.
fn check_fragment_wire_values(mut bytes: &[u8]) -> Result<(), Rejection> {
    let decode_error = |err| invalid(format!("document does not decode as ConfigDocument: {err}"));
    while !bytes.is_empty() {
        let (tag, wire_type) = decode_key(&mut bytes).map_err(decode_error)?;
        let field = match tag {
            8 => "frag_policy",
            9 => "frag_ttl_ms",
            _ => {
                skip_field(wire_type, tag, &mut bytes, DecodeContext::default())
                    .map_err(decode_error)?;
                continue;
            }
        };
        if wire_type != WireType::Varint {
            return Err(invalid(format!("{field} must be encoded as uint32")));
        }
        if decode_varint(&mut bytes).map_err(decode_error)? > u64::from(u32::MAX) {
            return Err(invalid(format!("{field} exceeds uint32")));
        }
    }
    Ok(())
}

/// Step 5: every §6.2 range, in document order.
fn check_document(document: &pb::ConfigDocument, envelope_schema: u32) -> Result<(), Rejection> {
    if document.schema_version != envelope_schema {
        return Err(invalid(format!(
            "document schema_version {} does not match envelope schema_version {envelope_schema}",
            document.schema_version
        )));
    }
    if !(1_000..=60_000).contains(&document.window_ms) {
        return Err(invalid(format!(
            "window_ms {} is outside 1000..=60000",
            document.window_ms
        )));
    }
    if document.grace_ms > document.window_ms {
        return Err(invalid(format!(
            "grace_ms {} exceeds window_ms {}",
            document.grace_ms, document.window_ms
        )));
    }
    if document.src_prefix_v4 > 32 {
        return Err(invalid(format!(
            "src_prefix_v4 {} is outside 0..=32",
            document.src_prefix_v4
        )));
    }
    if document.src_prefix_v6 > 128 {
        return Err(invalid(format!(
            "src_prefix_v6 {} is outside 0..=128",
            document.src_prefix_v6
        )));
    }
    if document.frag_policy > u32::from(probe_common::fragment::FRAG_POLICY_PASS) {
        return Err(invalid(format!(
            "frag_policy {} is outside 0..=1",
            document.frag_policy
        )));
    }
    if document.frag_ttl_ms == Some(0) {
        return Err(invalid("frag_ttl_ms must be positive".to_owned()));
    }
    if document.rules.len() > MAX_RULES {
        return Err(invalid(format!(
            "{} rules exceed the limit of {MAX_RULES}",
            document.rules.len()
        )));
    }

    let mut rule_ids: HashSet<&str> = HashSet::with_capacity(document.rules.len());
    let mut priorities: HashSet<u32> = HashSet::with_capacity(document.rules.len());
    for (index, rule) in document.rules.iter().enumerate() {
        let expected_index = index as u32 + 1;
        if rule.rule_index != expected_index {
            return Err(invalid(format!(
                "rules[{index}] has rule_index {}, expected {expected_index}",
                rule.rule_index
            )));
        }
        check_rule_id(index, &rule.rule_id)?;
        if !rule_ids.insert(rule.rule_id.as_str()) {
            return Err(invalid(format!(
                "rules[{index}] repeats rule_id {:?}",
                rule.rule_id
            )));
        }
        if !(1..=1_000).contains(&rule.priority) {
            return Err(invalid(format!(
                "rules[{index}] has priority {} outside 1..=1000",
                rule.priority
            )));
        }
        if !priorities.insert(rule.priority) {
            return Err(invalid(format!(
                "rules[{index}] repeats priority {}",
                rule.priority
            )));
        }
        check_match(index, rule)?;
        // `action` is `PASS` or `BLOCK` (contract §6.2). The ABI mapping is
        // explicit, so an unknown value must never reach it.
        if pb::Action::try_from(rule.action).is_err() {
            return Err(invalid(format!(
                "rules[{index}] action {} is not a known Action value",
                rule.action
            )));
        }
    }

    Ok(())
}

/// `rule_id` syntax (the uniqueness check lives in [`check_document`]).
fn check_rule_id(index: usize, rule_id: &str) -> Result<(), Rejection> {
    let mut bytes = rule_id.bytes();
    let leading_ok = bytes.next().is_some_and(is_rule_id_start);
    let valid =
        leading_ok && rule_id.len() <= MAX_RULE_ID_BYTES && bytes.all(is_rule_id_continuation);
    if !valid {
        return Err(invalid(format!(
            "rules[{index}] has rule_id {rule_id:?} that does not match {RULE_ID_PATTERN}"
        )));
    }
    Ok(())
}

fn is_rule_id_start(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

fn is_rule_id_continuation(byte: u8) -> bool {
    is_rule_id_start(byte) || matches!(byte, b'.' | b'_' | b'-')
}

/// Rule match fields: enum values must be known and addresses must parse.
///
/// An absent `match` means "any", so it carries nothing to check.
fn check_match(index: usize, rule: &pb::Rule) -> Result<(), Rejection> {
    let Some(rule_match) = rule.r#match.as_ref() else {
        return Ok(());
    };

    if pb::Family::try_from(rule_match.family).is_err() {
        return Err(invalid(format!(
            "rules[{index}] match.family {} is not a known Family value",
            rule_match.family
        )));
    }
    if pb::L4Protocol::try_from(rule_match.protocol).is_err() {
        return Err(invalid(format!(
            "rules[{index}] match.protocol {} is not a known L4Protocol value",
            rule_match.protocol
        )));
    }
    let src = if let Some(text) = rule_match.src_prefix.as_deref() {
        Some(parse_cidr(text).map_err(|err| {
            invalid(format!(
                "rules[{index}] src_prefix {text:?} is invalid: {err}"
            ))
        })?)
    } else {
        None
    };
    let dst = if let Some(text) = rule_match.dst_addr.as_deref() {
        if text.contains('/') {
            return Err(invalid(format!(
                "rules[{index}] dst_addr {text:?} must be a single address, not a CIDR"
            )));
        }
        Some(parse_cidr(text).map_err(|err| {
            invalid(format!(
                "rules[{index}] dst_addr {text:?} is invalid: {err}"
            ))
        })?)
    } else {
        None
    };
    let family = match pb::Family::try_from(rule_match.family) {
        Ok(pb::Family::Ipv4) => Some(FAMILY_IPV4),
        Ok(pb::Family::Ipv6) => Some(FAMILY_IPV6),
        Ok(pb::Family::Any) => None,
        Err(_) => unreachable!("family was checked above"),
    };
    if let Some(expected) = family
        && (src.is_some_and(|value| value.family != expected)
            || dst.is_some_and(|value| value.family != expected))
    {
        return Err(invalid(format!(
            "rules[{index}] match.family {expected} conflicts with an address family"
        )));
    }
    if let (Some(src), Some(dst)) = (src, dst)
        && src.family != dst.family
    {
        return Err(invalid(format!(
            "rules[{index}] src_prefix and dst_addr have conflicting address families"
        )));
    }
    if rule_match.dst_ports.len() > MAX_RULE_PORTS {
        return Err(invalid(format!(
            "rules[{index}] match.dst_ports has {} ports, exceeding the limit of \
             {MAX_RULE_PORTS}",
            rule_match.dst_ports.len()
        )));
    }
    for port in &rule_match.dst_ports {
        if !(1..=65_535).contains(port) {
            return Err(invalid(format!(
                "rules[{index}] dst_ports contains {port} outside 1..=65535"
            )));
        }
    }
    if matches!(
        pb::L4Protocol::try_from(rule_match.protocol),
        Ok(pb::L4Protocol::Icmp | pb::L4Protocol::Icmpv6)
    ) && !rule_match.dst_ports.is_empty()
    {
        return Err(invalid(format!(
            "rules[{index}] ICMP protocols cannot be combined with dst_ports"
        )));
    }

    Ok(())
}

/// Converts a validated document into the two things the data path installs:
/// the config and the rule table that belongs to it (E6-a plan §3.3).
///
/// `config_generation` is owned by the apply orchestration
/// ([`crate::agent_loop::AgentLoop`]): it starts at 1 for the first apply, is
/// never 0 (0 marks the bootstrap configuration) and moves forward on every
/// apply, independent of how many rules the document carries. The rule table
/// and `ProbeConfig::config_generation` are therefore always written as a pair.
pub fn to_data_plane(
    document: &pb::ConfigDocument,
    config_generation: u32,
) -> (ProbeConfig, Vec<RuleEntry>) {
    (
        to_probe_config(document, config_generation),
        to_rule_entries(document),
    )
}

/// Converts a validated document into the data path's config.
fn to_probe_config(document: &pb::ConfigDocument, config_generation: u32) -> ProbeConfig {
    ProbeConfig {
        // The ABI version of `ProbeConfig`, not the config's own version: these
        // two numbers share a name and never carry the same value.
        version: CONFIG_VERSION,
        config_generation,
        window_ns: u64::from(document.window_ms) * 1_000_000,
        grace_ns: u64::from(document.grace_ms) * 1_000_000,
        // Ranges were checked above, so the narrowing cannot lose data.
        ipv4_prefix_len: document.src_prefix_v4 as u8,
        ipv6_prefix_len: document.src_prefix_v6 as u8,
        default_action: pb::DefaultAction::Pass as u8,
        frag_policy: document.frag_policy as u8,
        frag_ttl_ms: document
            .frag_ttl_ms
            .unwrap_or(probe_common::fragment::DEFAULT_FRAG_TTL_MS),
    }
}

/// Maps every `enabled` rule to its ABI entry, in ascending priority order.
///
/// Disabled rules are skipped but keep their document position: `rule_index`
/// is the document's 1-based field, so the surviving entries may have holes
/// (contract §6.2: a disabled rule still occupies its index). The sort is
/// stable, so equal priorities (rejected by validation) would still keep
/// document order instead of becoming input-order dependent.
fn to_rule_entries(document: &pb::ConfigDocument) -> Vec<RuleEntry> {
    let mut entries: Vec<RuleEntry> = document
        .rules
        .iter()
        .filter(|rule| rule.enabled)
        .map(rule_entry)
        .collect();
    entries.sort_by_key(|entry| entry.priority);
    entries
}

/// One rule, mirrored into the frozen E6 ABI (`probe-common`, 72 bytes).
fn rule_entry(rule: &pb::Rule) -> RuleEntry {
    let mut entry = RuleEntry {
        rule_index: rule.rule_index,
        priority: rule.priority,
        action: action_of(rule.action),
        // `state_mask` is reserved for later stateful policies and `pad` is
        // always 0; `RuleEntry::default()` is exactly that all-zero layout.
        ..RuleEntry::default()
    };

    let Some(rule_match) = rule.r#match.as_ref() else {
        // An absent `match` means "any" (contract §6.2): family/protocol 0 and
        // the address flags 0 is the ABI form of that.
        return entry;
    };
    entry.family = family_of(rule_match.family);
    entry.protocol = protocol_of(rule_match.protocol);

    if let Some(text) = rule_match.src_prefix.as_deref() {
        // Validation parsed this text already (§6.2), so the parse result is the
        // single source of the bytes, family and length.
        if let Ok(cidr) = parse_cidr(text) {
            entry.has_src_prefix = 1;
            entry.src_family = cidr.family;
            entry.src_prefix_len = cidr.prefix_len;
            entry.src_prefix = mask_prefix(&cidr);
        }
    }
    if let Some(cidr) = rule_match
        .dst_addr
        .as_deref()
        .and_then(|text| parse_cidr(text).ok())
    {
        // §6.2: a single address, matched exactly; the ABI stores the
        // address only, so its /32 or /128 length is implicit.
        entry.has_dst = 1;
        entry.dst_family = cidr.family;
        entry.dst_addr = cidr.addr;
    }

    // The count was bounded by `MAX_RULE_PORTS` in `check_match`, so the
    // narrowing and the `take` both cover every port.
    let count = rule_match.dst_ports.len().min(MAX_RULE_PORTS);
    entry.dst_port_count = count as u8;
    for (slot, port) in entry
        .dst_ports
        .iter_mut()
        .zip(rule_match.dst_ports.iter().take(count))
    {
        // The ABI stores destination ports in network byte order.
        *slot = (*port as u16).to_be();
    }

    entry
}

/// Masks the host bits off a parsed prefix.
///
/// `evaluate` compares with `src_prefix_len` anyway, but storing the canonical
/// (masked) form keeps the table readable and matches what the document claims.
fn mask_prefix(cidr: &Cidr) -> [u8; 16] {
    let mut addr = cidr.addr;
    let mut bits = cidr.prefix_len;
    for byte in &mut addr {
        if bits >= 8 {
            bits -= 8;
        } else if bits == 0 {
            *byte = 0;
        } else {
            *byte &= 0xff << (8 - bits);
            bits = 0;
        }
    }
    addr
}

/// `pb::Family` → the ABI's `FAMILY_*` values, written out explicitly.
///
/// The proto mirrors the ABI today, but the mapping is spelled out so a proto
/// renumbering can never silently change what the data path matches.
fn family_of(value: i32) -> u8 {
    match pb::Family::try_from(value) {
        Ok(pb::Family::Ipv4) => FAMILY_IPV4,
        Ok(pb::Family::Ipv6) => FAMILY_IPV6,
        // `ANY`, plus unknown values that validation already rejected.
        _ => 0,
    }
}

/// `pb::L4Protocol` → the IANA protocol number used by the ABI (contract §4.3).
fn protocol_of(value: i32) -> u8 {
    match pb::L4Protocol::try_from(value) {
        Ok(pb::L4Protocol::Icmp) => 1,
        Ok(pb::L4Protocol::Tcp) => 6,
        Ok(pb::L4Protocol::Udp) => 17,
        Ok(pb::L4Protocol::Icmpv6) => 58,
        // `ANY`, plus unknown values that validation already rejected.
        _ => 0,
    }
}

/// `pb::Action` → `ACTION_PASS` / `ACTION_BLOCK`.
fn action_of(value: i32) -> u8 {
    match pb::Action::try_from(value) {
        Ok(pb::Action::Block) => ACTION_BLOCK,
        // PASS is the fail-safe default; unknown values never reach here.
        _ => ACTION_PASS,
    }
}

fn invalid(detail: String) -> Rejection {
    Rejection::new(AckErrorCode::InvalidDocument, detail)
}

/// Lowercase hex, used only in the hash-mismatch detail.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use probe_common::{ACTION_BLOCK, FAMILY_IPV4, FAMILY_IPV6, MAX_RULE_PORTS};

    use super::*;
    use crate::test_util::{bytes_to_hex, hex_to_bytes};

    // Contract §6.4 vectors. Do not edit a single hex digit.
    const DOC_A: &str = "080110904e18d00f20182840";
    const DOC_A_SHA: &str = "971d3944b510ab8ea6cbc469ccae565c9ad0a60f27801e9cad052adbe4253c05";
    const DOC_B: &str = "080110904e18d00f201828403a3108011206722d38303830180a20012a1f080410061a0b31302e302e312e302f3234220831302e302e322e352a02903f3001";
    const DOC_B_SHA: &str = "c3e4eea7f545643b966956fbea32fbbc3fb44acc019999dd5ed9552940b3d30f";

    const SUPPORTED: &[u32] = &[1];

    fn base_document() -> pb::ConfigDocument {
        pb::ConfigDocument {
            schema_version: 1,
            window_ms: 10_000,
            grace_ms: 2_000,
            src_prefix_v4: 24,
            src_prefix_v6: 64,
            default_action: pb::DefaultAction::Pass as i32,
            rules: Vec::new(),
            frag_policy: 0,
            frag_ttl_ms: None,
        }
    }

    fn rule(index: u32) -> pb::Rule {
        pb::Rule {
            rule_index: index,
            rule_id: format!("r-{index}"),
            priority: index,
            enabled: true,
            r#match: Some(pb::RuleMatch {
                family: pb::Family::Ipv4 as i32,
                protocol: pb::L4Protocol::Tcp as i32,
                src_prefix: Some("10.0.1.0/24".to_owned()),
                dst_addr: Some("10.0.2.5".to_owned()),
                dst_ports: vec![8080],
            }),
            action: pb::Action::Block as i32,
        }
    }

    fn envelope(version: u64, schema_version: u32, document: Vec<u8>) -> pb::ConfigEnvelope {
        pb::ConfigEnvelope {
            version,
            schema_version,
            content_sha256: Sha256::digest(&document).to_vec(),
            document,
            published_at: None,
        }
    }

    fn envelope_for(document: &pb::ConfigDocument) -> pb::ConfigEnvelope {
        envelope(1, 1, document.encode_to_vec())
    }

    fn assert_invalid(document: &pb::ConfigDocument) -> Rejection {
        let rejection = validate(&envelope_for(document), 0, SUPPORTED)
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {document:?}"));
        assert_eq!(
            rejection.code,
            AckErrorCode::InvalidDocument,
            "unexpected code for {document:?}: {rejection}"
        );
        assert!(
            rejection.detail.chars().count() <= DETAIL_MAX_CHARS,
            "detail longer than 512 characters"
        );
        rejection
    }

    fn assert_accepted(document: &pb::ConfigDocument) -> ValidatedConfig {
        validate(&envelope_for(document), 0, SUPPORTED)
            .unwrap_or_else(|rejection| panic!("expected acceptance, got {rejection}"))
    }

    #[test]
    fn doc_a_matches_contract_hash_and_validates() {
        let bytes = hex_to_bytes(DOC_A);
        assert_eq!(bytes.len(), 12, "doc A is a 12-byte document");
        assert_eq!(bytes_to_hex(&Sha256::digest(&bytes)), DOC_A_SHA);

        let validated = validate(&envelope(1, 1, bytes), 0, SUPPORTED).expect("doc A is valid");
        assert_eq!(validated.rule_count, 0);
        assert!(validated.rules.is_empty());
        assert_eq!(validated.probe_config.version, CONFIG_VERSION);
        assert_eq!(
            validated.probe_config.window_ns,
            u64::from(validated.document.window_ms) * 1_000_000
        );
        assert_eq!(validated.probe_config.window_ns, 10_000_000_000);
        assert_eq!(validated.probe_config.grace_ns, 2_000_000_000);
        assert_eq!(validated.probe_config.ipv4_prefix_len, 24);
        assert_eq!(validated.probe_config.ipv6_prefix_len, 64);
        assert_eq!(validated.probe_config.default_action, 0);
        // The document carries no default_action field at all: proto3 omits 0.
        assert_eq!(
            validated.document.default_action,
            pb::DefaultAction::Pass as i32
        );
    }

    #[test]
    fn fragment_policy_defaults_and_validates() {
        let mut document = base_document();
        let defaulted = assert_accepted(&document);
        assert_eq!(defaulted.probe_config.frag_policy, 0);
        assert_eq!(defaulted.probe_config.frag_ttl_ms, 2_000);

        document.frag_policy = 1;
        document.frag_ttl_ms = Some(75);
        let configured = assert_accepted(&document);
        assert_eq!(configured.probe_config.frag_policy, 1);
        assert_eq!(configured.probe_config.frag_ttl_ms, 75);
        document.frag_ttl_ms = Some(u32::MAX);
        assert_eq!(
            assert_accepted(&document).probe_config.frag_ttl_ms,
            u32::MAX
        );

        document.frag_policy = 2;
        assert_invalid(&document);
        document.frag_policy = 0;
        document.frag_ttl_ms = Some(0);
        assert_invalid(&document);
    }

    #[test]
    fn rejects_fragment_varints_that_would_wrap() {
        for tag in [8, 9] {
            let mut bytes = base_document().encode_to_vec();
            prost::encoding::encode_key(tag, WireType::Varint, &mut bytes);
            prost::encoding::encode_varint(u64::from(u32::MAX) + 2, &mut bytes);
            let rejection = validate(&envelope(1, 1, bytes), 0, SUPPORTED).unwrap_err();
            assert_eq!(rejection.code, AckErrorCode::InvalidDocument);
        }
    }

    #[test]
    fn missing_default_action_field_means_pass() {
        let bytes = hex_to_bytes(DOC_A);
        let decoded = pb::ConfigDocument::decode(bytes.as_slice()).expect("decodes");
        assert_eq!(decoded.default_action, 0);
        assert_eq!(decoded.default_action, pb::DefaultAction::Pass as i32);
        // A 12-byte document cannot hold a field 6; this pins the "absent = PASS"
        // rule that the vector relies on.
        assert_eq!(bytes.len(), 12);
        assert!(validate(&envelope(1, 1, bytes), 0, SUPPORTED).is_ok());
    }

    #[test]
    fn doc_b_matches_contract_hash_and_maps_its_rule() {
        let bytes = hex_to_bytes(DOC_B);
        assert_eq!(bytes.len(), 63, "doc B is a 63-byte document");
        assert_eq!(bytes_to_hex(&Sha256::digest(&bytes)), DOC_B_SHA);

        let validated = validate(&envelope(1, 1, bytes), 0, SUPPORTED).expect("doc B is valid");
        assert_eq!(validated.rule_count, 1);
        assert_eq!(validated.document.rules[0].rule_id, "r-8080");
        assert_eq!(validated.document.rules[0].priority, 10);

        // The vector's only rule is IPv4/TCP, 10.0.1.0/24 → 10.0.2.5:8080,
        // BLOCK, priority 10, index 1; the ABI entry must carry exactly that.
        let entry = validated.rules[0];
        assert_eq!(entry.rule_index, 1);
        assert_eq!(entry.priority, 10);
        assert_eq!(entry.family, FAMILY_IPV4);
        assert_eq!(entry.protocol, 6, "TCP is IANA 6");
        assert_eq!(entry.action, ACTION_BLOCK);
        assert_eq!(entry.has_src_prefix, 1);
        assert_eq!(entry.src_family, FAMILY_IPV4);
        assert_eq!(entry.src_prefix_len, 24);
        assert_eq!(&entry.src_prefix[..4], &[10, 0, 1, 0]);
        assert!(entry.src_prefix[4..].iter().all(|byte| *byte == 0));
        assert_eq!(entry.has_dst, 1);
        assert_eq!(entry.dst_family, FAMILY_IPV4);
        assert_eq!(&entry.dst_addr[..4], &[10, 0, 2, 5]);
        assert_eq!(entry.dst_port_count, 1);
        assert_eq!(entry.dst_ports[0], 8080u16.to_be());
        assert!(entry.dst_ports[1..].iter().all(|port| *port == 0));
        // Reserved for later slices.
        assert_eq!(entry.state_mask, 0);
        assert_eq!(entry.pad, [0; 6]);

        assert_eq!(validated.probe_config.version, CONFIG_VERSION);
        assert_eq!(validated.probe_config.window_ns, 10_000_000_000);
        assert_eq!(validated.probe_config.default_action, 0);
        assert_eq!(validated.probe_config.ipv4_prefix_len, 24);
        assert_eq!(validated.probe_config.ipv6_prefix_len, 64);
    }

    #[test]
    fn stale_version_is_rejected_before_anything_else() {
        // Same (garbage) document: version wins over schema, hash and content.
        let env = envelope(3, 1, vec![0xff; 8]);
        let rejection = validate(&env, 3, SUPPORTED).expect_err("stale");
        assert_eq!(rejection.code, AckErrorCode::StaleVersion);

        let env = envelope(2, 1, vec![0xff; 8]);
        let rejection = validate(&env, 3, SUPPORTED).expect_err("stale");
        assert_eq!(rejection.code, AckErrorCode::StaleVersion);
    }

    #[test]
    fn unsupported_schema_is_rejected_before_the_hash() {
        let env = envelope(1, 2, vec![0xff; 8]);
        let rejection = validate(&env, 0, SUPPORTED).expect_err("schema");
        assert_eq!(rejection.code, AckErrorCode::SchemaUnsupported);
        assert_eq!(
            validate(&envelope(1, 1, hex_to_bytes(DOC_A)), 0, &[1, 2]).map(|_| ()),
            Ok(()),
            "a supported schema list may contain more than one version"
        );
    }

    #[test]
    fn hash_length_must_be_32_bytes() {
        let mut env = envelope_for(&base_document());
        env.content_sha256.truncate(31);
        assert_eq!(
            validate(&env, 0, SUPPORTED).expect_err("short hash").code,
            AckErrorCode::HashMismatch
        );

        let mut env = envelope_for(&base_document());
        env.content_sha256.push(0);
        assert_eq!(
            validate(&env, 0, SUPPORTED).expect_err("long hash").code,
            AckErrorCode::HashMismatch
        );
    }

    #[test]
    fn hash_mismatch_is_reported_before_range_errors() {
        // The document itself is bad (window_ms 999) *and* the digest is wrong;
        // the contract's order says the hash is checked first.
        let mut broken = base_document();
        broken.window_ms = 999;
        let env = pb::ConfigEnvelope {
            version: 1,
            schema_version: 1,
            content_sha256: hex_to_bytes(DOC_A_SHA),
            document: broken.encode_to_vec(),
            published_at: None,
        };
        assert_eq!(
            validate(&env, 0, SUPPORTED).expect_err("hash first").code,
            AckErrorCode::HashMismatch
        );

        // The same document with a correct digest reaches step 5.
        assert_invalid(&broken);
    }

    #[test]
    fn hash_covers_the_received_bytes_including_unknown_fields() {
        // Unknown field 15, varint 1: prost ignores it on decode, but the digest
        // must be taken over the raw bytes, so this config is accepted.
        let mut bytes = hex_to_bytes(DOC_A);
        bytes.extend_from_slice(&[0x78, 0x01]);
        let env = envelope(1, 1, bytes.clone());
        assert_eq!(
            bytes_to_hex(&Sha256::digest(&bytes)),
            bytes_to_hex(&env.content_sha256)
        );
        let validated = validate(&env, 0, SUPPORTED).expect("unknown fields are tolerated");
        assert_eq!(validated.rule_count, 0);
    }

    #[test]
    fn undecodable_document_is_invalid_document() {
        let env = envelope(1, 1, vec![0xff, 0xff, 0xff]);
        assert_eq!(
            validate(&env, 0, SUPPORTED).expect_err("bad protobuf").code,
            AckErrorCode::InvalidDocument
        );
    }

    #[test]
    fn document_schema_must_equal_envelope_schema() {
        let mut document = base_document();
        document.schema_version = 2;
        assert_invalid(&document);
    }

    #[test]
    fn window_ms_bounds() {
        for window_ms in [999, 60_001] {
            let mut document = base_document();
            document.window_ms = window_ms;
            assert_invalid(&document);
        }
        for window_ms in [1_000, 60_000] {
            let mut document = base_document();
            document.window_ms = window_ms;
            document.grace_ms = window_ms;
            let validated = assert_accepted(&document);
            assert_eq!(
                validated.probe_config.window_ns,
                u64::from(window_ms) * 1_000_000
            );
        }
    }

    #[test]
    fn grace_ms_must_not_exceed_window_ms() {
        let mut document = base_document();
        document.grace_ms = document.window_ms + 1;
        assert_invalid(&document);

        let mut document = base_document();
        document.grace_ms = document.window_ms;
        assert_eq!(
            assert_accepted(&document).probe_config.grace_ns,
            10_000_000_000
        );
    }

    #[test]
    fn prefix_lengths_must_stay_in_range() {
        let mut document = base_document();
        document.src_prefix_v4 = 33;
        assert_invalid(&document);

        let mut document = base_document();
        document.src_prefix_v6 = 129;
        assert_invalid(&document);

        let mut document = base_document();
        document.src_prefix_v4 = 32;
        document.src_prefix_v6 = 128;
        let validated = assert_accepted(&document);
        assert_eq!(validated.probe_config.ipv4_prefix_len, 32);
        assert_eq!(validated.probe_config.ipv6_prefix_len, 128);
    }

    #[test]
    fn at_most_twenty_rules() {
        let mut document = base_document();
        document.rules = (1..=MAX_RULES as u32).map(rule).collect();
        let validated = assert_accepted(&document);
        assert_eq!(validated.rule_count, MAX_RULES);
        assert_eq!(validated.rules.len(), MAX_RULES);

        let mut document = base_document();
        document.rules = (1..=MAX_RULES as u32 + 1).map(rule).collect();
        let rejection = assert_invalid(&document);
        assert!(rejection.detail.contains("exceed"), "{rejection}");
    }

    #[test]
    fn rule_index_must_be_the_one_based_position() {
        let mut document = base_document();
        document.rules = vec![rule(1), rule(3)];
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(0)];
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(1), rule(2)];
        assert_eq!(assert_accepted(&document).rule_count, 2);
    }

    #[test]
    fn priority_must_be_in_range_and_unique() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].priority = 0;
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].priority = 1_001;
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(1), rule(2)];
        document.rules[1].priority = document.rules[0].priority;
        assert_invalid(&document);
    }

    #[test]
    fn rule_id_syntax_and_uniqueness() {
        for rule_id in ["R-8080", "-8080", "r 8080", "r/8080", ""] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            document.rules[0].rule_id = rule_id.to_owned();
            assert_invalid(&document);
        }

        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].rule_id = "r".repeat(33);
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(1), rule(2)];
        document.rules[1].rule_id = document.rules[0].rule_id.clone();
        assert_invalid(&document);

        // 32 characters is the inclusive limit, and dots/underscores/dashes are
        // all allowed after the first character.
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].rule_id = format!("a.{}", "b-".repeat(15));
        assert_eq!(assert_accepted(&document).rule_count, 1);
    }

    #[test]
    fn long_rule_id_is_truncated_to_the_detail_limit() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].rule_id = "x".repeat(4_000);
        let rejection = assert_invalid(&document);
        assert_eq!(rejection.detail.chars().count(), DETAIL_MAX_CHARS);
    }

    #[test]
    fn unknown_enum_values_are_rejected() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match.as_mut().expect("match").family = 5;
        assert_invalid(&document);

        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match.as_mut().expect("match").protocol = 7;
        assert_invalid(&document);

        // Any/Icmpv6 are known values and must be accepted.
        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.family = pb::Family::Any as i32;
        rule_match.protocol = pb::L4Protocol::Icmpv6 as i32;
        rule_match.dst_ports.clear();
        assert_eq!(assert_accepted(&document).rule_count, 1);
    }

    #[test]
    fn dst_ports_must_stay_in_range() {
        for port in [0, 65_536] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            document.rules[0].r#match.as_mut().expect("match").dst_ports = vec![port];
            assert_invalid(&document);
        }

        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match.as_mut().expect("match").dst_ports = vec![1, 65_535];
        assert_eq!(assert_accepted(&document).rule_count, 1);
    }

    #[test]
    fn bad_addresses_are_rejected() {
        for (src_prefix, dst_addr) in [
            (Some("10.0.1.0/33"), Some("10.0.2.5")),
            (Some("10.0.1.0/24"), Some("not-an-ip")),
            (Some("fe80::1%eth0"), None),
            (None, Some("[fd00:99::1")),
        ] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            let rule_match = document.rules[0].r#match.as_mut().expect("match");
            rule_match.src_prefix = src_prefix.map(str::to_owned);
            rule_match.dst_addr = dst_addr.map(str::to_owned);
            assert_invalid(&document);
        }

        // IPv6 text and bracket form are both fine.
        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.family = FAMILY_IPV6 as i32;
        rule_match.src_prefix = Some("fd00:99::/64".to_owned());
        rule_match.dst_addr = Some("[fd00:99::1]".to_owned());
        assert_eq!(assert_accepted(&document).rule_count, 1);
    }

    #[test]
    fn absent_match_means_any() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match = None;
        let validated = assert_accepted(&document);
        assert_eq!(validated.rule_count, 1);
        // "Any" is the all-zero predicate; nothing was inferred from the text.
        let entry = validated.rules[0];
        assert_eq!(entry.family, 0);
        assert_eq!(entry.protocol, 0);
        assert_eq!(entry.has_src_prefix, 0);
        assert_eq!(entry.has_dst, 0);
    }

    #[test]
    fn drop_default_action_is_a_hard_reject() {
        let mut document = base_document();
        document.default_action = pb::DefaultAction::Drop as i32;
        let rejection =
            validate(&envelope_for(&document), 0, SUPPORTED).expect_err("DROP is not supported");
        assert_eq!(rejection.code, AckErrorCode::UnsupportedDefaultAction);
        assert_ne!(rejection.code, AckErrorCode::InvalidDocument);
        assert!(rejection.detail.contains("default_action"));
    }

    #[test]
    fn rules_are_accepted_and_mapped_to_the_abi() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        let validated = assert_accepted(&document);
        assert_eq!(validated.rule_count, 1);
        assert_eq!(validated.rules.len(), 1, "the rule reaches the data path");
        assert_eq!(validated.rules[0].rule_index, 1);
        assert_eq!(validated.probe_config.version, CONFIG_VERSION);
        // The document is returned intact: mapping is not a rewrite of what the
        // control plane published.
        assert_eq!(validated.document.rules.len(), 1);

        document.rules.clear();
        assert!(assert_accepted(&document).rules.is_empty());
    }

    #[test]
    fn rule_entries_are_sorted_by_priority_and_keep_document_indexes() {
        let mut document = base_document();
        // Priorities 30/10/20/40 in document order, with index 2 disabled, so
        // the ABI order is 3, 1, 4 — index 2 is a hole, not a shift.
        let mut first = rule(1);
        first.priority = 30;
        let mut second = rule(2);
        second.priority = 10;
        second.enabled = false;
        let mut third = rule(3);
        third.priority = 20;
        let mut fourth = rule(4);
        fourth.priority = 40;
        document.rules = vec![first, second, third, fourth];

        let validated = assert_accepted(&document);
        assert_eq!(validated.rule_count, 4, "disabled rules still count");
        let indexes: Vec<u32> = validated
            .rules
            .iter()
            .map(|entry| entry.rule_index)
            .collect();
        assert_eq!(indexes, vec![3, 1, 4], "priority order, document indexes");
        let priorities: Vec<u32> = validated.rules.iter().map(|entry| entry.priority).collect();
        assert_eq!(priorities, vec![20, 30, 40]);
    }

    #[test]
    fn family_protocol_and_action_are_mapped_explicitly() {
        // Expected values come from the ABI constants, not from the proto
        // numbering, so a proto renumbering cannot slip through unnoticed.
        for (family, expected) in [
            (pb::Family::Any, 0u8),
            (pb::Family::Ipv4, FAMILY_IPV4),
            (pb::Family::Ipv6, FAMILY_IPV6),
        ] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            let rule_match = document.rules[0].r#match.as_mut().expect("match");
            rule_match.family = family as i32;
            if family == pb::Family::Ipv6 {
                rule_match.src_prefix = Some("fd00:99::/64".to_owned());
                rule_match.dst_addr = Some("fd00:99::1".to_owned());
            }
            assert_eq!(assert_accepted(&document).rules[0].family, expected);
        }
        for (protocol, expected) in [
            (pb::L4Protocol::Any, 0u8),
            (pb::L4Protocol::Icmp, 1),
            (pb::L4Protocol::Tcp, 6),
            (pb::L4Protocol::Udp, 17),
            (pb::L4Protocol::Icmpv6, 58),
        ] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            let rule_match = document.rules[0].r#match.as_mut().expect("match");
            rule_match.protocol = protocol as i32;
            if matches!(protocol, pb::L4Protocol::Icmp | pb::L4Protocol::Icmpv6) {
                rule_match.dst_ports.clear();
            }
            assert_eq!(assert_accepted(&document).rules[0].protocol, expected);
        }
        for (action, expected) in [
            (pb::Action::Pass, ACTION_PASS),
            (pb::Action::Block, ACTION_BLOCK),
        ] {
            let mut document = base_document();
            document.rules = vec![rule(1)];
            document.rules[0].action = action as i32;
            assert_eq!(assert_accepted(&document).rules[0].action, expected);
        }

        // An unknown action value is rejected, never mapped to something else.
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].action = 7;
        let rejection = assert_invalid(&document);
        assert!(rejection.detail.contains("rules[0]"), "{rejection}");
    }

    #[test]
    fn dst_ports_are_mapped_network_order_and_limited_to_eight() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match.as_mut().expect("match").dst_ports =
            (1..=MAX_RULE_PORTS as u32).collect();
        let entry = assert_accepted(&document).rules[0];
        assert_eq!(entry.dst_port_count, MAX_RULE_PORTS as u8);
        assert_eq!(entry.dst_ports[0], 1u16.to_be());
        assert_eq!(entry.dst_ports[7], 8u16.to_be());

        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0].r#match.as_mut().expect("match").dst_ports =
            (1..=MAX_RULE_PORTS as u32 + 1).collect();
        let rejection = assert_invalid(&document);
        assert!(
            rejection.detail.contains("rules[0]") && rejection.detail.contains("dst_ports"),
            "{rejection}"
        );
    }

    #[test]
    fn dst_addr_is_a_single_literal_and_address_families_must_agree() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.dst_addr = Some("10.0.2.0/24".to_owned());
        let rejection = assert_invalid(&document);
        assert!(rejection.detail.contains("single address"), "{rejection}");

        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.family = pb::Family::Ipv4 as i32;
        rule_match.dst_addr = Some("fd00:99::1".to_owned());
        let rejection = assert_invalid(&document);
        assert!(rejection.detail.contains("address family"), "{rejection}");

        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.src_prefix = Some("10.0.1.0/24".to_owned());
        rule_match.dst_addr = Some("fd00:99::1".to_owned());
        rule_match.family = pb::Family::Any as i32;
        let rejection = assert_invalid(&document);
        assert!(
            rejection.detail.contains("conflicting address families"),
            "{rejection}"
        );
    }

    #[test]
    fn icmp_rules_cannot_carry_destination_ports() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.protocol = pb::L4Protocol::Icmp as i32;
        rule_match.dst_ports = vec![53];
        let rejection = assert_invalid(&document);
        assert!(rejection.detail.contains("ICMP") && rejection.detail.contains("dst_ports"));
    }

    #[test]
    fn host_bits_are_masked_in_the_source_prefix() {
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0]
            .r#match
            .as_mut()
            .expect("match")
            .src_prefix = Some("10.0.1.7/24".to_owned());
        let entry = assert_accepted(&document).rules[0];
        assert_eq!(entry.src_prefix_len, 24);
        assert_eq!(&entry.src_prefix[..4], &[10, 0, 1, 0]);

        // IPv6 /64: only the first eight bytes survive the mask.
        let mut document = base_document();
        document.rules = vec![rule(1)];
        document.rules[0]
            .r#match
            .as_mut()
            .expect("match")
            .src_prefix = Some("fd00:99::beef/64".to_owned());
        let rule_match = document.rules[0].r#match.as_mut().expect("match");
        rule_match.family = pb::Family::Ipv6 as i32;
        rule_match.dst_addr = Some("fd00:99::1".to_owned());
        let entry = assert_accepted(&document).rules[0];
        assert_eq!(entry.src_family, FAMILY_IPV6);
        assert_eq!(entry.src_prefix_len, 64);
        assert_eq!(
            &entry.src_prefix[..8],
            &[0xfd, 0x00, 0x00, 0x99, 0, 0, 0, 0]
        );
        assert!(entry.src_prefix[8..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn to_data_plane_stamps_the_generation_it_is_given() {
        let document = base_document();
        for generation in [1u32, 2, 7, 1_000] {
            let (config, rules) = to_data_plane(&document, generation);
            assert_eq!(config.config_generation, generation);
            assert_eq!(
                config.version, CONFIG_VERSION,
                "the ABI version never follows the generation"
            );
            assert!(rules.is_empty());
        }
        // 0 is the bootstrap value; an apply never assigns it.
        assert_eq!(to_data_plane(&document, 0).0.config_generation, 0);
    }

    #[test]
    fn probe_config_version_is_the_abi_version_not_the_envelope_version() {
        let env = envelope(7, 1, hex_to_bytes(DOC_A));
        let validated = validate(&env, 0, SUPPORTED).expect("version 7 is accepted");
        assert_eq!(validated.probe_config.version, CONFIG_VERSION);
        assert_ne!(validated.probe_config.version, 7_u32);
        assert_ne!(CONFIG_VERSION, 7_u32);
    }

    #[test]
    fn rejects_are_serialisable_as_ack_fields() {
        // The code is meant to go straight into `AckConfigRequest.error_code`,
        // and the detail into `error_detail`, so both must round-trip.
        let rejection = assert_invalid(&document_with_window(0));
        assert_eq!(
            AckErrorCode::from_wire(rejection.code.as_str()),
            Some(rejection.code)
        );
        assert!(!rejection.to_string().is_empty());
    }

    fn document_with_window(window_ms: u32) -> pb::ConfigDocument {
        let mut document = base_document();
        document.window_ms = window_ms;
        document
    }
}
