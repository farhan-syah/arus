//! Server runtime configuration and feature toggles for local vs hosted ARUS deployments.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::sim::{
    JOB_TIMEOUT_SECS, MAX_CACHED_RUNS, MAX_INTERACTIVE_CELLS, MAX_JOB_CELLS, SIM_TIMEOUT_SECS,
};

/// Deployment mode distinguishing self-hosted, hosted, and workstation ARUS deployments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    #[default]
    Local,
    Hosted,
    Workstation,
}

/// Default Studio UI profile exposed to visitors before browser-local overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiProfile {
    Public,
    Researcher,
}

/// Interactive simulation compute mode (`hybrid` allows browser WASM offload with server fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    #[default]
    Hybrid,
    ServerOnly,
}

/// Feature toggles enforced server-side by `arus-api` and mirrored in Studio UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureFlags {
    #[serde(default = "default_true")]
    pub allow_simulation: bool,
    #[serde(default = "default_true")]
    pub allow_interventions: bool,
    #[serde(default = "default_true")]
    pub allow_byod_dem_upload: bool,
    #[serde(default = "default_true")]
    pub allow_mp4_export: bool,
    #[serde(default = "default_true")]
    pub allow_async_jobs: bool,
    #[serde(default = "default_true")]
    pub allow_direct_nwp_fetch: bool,
    #[serde(default = "default_true")]
    pub allow_gis_export: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self {
            allow_simulation: true,
            allow_interventions: true,
            allow_byod_dem_upload: true,
            allow_mp4_export: true,
            allow_async_jobs: true,
            allow_direct_nwp_fetch: true,
            allow_gis_export: true,
        }
    }
}

impl FeatureFlags {
    /// Conservative defaults for public-facing hosted deployments.
    pub const fn hosted_default() -> Self {
        Self {
            allow_simulation: true,
            allow_interventions: true,
            allow_byod_dem_upload: false,
            allow_mp4_export: false,
            allow_async_jobs: false,
            allow_direct_nwp_fetch: false,
            allow_gis_export: true,
        }
    }
}

/// Resource limits advertised via `GET /api/v1/config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerLimits {
    #[serde(default = "default_max_interactive_cells")]
    pub max_interactive_cells: usize,
    #[serde(default = "default_max_job_cells")]
    pub max_job_cells: usize,
    #[serde(default = "default_sim_timeout_secs")]
    pub sim_timeout_secs: u64,
    #[serde(default = "default_job_timeout_secs")]
    pub job_timeout_secs: u64,
    #[serde(default = "default_max_cached_runs")]
    pub max_cached_runs: usize,
}

const fn default_max_interactive_cells() -> usize {
    MAX_INTERACTIVE_CELLS
}
const fn default_max_job_cells() -> usize {
    MAX_JOB_CELLS
}
const fn default_sim_timeout_secs() -> u64 {
    SIM_TIMEOUT_SECS
}
const fn default_job_timeout_secs() -> u64 {
    JOB_TIMEOUT_SECS
}
const fn default_max_cached_runs() -> usize {
    MAX_CACHED_RUNS
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_interactive_cells: MAX_INTERACTIVE_CELLS,
            max_job_cells: MAX_JOB_CELLS,
            sim_timeout_secs: SIM_TIMEOUT_SECS,
            job_timeout_secs: JOB_TIMEOUT_SECS,
            max_cached_runs: MAX_CACHED_RUNS,
        }
    }
}

/// Default map viewport applied when neither URL query parameters nor user browser preferences override it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultViewConfig {
    #[serde(default = "default_lat")]
    pub lat: f64,
    #[serde(default = "default_lon")]
    pub lon: f64,
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    #[serde(default = "default_basemap")]
    pub basemap: String,
}

const fn default_lat() -> f64 {
    3.031
}
const fn default_lon() -> f64 {
    101.535
}
const fn default_zoom() -> f64 {
    14.2
}
fn default_basemap() -> String {
    "topo".to_owned()
}

impl Default for DefaultViewConfig {
    fn default() -> Self {
        Self {
            lat: default_lat(),
            lon: default_lon(),
            zoom: default_zoom(),
            basemap: default_basemap(),
        }
    }
}

/// Preset location entry advertised via `GET /api/v1/config` for deployment-specific quick jumps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetLocation {
    pub id: String,
    pub name: String,
    pub lon: f64,
    pub lat: f64,
    pub zoom: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_basin: Option<String>,
}

/// Server runtime configuration loaded by `arus-api --config <path>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub mode: RuntimeMode,
    #[serde(default)]
    pub default_ui_profile: Option<UiProfile>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default = "default_instance_title")]
    pub instance_title: String,
    #[serde(default)]
    pub default_view: DefaultViewConfig,
    #[serde(default)]
    pub features: FeatureFlags,
    #[serde(default)]
    pub limits: ServerLimits,
    #[serde(default)]
    pub disclaimer: Option<String>,
    #[serde(default)]
    pub public_base_url: Option<String>,
    #[serde(default)]
    pub meta_description: Option<String>,
    #[serde(default)]
    pub meta_keywords: Option<String>,
    #[serde(default)]
    pub alert_bounds: Option<[f64; 4]>,
    #[serde(default)]
    pub presets: Vec<PresetLocation>,
    #[serde(default = "default_max_project_count")]
    pub max_project_count: usize,
    #[serde(default = "default_max_resident_slots")]
    pub max_resident_slots: usize,
    #[serde(default = "default_max_running_simulations")]
    pub max_running_simulations: usize,
    #[serde(default = "default_max_frame_cache_bytes")]
    pub max_frame_cache_bytes: u64,
    #[serde(default = "default_max_gpu_bytes")]
    pub max_gpu_bytes: u64,
    #[serde(default = "default_max_sim_cells_webgpu")]
    pub max_sim_cells_webgpu: usize,
    #[serde(default = "default_max_sim_cells_server")]
    pub max_sim_cells_server: usize,
    #[serde(default)]
    pub allow_prescribed_bed_events: bool,
    #[serde(default = "default_compute_backend")]
    pub compute_backend: String,
}

const fn default_schema_version() -> u32 {
    1
}
fn default_instance_title() -> String {
    "ARUS Flood Studio".to_owned()
}
const fn default_max_project_count() -> usize {
    2
}
const fn default_max_resident_slots() -> usize {
    2
}
const fn default_max_running_simulations() -> usize {
    1
}
const fn default_max_frame_cache_bytes() -> u64 {
    128 * 1024 * 1024
}
const fn default_max_gpu_bytes() -> u64 {
    64 * 1024 * 1024
}
const fn default_max_sim_cells_webgpu() -> usize {
    65_536
}
const fn default_max_sim_cells_server() -> usize {
    16_384
}
fn default_compute_backend() -> String {
    "webgpu-wasm".to_owned()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            mode: RuntimeMode::Local,
            default_ui_profile: None,
            execution_mode: ExecutionMode::Hybrid,
            instance_title: default_instance_title(),
            default_view: DefaultViewConfig::default(),
            features: FeatureFlags::default(),
            limits: ServerLimits::default(),
            disclaimer: None,
            public_base_url: None,
            meta_description: None,
            meta_keywords: None,
            alert_bounds: None,
            presets: Vec::new(),
            max_project_count: default_max_project_count(),
            max_resident_slots: default_max_resident_slots(),
            max_running_simulations: default_max_running_simulations(),
            max_frame_cache_bytes: default_max_frame_cache_bytes(),
            max_gpu_bytes: default_max_gpu_bytes(),
            max_sim_cells_webgpu: default_max_sim_cells_webgpu(),
            max_sim_cells_server: default_max_sim_cells_server(),
            allow_prescribed_bed_events: false,
            compute_backend: default_compute_backend(),
        }
    }
}

impl ServerConfig {
    /// Resolves the effective UI profile (`Hosted -> Public`, `Local | Workstation -> Researcher`) when omitted.
    #[must_use]
    pub const fn effective_ui_profile(&self) -> UiProfile {
        match self.default_ui_profile {
            Some(profile) => profile,
            None => match self.mode {
                RuntimeMode::Hosted => UiProfile::Public,
                RuntimeMode::Local | RuntimeMode::Workstation => UiProfile::Researcher,
            },
        }
    }

    /// Returns the default configuration preset for the selected `RuntimeMode`.
    #[must_use]
    pub fn from_mode(mode: RuntimeMode) -> Self {
        match mode {
            RuntimeMode::Local => Self::default(),
            RuntimeMode::Hosted => Self::hosted_default(),
            RuntimeMode::Workstation => Self::workstation_default(),
        }
    }

    /// Preset for public-facing hosted deployments with expensive endpoints gated.
    pub fn hosted_default() -> Self {
        Self {
            mode: RuntimeMode::Hosted,
            features: FeatureFlags::hosted_default(),
            disclaimer: Some(
                "Screening simulation only. Follow official national hydrological and meteorological warnings."
                    .to_owned(),
            ),
            ..Self::default()
        }
    }

    /// Preset for dedicated engineering workstations with multi-project budgets and F64 compute.
    #[must_use]
    pub fn workstation_default() -> Self {
        let compute_backend = if cfg!(feature = "cuda") {
            "workstation-cuda-f64".to_owned()
        } else {
            "server-cpu-f64".to_owned()
        };
        Self {
            mode: RuntimeMode::Workstation,
            features: FeatureFlags {
                allow_simulation: true,
                allow_interventions: true,
                allow_byod_dem_upload: true,
                allow_mp4_export: true,
                allow_async_jobs: true,
                allow_direct_nwp_fetch: true,
                allow_gis_export: true,
            },
            max_project_count: 32,
            max_resident_slots: 8,
            max_running_simulations: 4,
            max_frame_cache_bytes: 2 * 1024 * 1024 * 1024,
            max_gpu_bytes: 4 * 1024 * 1024 * 1024,
            max_sim_cells_server: 1_048_576,
            allow_prescribed_bed_events: true,
            compute_backend,
            ..Self::default()
        }
    }

    /// Reads and validates a JSON `ServerConfig` file from disk.
    pub fn load_json(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read server config {}: {e}", path.display()))?;
        let cfg: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid server config JSON {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates coordinate bounds, schema version, and positive limits.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "unsupported server config schema_version {} (expected 1)",
                self.schema_version
            ));
        }
        if !self.default_view.lat.is_finite()
            || !(-85.0..=85.0).contains(&self.default_view.lat)
            || !self.default_view.lon.is_finite()
            || !(-180.0..=180.0).contains(&self.default_view.lon)
        {
            return Err("default_view lat/lon out of valid bounds".to_owned());
        }
        if !self.default_view.zoom.is_finite() || !(1.0..=20.0).contains(&self.default_view.zoom) {
            return Err("default_view zoom must be in [1, 20]".to_owned());
        }
        if !matches!(self.default_view.basemap.as_str(), "topo" | "sat" | "dark") {
            return Err(format!(
                "default_view basemap '{}' must be 'topo', 'sat', or 'dark'",
                self.default_view.basemap
            ));
        }
        if self.limits.max_interactive_cells < 16
            || self.limits.sim_timeout_secs == 0
            || self.limits.job_timeout_secs == 0
        {
            return Err("limits must specify positive cells and timeouts".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_default_enables_all_power_user_features() -> Result<(), String> {
        let cfg = ServerConfig::default();
        cfg.validate()?;
        assert_eq!(cfg.mode, RuntimeMode::Local);
        assert!(cfg.features.allow_interventions);
        assert!(cfg.features.allow_byod_dem_upload);
        assert!(cfg.features.allow_mp4_export);
        assert!(cfg.features.allow_async_jobs);
        assert!(cfg.features.allow_direct_nwp_fetch);
        assert!(cfg.features.allow_gis_export);
        Ok(())
    }

    #[test]
    fn hosted_default_gates_heavy_endpoints_and_rejects_unknown_fields() -> Result<(), String> {
        let hosted = ServerConfig::hosted_default();
        hosted.validate()?;
        assert_eq!(hosted.mode, RuntimeMode::Hosted);
        assert!(!hosted.features.allow_mp4_export);
        assert!(!hosted.features.allow_async_jobs);
        assert!(!hosted.features.allow_byod_dem_upload);
        assert!(hosted.features.allow_interventions);

        let bad = r#"{"schema_version":1,"unknown_flag":true}"#;
        assert!(serde_json::from_str::<ServerConfig>(bad).is_err());
        Ok(())
    }

    #[test]
    fn legacy_config_json_deserializes_with_capability_defaults() -> Result<(), String> {
        let legacy = r#"{"schema_version":1,"mode":"hosted","instance_title":"Legacy Node"}"#;
        let cfg: ServerConfig = serde_json::from_str(legacy).map_err(|e| e.to_string())?;
        cfg.validate()?;
        assert_eq!(cfg.max_project_count, 2);
        assert_eq!(cfg.max_resident_slots, 2);
        assert_eq!(cfg.max_running_simulations, 1);
        assert_eq!(cfg.max_frame_cache_bytes, 128 * 1024 * 1024);
        assert_eq!(cfg.max_gpu_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.max_sim_cells_webgpu, 65_536);
        assert_eq!(cfg.max_sim_cells_server, 16_384);
        assert!(!cfg.allow_prescribed_bed_events);
        assert_eq!(cfg.compute_backend, "webgpu-wasm");
        Ok(())
    }

    #[test]
    fn workstation_default_sets_budgets_features_and_round_trips_json() -> Result<(), String> {
        let cfg = ServerConfig::workstation_default();
        cfg.validate()?;
        assert_eq!(cfg.mode, RuntimeMode::Workstation);
        assert_eq!(cfg.effective_ui_profile(), UiProfile::Researcher);
        assert!(cfg.features.allow_simulation);
        assert!(cfg.features.allow_interventions);
        assert!(cfg.features.allow_byod_dem_upload);
        assert!(cfg.features.allow_async_jobs);
        assert!(cfg.features.allow_gis_export);
        assert!(cfg.allow_prescribed_bed_events);
        assert_eq!(cfg.max_project_count, 32);
        assert_eq!(cfg.max_resident_slots, 8);
        assert_eq!(cfg.max_running_simulations, 4);
        assert_eq!(cfg.max_frame_cache_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(cfg.max_gpu_bytes, 4 * 1024 * 1024 * 1024);
        assert_eq!(cfg.max_sim_cells_server, 1_048_576);
        let expected_backend = if cfg!(feature = "cuda") {
            "workstation-cuda-f64"
        } else {
            "server-cpu-f64"
        };
        assert_eq!(cfg.compute_backend, expected_backend);

        let json = serde_json::to_string(&cfg).map_err(|e| e.to_string())?;
        let parsed: ServerConfig = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        parsed.validate()?;
        assert_eq!(parsed, cfg);
        assert_eq!(ServerConfig::from_mode(RuntimeMode::Workstation), cfg);

        let args = <crate::ApiArgs as clap::Parser>::try_parse_from([
            "arus-api",
            "--mode",
            "workstation",
        ])
        .map_err(|e| e.to_string())?;
        assert_eq!(args.mode, Some(RuntimeMode::Workstation));
        Ok(())
    }
}
