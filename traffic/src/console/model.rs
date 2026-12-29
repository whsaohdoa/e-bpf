use std::{fmt, io};

use serde::{Deserialize, Serialize};

use super::packet::{PacketProfile, SampleResult, Template};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Limits {
    pub max_pps: u64,
    pub max_active_secs: u64,
    pub max_wall_secs: u64,
    pub max_attempts: u64,
    pub preview_ttl_ms: u64,
    pub max_previews: usize,
    pub max_scenario_bytes: u64,
    pub max_run_bytes: u64,
    pub max_workspace_bytes: u64,
    pub terminal_reserve_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pps: 10_000,
            max_active_secs: 120,
            max_wall_secs: 180,
            max_attempts: 1_000_000,
            preview_ttl_ms: 5 * 60 * 1_000,
            max_previews: 128,
            max_scenario_bytes: 16 * 1024 * 1024,
            max_run_bytes: 32 * 1024 * 1024,
            max_workspace_bytes: 512 * 1024 * 1024,
            terminal_reserve_bytes: 64 * 1024,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub scenario_id: String,
    pub profile_source: ProfileSource,
    pub environment_id: Option<String>,
    #[serde(default, with = "optional_decimal")]
    pub seed: Option<u64>,
    #[serde(default)]
    pub weights: std::collections::BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packet_profiles: Vec<PacketProfile>,
    pub target_pps: Option<u64>,
    pub active_secs: u64,
    pub wall_secs: u64,
    pub max_attempts: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", try_from = "String")]
pub enum ProfileSource {
    Scenario,
    Custom,
}

impl TryFrom<String> for ProfileSource {
    type Error = &'static str;

    fn try_from(source: String) -> Result<Self, Self::Error> {
        match source.as_str() {
            "scenario" => Ok(Self::Scenario),
            "custom" => Ok(Self::Custom),
            _ => Err("profile_source_must_be_scenario_or_custom"),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ProfileSourceError(pub(crate) &'static str);

impl fmt::Display for ProfileSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProfileSourceError {}

impl From<ProfileSourceError> for io::Error {
    fn from(error: ProfileSourceError) -> Self {
        Self::new(io::ErrorKind::InvalidInput, error)
    }
}

impl Draft {
    pub(crate) fn validate_profile_source(&self) -> Result<(), ProfileSourceError> {
        let error = match self.profile_source {
            ProfileSource::Scenario if !self.packet_profiles.is_empty() => {
                "scenario_profile_source_disallows_packet_profiles"
            }
            ProfileSource::Custom if self.packet_profiles.is_empty() => {
                "custom_profile_source_requires_packet_profiles"
            }
            ProfileSource::Custom if !self.weights.is_empty() => {
                "custom_profile_source_disallows_weights"
            }
            ProfileSource::Custom if self.scenario_id != "local" => {
                "custom_profile_source_requires_local_scenario"
            }
            _ => return Ok(()),
        };
        Err(ProfileSourceError(error))
    }

    pub(crate) fn offline_sample(&self) -> bool {
        self.profile_source == ProfileSource::Custom
            && self
                .packet_profiles
                .iter()
                .any(|profile| profile.message.template() == Template::OfflineInvalidSample)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preset {
    pub preset_id: String,
    pub name: String,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
    pub draft: Draft,
    pub config_digest: String,
    pub scenario_id: String,
    pub environment_id: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PresetSummary {
    pub preset_id: String,
    pub name: String,
    pub revision: u64,
    pub updated_at: String,
    pub config_digest: String,
    pub scenario_id: String,
    pub environment_id: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProfileForecast {
    pub name: String,
    pub weight: u32,
    pub planned: u64,
    pub share: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet: Option<PacketProfile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScenarioDescriptor {
    pub scenario_id: String,
    pub source: String,
    pub size_bytes: u64,
    pub profile_count: Option<usize>,
    pub target_pps: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Preview {
    pub preview_id: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub config_digest: String,
    pub scenario_digest: String,
    pub source: String,
    pub scenario_id: String,
    pub environment_id: Option<String>,
    pub environment_revision: Option<u64>,
    #[serde(with = "decimal")]
    pub seed: u64,
    pub limits_revision: u64,
    pub planned: u64,
    pub target_pps: u64,
    pub active_secs: u64,
    pub wall_secs: u64,
    pub max_attempts: u64,
    pub live_eligible: bool,
    pub profiles: Vec<ProfileForecast>,
}

mod decimal {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[derive(Deserialize)]
    #[serde(untagged)]
    pub(super) enum Number {
        Integer(u64),
        Text(String),
    }

    impl Number {
        pub(super) fn parse<E: Error>(self) -> Result<u64, E> {
            match self {
                Self::Integer(value) => Ok(value),
                Self::Text(value)
                    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    value.parse().map_err(E::custom)
                }
                Self::Text(_) => Err(E::custom("expected decimal digits")),
            }
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        Number::deserialize(d)?.parse()
    }

    pub(super) fn serialize<S: Serializer>(value: &u64, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(value)
    }
}

mod optional_decimal {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        Option::<super::decimal::Number>::deserialize(d)?
            .map(|v| v.parse())
            .transpose()
    }

    pub(super) fn serialize<S: Serializer>(value: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => s.collect_str(value),
            None => s.serialize_none(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RunSnapshot {
    pub version: u32,
    pub run_id: String,
    pub preview: Preview,
    pub scenario_toml: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offline_results: Vec<SampleResult>,
}
