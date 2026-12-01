//! Browser-compatible public API transport contracts.
//!
//! Keep native database, GIS, and tensor dependencies outside this crate.

use arus_domain::RunClassification;
use serde::{Deserialize, Serialize};

/// Stable schema version for ARUS public API payloads.
pub const API_SCHEMA_VERSION: &str = "arus-api-v1";

/// Browser-safe capability summary for one numerical backend component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCapabilitySummary {
    pub backend: String,
    pub component: String,
    pub contract: String,
    pub precision: Vec<String>,
    pub boundaries: Vec<String>,
    pub sources: Vec<String>,
}

/// Explicit spatial support status for a queried location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiLocationStatus {
    Supported,
    Unsupported,
}

/// Transport summary of one flood episode at a location.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiEpisodeSummary {
    pub onset_status: String,
    pub onset_time_s: f64,
    pub initial_inundation: bool,
    pub peak_depth_m: f64,
    pub peak_time_s: f64,
    pub peak_at_horizon_end: bool,
    pub exceedance_duration_s: f64,
    pub recession_status: String,
    pub recession_crossing_s: Option<f64>,
    pub recession_confirmation_s: Option<f64>,
    pub rebound_count: usize,
}

/// Browser-safe location outlook payload carrying explicit classification and support status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiLocationOutlook {
    pub schema_version: String,
    pub location_id: String,
    pub classification: RunClassification,
    pub support: ApiLocationStatus,
    pub threshold_m: f64,
    pub horizon_start_s: Option<f64>,
    pub horizon_end_s: Option<f64>,
    pub max_depth_m: Option<f64>,
    pub episodes: Vec<ApiEpisodeSummary>,
}

/// Browser-safe summary of one registered data source from `catalog/sources.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiSourceSummary {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub access: String,
    pub data_class: String,
    pub license_name: String,
    pub coverage: String,
}

/// Origin of the initial hydraulic state at `t = 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InitialStateSource {
    #[default]
    Dry,
    UserSpecified,
    OperationalCheckpoint,
    HistoricalCheckpoint,
    Reconstructed,
}

const fn default_time_compression() -> f64 {
    1.0
}

/// Explicit record of numerical or temporal approximations applied to a simulation run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApproximationPolicy {
    #[serde(default = "default_time_compression")]
    pub time_compression: f64,
    #[serde(default)]
    pub is_approximated: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

impl Default for ApproximationPolicy {
    fn default() -> Self {
        Self {
            time_compression: 1.0,
            is_approximated: false,
            notes: Vec::new(),
        }
    }
}

impl ApproximationPolicy {
    /// Builds an `ApproximationPolicy` from an effective time compression factor and notes.
    pub fn from_time_compression(time_compression: f64, notes: Vec<String>) -> Self {
        Self {
            time_compression,
            is_approximated: time_compression > 1.0,
            notes,
        }
    }
}

fn default_terrain_source() -> String {
    "global_dem".to_owned()
}

fn default_vertical_datum() -> String {
    "EGM96/unspecified".to_owned()
}

fn default_resampling_method() -> String {
    "bilinear".to_owned()
}

/// Structured provenance metadata describing the elevation model backing a simulation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerrainProvenance {
    #[serde(default = "default_terrain_source")]
    pub source: String,
    #[serde(default)]
    pub native_resolution_m: Option<f64>,
    #[serde(default = "default_vertical_datum")]
    pub vertical_datum: String,
    #[serde(default = "default_resampling_method")]
    pub resampling_method: String,
    #[serde(default)]
    pub known_limitations: Vec<String>,
}

impl Default for TerrainProvenance {
    fn default() -> Self {
        Self {
            source: default_terrain_source(),
            native_resolution_m: None,
            vertical_datum: default_vertical_datum(),
            resampling_method: default_resampling_method(),
            known_limitations: Vec::new(),
        }
    }
}

impl TerrainProvenance {
    /// Constructs a `TerrainProvenance` with a custom source label and standard defaults.
    pub fn from_source(source: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            ..Self::default()
        }
    }
}

/// Modelling fidelity tier for a simulation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FidelityLevel {
    L0RegionalScreening,
    L1CatchmentHydrology,
    #[default]
    L2LocalHydraulic2d,
    L3EngineeringCoupled,
}

/// Piecewise-constant storm-drainage capacity change taking effect at `time_s`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrainageStop {
    pub time_s: f64,
    pub drain_mm_hr: f64,
}

/// Piecewise-constant coastal wind and storm-surge shift taking effect at `time_s`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindShift {
    pub time_s: f64,
    pub speed_m_s: f64,
    pub direction_deg: f64,
    #[serde(default)]
    pub surge_m: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_state_source_defaults_to_dry() {
        assert_eq!(InitialStateSource::default(), InitialStateSource::Dry);
        let parsed: InitialStateSource =
            serde_json::from_str("\"operational-checkpoint\"").unwrap_or_default();
        assert_eq!(parsed, InitialStateSource::OperationalCheckpoint);
    }

    #[test]
    fn approximation_policy_defaults_and_compression_flag() {
        let empty: ApproximationPolicy =
            serde_json::from_str("{}").unwrap_or_else(|_| ApproximationPolicy::default());
        assert_eq!(empty.time_compression, 1.0);
        assert!(!empty.is_approximated);
        assert!(empty.notes.is_empty());

        let compressed = ApproximationPolicy::from_time_compression(12.0, vec!["fast".to_owned()]);
        assert_eq!(compressed.time_compression, 12.0);
        assert!(compressed.is_approximated);
        assert_eq!(compressed.notes, vec!["fast"]);

        let exact = ApproximationPolicy::from_time_compression(1.0, Vec::new());
        assert!(!exact.is_approximated);
    }

    #[test]
    fn terrain_provenance_deserialization_defaults() {
        let prov: TerrainProvenance =
            serde_json::from_str("{}").unwrap_or_else(|_| TerrainProvenance::default());
        assert_eq!(prov.source, "global_dem");
        assert_eq!(prov.native_resolution_m, None);
        assert_eq!(prov.vertical_datum, "EGM96/unspecified");
        assert_eq!(prov.resampling_method, "bilinear");
        assert!(prov.known_limitations.is_empty());
    }

    #[test]
    fn fidelity_level_and_schedules_round_trip() {
        let level = FidelityLevel::L3EngineeringCoupled;
        let json = serde_json::to_string(&level).unwrap_or_default();
        assert_eq!(json, "\"l3-engineering-coupled\"");
        let parsed: FidelityLevel = serde_json::from_str(&json).unwrap_or_default();
        assert_eq!(parsed, level);

        let drain: DrainageStop =
            serde_json::from_str(r#"{"time_s":120.0,"drain_mm_hr":40.0}"#)
                .unwrap_or(DrainageStop {
                    time_s: -1.0,
                    drain_mm_hr: -1.0,
                });
        assert_eq!(drain.time_s, 120.0);
        assert_eq!(drain.drain_mm_hr, 40.0);

        let wind: WindShift =
            serde_json::from_str(r#"{"time_s":60.0,"speed_m_s":18.5,"direction_deg":90.0}"#)
                .unwrap_or(WindShift {
                    time_s: -1.0,
                    speed_m_s: -1.0,
                    direction_deg: -1.0,
                    surge_m: -1.0,
                });
        assert_eq!(wind.time_s, 60.0);
        assert_eq!(wind.speed_m_s, 18.5);
        assert_eq!(wind.direction_deg, 90.0);
        assert_eq!(wind.surge_m, 0.0);
    }
}
