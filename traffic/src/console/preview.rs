use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    net::SocketAddr,
};

use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{
    model::{
        Draft, Limits, Preview, ProfileForecast, ProfileSource, ProfileSourceError, RunSnapshot,
        ScenarioDescriptor,
    },
    packet::{self, MAX_PROFILES},
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Environment {
    pub id: String,
    pub revision: u64,
    pub source_ip: std::net::IpAddr,
    pub destination_ip: std::net::IpAddr,
}

impl Environment {
    pub fn local() -> Self {
        Self {
            id: "loopback".into(),
            revision: 1,
            source_ip: "127.0.0.1".parse().expect("static IPv4 address"),
            destination_ip: "127.0.0.2".parse().expect("static IPv4 address"),
        }
    }
}

#[derive(Clone)]
struct ScenarioSource {
    toml: String,
    origin: String,
}

impl ScenarioSource {
    fn descriptor(&self, id: &str) -> ScenarioDescriptor {
        #[derive(serde::Deserialize)]
        struct Defaults {
            rate_pps: u64,
            profile: Vec<serde::de::IgnoredAny>,
        }

        let defaults = toml::from_str::<Defaults>(&self.toml).ok();
        ScenarioDescriptor {
            scenario_id: id.to_owned(),
            source: self.origin.clone(),
            size_bytes: self.toml.len() as u64,
            profile_count: defaults.as_ref().map(|value| value.profile.len()),
            target_pps: defaults.map(|value| value.rate_pps),
        }
    }
}

#[derive(Clone)]
pub struct Catalog {
    scenarios: BTreeMap<String, ScenarioSource>,
    registered_root: Option<std::path::PathBuf>,
    environments: BTreeMap<String, Environment>,
}

impl Catalog {
    pub fn new() -> Self {
        let mut catalog = Self {
            scenarios: BTreeMap::new(),
            registered_root: None,
            environments: BTreeMap::new(),
        };
        catalog.register_builtin("local", include_str!("../../examples/local.toml"));
        catalog.register_builtin("offline", include_str!("../../examples/offline.toml"));
        catalog.register_environment(Environment::local());
        catalog
    }

    pub fn register_builtin(&mut self, id: &str, toml: &str) {
        self.scenarios.insert(
            id.to_owned(),
            ScenarioSource {
                toml: toml.to_owned(),
                origin: "built-in".into(),
            },
        );
    }

    pub fn register_environment(&mut self, environment: Environment) {
        self.environments
            .insert(environment.id.clone(), environment);
    }

    pub fn with_registered_root(mut self, root: std::path::PathBuf) -> Self {
        self.registered_root = Some(root);
        self
    }

    pub fn scenarios(&self, max_bytes: u64) -> io::Result<Vec<ScenarioDescriptor>> {
        let mut scenarios = BTreeMap::new();
        for (id, source) in &self.scenarios {
            scenarios.insert(id.clone(), source.descriptor(id));
        }
        if let Some(root) = &self.registered_root {
            let root = fs::canonicalize(root)?;
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let path = entry.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("toml") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !valid_id(id) || scenarios.contains_key(id) {
                    continue;
                }
                let Ok(source) = self.scenario_source(id, max_bytes) else {
                    continue;
                };
                scenarios.insert(id.to_owned(), source.descriptor(id));
            }
        }
        Ok(scenarios.into_values().collect())
    }

    pub fn environments(&self) -> Vec<Environment> {
        self.environments.values().cloned().collect()
    }

    fn scenario_source(&self, id: &str, max_bytes: u64) -> io::Result<ScenarioSource> {
        if let Some(source) = self.scenarios.get(id) {
            if source.toml.len() as u64 > max_bytes {
                return Err(invalid("scenario exceeds configured size limit"));
            }
            return Ok(source.clone());
        }
        if !valid_id(id) {
            return Err(invalid("unknown scenario id"));
        }
        let root = self
            .registered_root
            .as_ref()
            .ok_or_else(|| invalid("unknown scenario id"))?;
        let root = fs::canonicalize(root)?;
        let candidate = fs::canonicalize(root.join(format!("{id}.toml")))?;
        if !candidate.starts_with(&root) {
            return Err(invalid("registered scenario path escapes its directory"));
        }
        let metadata = fs::metadata(&candidate)?;
        if !metadata.is_file() || metadata.len() > max_bytes {
            return Err(invalid("registered scenario exceeds configured size limit"));
        }
        let mut bytes = Vec::new();
        fs::File::open(&candidate)?
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_bytes {
            return Err(invalid("registered scenario exceeds configured size limit"));
        }
        Ok(ScenarioSource {
            toml: String::from_utf8(bytes)
                .map_err(|_| invalid("registered scenario is not valid UTF-8"))?,
            origin: "registered".into(),
        })
    }
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new()
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[derive(Clone)]
struct CachedPreview {
    draft: Draft,
    preview: Preview,
    scenario_toml: String,
}

pub struct PreviewService {
    catalog: Catalog,
    limits: Limits,
    limits_revision: u64,
    next_id: u64,
    cache: BTreeMap<String, CachedPreview>,
}

impl PreviewService {
    pub fn new(catalog: Catalog, limits: Limits, limits_revision: u64) -> Self {
        Self {
            catalog,
            limits,
            limits_revision,
            next_id: 1,
            cache: BTreeMap::new(),
        }
    }

    pub fn preview(&mut self, draft: Draft, now_ms: u64) -> io::Result<Preview> {
        self.evict_expired(now_ms);
        let sequence = self.allocate_id()?;
        let preview_id = format!("preview-{sequence:016x}");
        let (preview, scenario_toml) = self.calculate(&draft, preview_id, now_ms)?;
        if draft.offline_sample() {
            return Err(invalid("Use offline validation for an offline sample."));
        }
        let max_previews = self.limits.max_previews.max(1);
        while self.cache.len() >= max_previews {
            if let Some(oldest) = self.cache.keys().next().cloned() {
                self.cache.remove(&oldest);
            } else {
                break;
            }
        }
        self.cache.insert(
            preview.preview_id.clone(),
            CachedPreview {
                draft,
                preview: preview.clone(),
                scenario_toml,
            },
        );
        Ok(preview)
    }

    pub fn consume(
        &mut self,
        preview_id: &str,
        now_ms: u64,
        limits_revision: u64,
        idempotency_key: String,
    ) -> io::Result<RunSnapshot> {
        let cached = self
            .cache
            .get(preview_id)
            .cloned()
            .ok_or_else(|| invalid("preview is missing or expired"))?;
        if now_ms >= cached.preview.expires_at_ms {
            self.cache.remove(preview_id);
            return Err(invalid("preview is missing or expired"));
        }
        if limits_revision != self.limits_revision
            || limits_revision != cached.preview.limits_revision
        {
            self.cache.remove(preview_id);
            return Err(invalid("preview policy revision is stale"));
        }
        let (current, scenario_toml) = self.calculate(
            &cached.draft,
            cached.preview.preview_id.clone(),
            cached.preview.created_at_ms,
        )?;
        if current.config_digest != cached.preview.config_digest
            || scenario_toml != cached.scenario_toml
        {
            self.cache.remove(preview_id);
            return Err(invalid("preview inputs have changed"));
        }
        let run_sequence = self.allocate_id()?;
        let snapshot = RunSnapshot {
            version: 1,
            run_id: format!("run-{now_ms:013}-{run_sequence:016x}"),
            preview: cached.preview,
            scenario_toml,
            idempotency_key,
            offline_results: Vec::new(),
        };
        self.cache.remove(preview_id);
        Ok(snapshot)
    }

    pub fn validate_draft(&self, draft: &Draft) -> io::Result<()> {
        self.normalized_draft(draft).map(|_| ())
    }

    pub(crate) fn preset_digest(&self, draft: &Draft) -> io::Result<String> {
        self.calculate(draft, String::new(), 0)
            .map(|(preview, _)| preview.config_digest)
    }

    pub(crate) fn offline_snapshot(
        &mut self,
        draft: &Draft,
        now_ms: u64,
        request_id: String,
    ) -> io::Result<RunSnapshot> {
        let (preview, scenario_toml) = self.calculate(draft, String::new(), now_ms)?;
        if !draft.offline_sample() {
            return Err(
                ProfileSourceError("offline_validation_requires_custom_offline_sample").into(),
            );
        }
        let sequence = self.allocate_id()?;
        Ok(RunSnapshot {
            version: 1,
            run_id: format!("run-{now_ms:013}-{sequence:016x}"),
            preview,
            scenario_toml,
            idempotency_key: request_id,
            offline_results: draft
                .packet_profiles
                .iter()
                .enumerate()
                .map(|(index, profile)| profile.message.validate_sample(index))
                .collect(),
        })
    }

    pub(crate) fn catalog_json(&self) -> io::Result<serde_json::Value> {
        Ok(serde_json::json!({
            "scenarios": self.catalog.scenarios(self.limits.max_scenario_bytes)?,
            "environments": self.catalog.environments(),
            "limits": self.limits,
            "max_packet_profiles": MAX_PROFILES,
        }))
    }

    fn normalized_draft(
        &self,
        draft: &Draft,
    ) -> io::Result<(ScenarioSource, crate::scenario::Scenario, u64)> {
        draft.validate_profile_source()?;
        if !valid_id(&draft.scenario_id) {
            return Err(invalid("invalid scenario id"));
        }
        if draft.active_secs == 0 || draft.active_secs > self.limits.max_active_secs {
            return Err(invalid("active_secs exceeds configured limit"));
        }
        if draft.wall_secs < draft.active_secs || draft.wall_secs > self.limits.max_wall_secs {
            return Err(invalid("wall_secs is outside configured limits"));
        }
        if draft.max_attempts == 0 || draft.max_attempts > self.limits.max_attempts {
            return Err(invalid("max_attempts exceeds configured limit"));
        }
        if draft.weights.values().any(|weight| *weight == 0) {
            return Err(invalid("profile weights must be positive"));
        }
        let source = self
            .catalog
            .scenario_source(&draft.scenario_id, self.limits.max_scenario_bytes)?;
        if source.toml.len() as u64 > self.limits.max_scenario_bytes {
            return Err(invalid("scenario exceeds configured size limit"));
        }
        let mut scenario =
            crate::scenario::load(&source.toml, crate::scenario::Prefix(24, 64), true)?;
        scenario.threads = 1;
        if let Some(seed) = draft.seed {
            scenario.seed = seed;
        }
        let rate = draft.target_pps.unwrap_or(scenario.rate);
        if rate == 0 || rate > self.limits.max_pps {
            return Err(invalid("target_pps exceeds configured limit"));
        }
        scenario.rate = rate;
        match draft.profile_source {
            ProfileSource::Scenario => apply_weights(&mut scenario, &draft.weights)?,
            ProfileSource::Custom => {
                let offline = draft.offline_sample();
                packet::check(&draft.packet_profiles, offline)?;
                if offline {
                    return Ok((source, scenario, 0));
                }
                packet::apply(&mut scenario, &draft.packet_profiles)?;
            }
        }
        if let Some(id) = &draft.environment_id {
            let environment = self
                .catalog
                .environments
                .get(id)
                .ok_or_else(|| invalid("unknown environment id"))?;
            validate_live_scenario(&scenario, environment)?;
        }
        let planned = rate
            .checked_mul(draft.active_secs)
            .ok_or_else(|| invalid("planned packet count overflow"))?
            .min(draft.max_attempts);
        if planned == 0 {
            return Err(invalid("planned packet count is zero"));
        }
        Ok((source, scenario, planned))
    }

    fn calculate(
        &self,
        draft: &Draft,
        preview_id: String,
        now_ms: u64,
    ) -> io::Result<(Preview, String)> {
        let (source, scenario, planned) = self.normalized_draft(draft)?;
        let scenario_digest = digest(source.toml.as_bytes());
        let environment = draft
            .environment_id
            .as_ref()
            .filter(|_| planned != 0)
            .and_then(|id| self.catalog.environments.get(id));
        let environment_revision = environment.map(|environment| environment.revision);
        let live_eligible = environment.is_some();
        let profiles = if planned == 0 {
            draft
                .packet_profiles
                .iter()
                .enumerate()
                .map(|(index, packet)| ProfileForecast {
                    name: packet::profile_name(index),
                    weight: packet.share,
                    planned: 0,
                    share: f64::from(packet.share) / 100.0,
                    packet: Some(packet.clone()),
                })
                .collect()
        } else {
            let mut profiles = forecast(&scenario, planned);
            for (profile, packet) in profiles.iter_mut().zip(&draft.packet_profiles) {
                profile.share = f64::from(packet.share) / 100.0;
                profile.packet = Some(packet.clone());
            }
            profiles
        };
        let fingerprint = Fingerprint {
            scenario_id: &draft.scenario_id,
            source: &source.origin,
            scenario_digest: &scenario_digest,
            environment_id: draft.environment_id.as_deref(),
            environment_revision,
            limits_revision: self.limits_revision,
            draft,
            limits: &self.limits,
            planned,
        };
        let fingerprint = serde_json::to_vec(&fingerprint)?;
        let config_digest = digest(&fingerprint);
        let expires_at_ms = now_ms
            .checked_add(self.limits.preview_ttl_ms)
            .ok_or_else(|| invalid("preview expiry overflow"))?;
        Ok((
            Preview {
                preview_id,
                created_at_ms: now_ms,
                expires_at_ms,
                config_digest,
                scenario_digest,
                source: source.origin,
                scenario_id: draft.scenario_id.clone(),
                environment_id: draft.environment_id.clone().filter(|_| planned != 0),
                environment_revision,
                seed: scenario.seed,
                limits_revision: self.limits_revision,
                planned,
                target_pps: scenario.rate,
                active_secs: draft.active_secs,
                wall_secs: draft.wall_secs,
                max_attempts: draft.max_attempts,
                live_eligible,
                profiles,
            },
            source.toml,
        ))
    }

    fn evict_expired(&mut self, now_ms: u64) {
        self.cache
            .retain(|_, cached| now_ms < cached.preview.expires_at_ms);
    }

    fn allocate_id(&mut self) -> io::Result<u64> {
        let id = self.next_id;
        self.next_id = id
            .checked_add(1)
            .ok_or_else(|| invalid("console identifier space exhausted"))?;
        Ok(id)
    }
}

#[derive(Serialize)]
struct Fingerprint<'a> {
    scenario_id: &'a str,
    source: &'a str,
    scenario_digest: &'a str,
    environment_id: Option<&'a str>,
    environment_revision: Option<u64>,
    limits_revision: u64,
    draft: &'a Draft,
    limits: &'a Limits,
    planned: u64,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn digest(bytes: &[u8]) -> String {
    let value = Sha256::digest(bytes);
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn apply_weights(
    scenario: &mut crate::scenario::Scenario,
    weights: &BTreeMap<String, u32>,
) -> io::Result<()> {
    for name in weights.keys() {
        if !scenario
            .profiles
            .iter()
            .any(|profile| profile.name == *name)
        {
            return Err(invalid("weight supplied for unknown profile"));
        }
    }
    for profile in &mut scenario.profiles {
        if let Some(weight) = weights.get(&profile.name) {
            if *weight == 0 {
                return Err(invalid("profile weights must be positive"));
            }
            profile.weight = *weight;
        }
    }
    if scenario
        .profiles
        .iter()
        .try_fold(0u32, |sum, profile| sum.checked_add(profile.weight))
        .is_none_or(|sum| sum == 0)
    {
        return Err(invalid("profile weight sum is invalid"));
    }
    Ok(())
}

fn validate_live_scenario(
    scenario: &crate::scenario::Scenario,
    environment: &Environment,
) -> io::Result<()> {
    if !environment.source_ip.is_loopback() || !environment.destination_ip.is_loopback() {
        return Err(invalid("environment endpoints must be loopback addresses"));
    }
    let mut sources = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    for profile in &scenario.profiles {
        let flow = profile
            .udp()
            .map_err(|_| invalid("profile is not managed UDP"))?;
        if flow.ip.src.0 != environment.source_ip
            || flow.ip.src.1 != environment.source_ip
            || flow.ip.dst.0 != environment.destination_ip
            || flow.ip.dst.1 != environment.destination_ip
        {
            return Err(invalid(
                "profile address is outside the registered environment",
            ));
        }
        for port in flow.ports.sport.0..=flow.ports.sport.1 {
            sources.insert(SocketAddr::new(environment.source_ip, port));
            if sources.len() > 256 {
                return Err(invalid("UDP sender socket pool exceeds 256"));
            }
        }
        for port in flow.ports.dport.0..=flow.ports.dport.1 {
            destinations.insert(SocketAddr::new(environment.destination_ip, port));
            if destinations.len() > 256 {
                return Err(invalid("UDP receiver socket pool exceeds 256"));
            }
        }
    }
    if !sources.is_disjoint(&destinations) {
        return Err(invalid("sender and receiver socket ranges overlap"));
    }
    Ok(())
}

fn forecast(scenario: &crate::scenario::Scenario, planned: u64) -> Vec<ProfileForecast> {
    let mut sequence = crate::plan::Sequence::new(scenario);
    for _ in 0..planned {
        sequence.packet();
    }
    scenario
        .profiles
        .iter()
        .zip(sequence.counts)
        .map(|(profile, count)| ProfileForecast {
            name: profile.name.clone(),
            weight: profile.weight,
            planned: count,
            share: count as f64 / planned as f64,
            packet: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> PreviewService {
        PreviewService::new(Catalog::new(), Limits::default(), 1)
    }

    fn draft() -> Draft {
        Draft {
            scenario_id: "local".into(),
            profile_source: ProfileSource::Scenario,
            environment_id: Some("loopback".into()),
            seed: Some(42),
            weights: BTreeMap::new(),
            packet_profiles: Vec::new(),
            target_pps: Some(1_000),
            active_secs: 1,
            wall_secs: 10,
            max_attempts: 1_000,
        }
    }

    #[test]
    fn preview_is_reproducible_and_consumption_snapshots_are_immutable() {
        let mut service = service();
        let first = service.preview(draft(), 10).unwrap();
        let second = service.preview(draft(), 10).unwrap();
        assert_eq!(first.config_digest, second.config_digest);
        assert_eq!(first.planned, 1_000);
        assert_eq!(first.profiles, second.profiles);
        let run = service
            .consume(&first.preview_id, 11, 1, "launch-1".into())
            .unwrap();
        assert_eq!(run.preview.config_digest, first.config_digest);
        assert_eq!(run.idempotency_key, "launch-1");
        let third = service.preview(draft(), 10).unwrap();
        let other_run = service
            .consume(&third.preview_id, 11, 1, "launch-2".into())
            .unwrap();
        assert_ne!(run.run_id, other_run.run_id);
    }

    #[test]
    fn preview_digest_covers_all_configuration_and_revision_inputs() {
        let mut service = service();
        let original = draft();
        let baseline = service.preview(original.clone(), 10).unwrap();
        let mut variants = Vec::new();
        let mut changed = original.clone();
        changed.seed = Some(43);
        variants.push(changed);
        let mut changed = original.clone();
        changed.weights.insert("dns".into(), 4);
        variants.push(changed);
        let mut changed = original.clone();
        changed.target_pps = Some(999);
        variants.push(changed);
        let mut changed = original.clone();
        changed.max_attempts = 999;
        variants.push(changed);
        let mut changed = original.clone();
        changed.active_secs = 2;
        variants.push(changed);
        let mut changed = original.clone();
        changed.wall_secs = 11;
        variants.push(changed);
        for changed in variants {
            assert_ne!(
                baseline.config_digest,
                service.preview(changed, 10).unwrap().config_digest
            );
        }
        let mut env = Environment::local();
        env.revision += 1;
        service.catalog.register_environment(env);
        assert_ne!(
            baseline.config_digest,
            service.preview(original, 10).unwrap().config_digest
        );
    }

    #[test]
    fn preview_digest_tracks_policy_revision_and_scenario_content() {
        let mut service = service();
        let baseline = service.preview(draft(), 10).unwrap();
        assert_eq!(baseline.source, "built-in");
        let result = service.consume(&baseline.preview_id, 11, 2, "launch-stale".into());
        assert!(result.is_err());

        let current = service.preview(draft(), 12).unwrap();
        let edited =
            include_str!("../../examples/local.toml").replace("rate_pps = 1000", "rate_pps = 999");
        service.catalog.register_builtin("local", &edited);
        assert!(
            service
                .consume(&current.preview_id, 13, 1, "launch-edited".into())
                .is_err()
        );
    }

    #[test]
    fn preview_expires_and_refuses_stale_policy_revision() {
        let mut service = service();
        let preview = service.preview(draft(), 0).unwrap();
        assert!(
            service
                .consume(
                    &preview.preview_id,
                    preview.expires_at_ms,
                    1,
                    "launch".into()
                )
                .is_err()
        );
        let preview = service.preview(draft(), 0).unwrap();
        assert!(
            service
                .consume(&preview.preview_id, 1, 2, "launch".into())
                .is_err()
        );
    }

    #[test]
    fn live_preview_rejects_invalid_profiles_and_unregistered_scenarios() {
        let mut service = service();
        let mut request = draft();
        request.scenario_id = "missing".into();
        assert!(service.preview(request, 10).is_err());

        let mut request = draft();
        request.weights.insert("unknown".into(), 1);
        assert!(service.preview(request, 10).is_err());
        let mut request = draft();
        request.weights.insert("dns".into(), 0);
        assert!(service.preview(request, 10).is_err());
    }

    #[test]
    fn live_preview_rejects_bad_ports_duplicate_names_and_unregistered_addresses() {
        let mut service = service();
        let invalid_port = include_str!("../../examples/local.toml").replace("5300", "65536");
        service.catalog.register_builtin("local", &invalid_port);
        assert!(service.preview(draft(), 10).is_err());

        let duplicate = format!(
            "{}\n[[profile]]\nname = \"dns\"\nweight = 1\nl3 = {{ family = 4, src = \"127.0.0.1\", dst = \"127.0.0.2\" }}\nl4 = {{ proto = \"udp\", sport = 41000, dport = 5301 }}\n",
            include_str!("../../examples/local.toml")
        );
        service.catalog.register_builtin("local", &duplicate);
        assert!(service.preview(draft(), 10).is_err());

        let outside = include_str!("../../examples/local.toml").replace("127.0.0.1", "127.0.0.3");
        service.catalog.register_builtin("local", &outside);
        assert!(service.preview(draft(), 10).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn registered_scenarios_are_bounded_and_confined_to_the_catalog_root() {
        let root =
            std::env::temp_dir().join(format!("traffic-scenario-catalog-{}", std::process::id()));
        let outside = root.with_extension("outside.toml");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("registered.toml"),
            include_str!("../../examples/local.toml"),
        )
        .unwrap();
        std::fs::write(&outside, include_str!("../../examples/local.toml")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape.toml")).unwrap();
        let mut catalog = Catalog::new().with_registered_root(root.clone());
        let mut service = PreviewService::new(catalog.clone(), Limits::default(), 1);
        let mut request = draft();
        request.scenario_id = "registered".into();
        let preview = service.preview(request, 10).unwrap();
        assert_eq!(preview.source, "registered");
        let scenarios = catalog
            .scenarios(Limits::default().max_scenario_bytes)
            .unwrap();
        assert!(
            scenarios
                .iter()
                .any(|scenario| scenario.scenario_id == "registered")
        );
        assert!(
            !scenarios
                .iter()
                .any(|scenario| scenario.scenario_id == "escape")
        );

        let mut request = draft();
        request.scenario_id = "escape".into();
        assert!(service.preview(request, 10).is_err());

        catalog.register_builtin("local", &"x".repeat(64));
        let limits = Limits {
            max_scenario_bytes: 32,
            ..Limits::default()
        };
        service = PreviewService::new(catalog, limits, 1);
        assert!(service.preview(draft(), 10).is_err());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_file(outside);
    }

    #[test]
    fn offline_scenario_preview_is_never_live_eligible() {
        let mut service = service();
        let mut request = draft();
        request.scenario_id = "offline".into();
        request.environment_id = None;
        let preview = service.preview(request, 10).unwrap();
        assert!(!preview.live_eligible);
    }

    #[test]
    fn preview_capacity_evicts_oldest_and_expired_entries() {
        let limits = Limits {
            max_previews: 2,
            ..Limits::default()
        };
        let mut service = PreviewService::new(Catalog::new(), limits, 1);
        let first = service.preview(draft(), 10).unwrap();
        let second = service.preview(draft(), 11).unwrap();
        let third = service.preview(draft(), 12).unwrap();
        assert!(
            service
                .consume(&first.preview_id, 13, 1, "one".into())
                .is_err()
        );
        assert!(
            service
                .consume(&second.preview_id, 13, 1, "two".into())
                .is_ok()
        );
        assert!(
            service
                .consume(&third.preview_id, 13, 1, "three".into())
                .is_ok()
        );
    }
}
