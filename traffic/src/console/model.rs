use serde::{Deserialize, Serialize};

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
pub struct Draft {
    pub scenario_id: String,
    pub environment_id: Option<String>,
    pub seed: Option<u64>,
    pub weights: std::collections::BTreeMap<String, u32>,
    pub target_pps: Option<u64>,
    pub active_secs: u64,
    pub wall_secs: u64,
    pub max_attempts: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ProfileForecast {
    pub name: String,
    pub weight: u32,
    pub planned: u64,
    pub share: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScenarioDescriptor {
    pub scenario_id: String,
    pub source: String,
    pub size_bytes: u64,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RunSnapshot {
    pub version: u32,
    pub run_id: String,
    pub preview: Preview,
    pub scenario_toml: String,
    pub idempotency_key: String,
}
