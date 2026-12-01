//! Browser WebGPU (`SurfaceSolverF32<WgpuRuntime>`) and WASM CPU (`SurfaceSolverF32<CpuRuntime>`)
//! 2D shallow-water solver built directly on `hydr 0.3.0` + `numr 0.17.0`.
//!
//! Emits the exact `ARUSFRM1` binary stream and `RunGridResponse` JSON expected by ARUS Studio.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod dem;

use hydr::grid::CartesianGrid;
use hydr::model::{CellState, Domain, FlowState, SpatialReference};
use hydr::solver::{
    SurfaceF32Boundaries, SurfaceF32CoastalForcing, SurfaceF32OpenMasks, SurfaceF32SideBoundary,
    SurfaceF32Soil, SurfaceF32SpatialOrder, SurfaceSolverF32, SurfaceSolverF32Config,
    SurfaceSolverF32Ledger,
};
use js_sys::{Object, Reflect, Uint8Array};
use numr::runtime::Runtime;
use numr::runtime::cpu::{CpuDevice, CpuRuntime};
use numr::runtime::wgpu::{WgpuClient, WgpuDevice, WgpuRuntime};
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

use crate::dem::{
    bilinear_sample_grid, build_channel_prestate, build_synthetic_valley_cells,
    burn_river_channels, compute_d8_flow_accum, compute_wgs84_bounds, condition_hydrological_dem,
};

const FRAME_STREAM_MAGIC: &[u8; 8] = b"ARUSFRM1";
const VELOCITY_DRY_CUTOFF_M: f64 = 1e-4;
pub const MAX_WEBGPU_CELLS: usize = 65_536;
pub const MAX_WASM_CPU_CELLS: usize = 16_384;
const MAX_BROWSER_STEPS: usize = 20_000;
const MAX_BROWSER_FRAMES: usize = 48;
const MAX_SCHEDULE_STOPS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
enum HyetographPreset {
    Uniform,
    #[default]
    PeakStorm,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum BoundaryChoice {
    Closed,
    #[default]
    Transmissive,
    OpenStage {
        elevation_m: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Default)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum LandChoice {
    #[default]
    Impervious,
    ModifiedGreenAmpt {
        suction_m: f64,
        conductivity_m_per_s: f64,
        maximum_deficit: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
enum TideMode {
    #[default]
    Live,
    SpringHigh,
    Off,
}

const fn default_true() -> bool {
    true
}
const fn default_lon() -> f64 {
    101.535
}
const fn default_lat() -> f64 {
    3.031
}
const fn default_cols() -> usize {
    64
}
const fn default_rows() -> usize {
    56
}
const fn default_dx_m() -> f64 {
    30.0
}
const fn default_rainfall() -> f64 {
    280.0
}
const fn default_duration_s() -> f64 {
    360.0
}
const fn default_manning_n() -> f64 {
    0.035
}
const fn default_threshold_m() -> f64 {
    0.15
}
const fn default_gauge_radius() -> usize {
    3
}

#[derive(Debug, Clone, Deserialize)]
struct InterventionCellDelta {
    col: usize,
    row: usize,
    delta_m: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ObservedGaugeSeed {
    pub(crate) lat: f64,
    pub(crate) lon: f64,
    pub(crate) depth_m: f64,
    #[serde(default = "default_gauge_radius")]
    pub(crate) radius_cells: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct SpatialRainGrid {
    nx: usize,
    ny: usize,
    hourly_mm: Vec<Vec<f64>>,
    #[serde(default)]
    et0_mm: Vec<Vec<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StormStop {
    pub start_min: f64,
    pub end_min: f64,
    pub rain_mm_hr: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrainageStop {
    pub time_s: f64,
    pub drain_mm_hr: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindShift {
    pub time_s: f64,
    pub speed_m_s: f64,
    pub direction_deg: f64,
    #[serde(default)]
    pub surge_m: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct WasmSimRequest {
    #[serde(default = "default_lon")]
    center_lon: f64,
    #[serde(default = "default_lat")]
    center_lat: f64,
    #[serde(default = "default_cols")]
    cols: usize,
    #[serde(default = "default_rows")]
    rows: usize,
    #[serde(default = "default_dx_m")]
    dx_m: f64,
    #[serde(default = "default_rainfall")]
    rainfall_mm_per_hr: f64,
    #[serde(default)]
    hyetograph: HyetographPreset,
    #[serde(default = "default_duration_s")]
    duration_s: f64,
    #[serde(default = "default_manning_n")]
    manning_n: f64,
    #[serde(default)]
    land: LandChoice,
    #[serde(default)]
    boundary: BoundaryChoice,
    #[serde(default = "default_threshold_m")]
    threshold_m: f64,
    #[serde(default)]
    interventions: Vec<InterventionCellDelta>,
    #[serde(default)]
    terrain_elevations_m: Option<Vec<Option<f64>>>,
    #[serde(default)]
    terrain_provenance: Option<String>,
    #[serde(default)]
    antecedent_rain_mm: f64,
    #[serde(default)]
    hourly_rain_mm: Vec<f64>,
    #[serde(default)]
    storm_stops: Option<Vec<StormStop>>,
    #[serde(default)]
    nowcast_15min_mm: Vec<f64>,
    #[serde(default)]
    spatial_rain_grid: Option<SpatialRainGrid>,
    #[serde(default)]
    hourly_tide_m: Vec<f64>,
    #[serde(default)]
    drainage_mm_per_hr: f64,
    #[serde(default)]
    evaporation_mm_per_day: f64,
    #[serde(default)]
    observed_gauges: Vec<ObservedGaugeSeed>,
    #[serde(default)]
    wind_x_m_per_s: f64,
    #[serde(default)]
    wind_y_m_per_s: f64,
    #[serde(default)]
    start_dry: bool,
    #[serde(default = "default_true")]
    enable_evaporation: bool,
    #[serde(default = "default_true")]
    enable_drainage: bool,
    #[serde(default)]
    tide_mode: TideMode,
    #[serde(default = "default_storm_drain_score")]
    storm_drain_score: f64,
    #[serde(default)]
    storm_drain_grid: Option<Vec<f64>>,
    #[serde(default)]
    urban_drain_mm_hr: Option<f64>,
    #[serde(default)]
    land_cover_classes: Option<Vec<u8>>,
    #[serde(default)]
    drainage_schedule: Vec<DrainageStop>,
    #[serde(default)]
    wind_schedule: Vec<WindShift>,
}

fn derive_urban_hydraulics(classes: &[u8], urban_drain_mm_hr: f64) -> (Vec<f64>, Vec<f64>) {
    let n = classes.len();
    let mut manning_n = Vec::with_capacity(n);
    let mut drain_m_s = Vec::with_capacity(n);
    let urban_drain = if urban_drain_mm_hr.is_finite() && urban_drain_mm_hr > 0.0 {
        urban_drain_mm_hr / 3_600_000.0
    } else {
        0.0
    };
    for &code in classes {
        let (roughness, drain) = match code {
            50 => (0.025, urban_drain),
            80 => (0.030, 0.0),
            60 => (0.035, 0.0),
            20 | 30 | 40 => (0.045, 0.0),
            90 | 95 => (0.070, 0.0),
            10 => (0.100, 0.0),
            _ => (0.045, 0.0),
        };
        manning_n.push(roughness);
        drain_m_s.push(drain);
    }
    (manning_n, drain_m_s)
}

const fn default_storm_drain_score() -> f64 {
    0.5
}

#[derive(Debug, Serialize)]
struct WaterBudgetJson {
    initial_storage_m3: f64,
    final_storage_m3: f64,
    rain_m3: f64,
    evaporation_m3: f64,
    withdrawal_m3: f64,
    infiltration_m3: f64,
    boundary_inflow_m3: f64,
    boundary_outflow_m3: f64,
    residual_m3: f64,
    relative_error: f64,
}

#[derive(Debug, Serialize)]
struct BudgetAssessmentJson {
    passed: bool,
    residual_m3: f64,
    relative_error: f64,
    max_abs_tolerance_m3: f64,
    max_relative_tolerance: f64,
    note: String,
}

#[derive(Debug, Serialize)]
struct EarthworkSummaryJson {
    modified_cells: usize,
    cut_volume_m3: f64,
    fill_volume_m3: f64,
    net_volume_m3: f64,
}

#[derive(Debug, Serialize)]
struct GridMetadataJson {
    cols: usize,
    rows: usize,
    dx_m: f64,
    dy_m: f64,
    projected_crs: String,
    vertical_datum: String,
    origin_m: [f64; 2],
    wgs84_bounds: [f64; 4],
    terrain_provenance: String,
    bed_m: Vec<f32>,
    active_mask: Vec<bool>,
}

#[derive(Debug, Serialize)]
struct EnvelopeSummaryJson {
    threshold_m: f64,
    max_depth_m: Vec<f32>,
    max_speed_m_s: Vec<f32>,
    max_hazard_m2_s: Vec<f32>,
    onset_time_s: Vec<f32>,
}

#[derive(Debug, Serialize)]
struct RunGridResponseJson {
    run_id: String,
    classification: &'static str,
    accepted_time_s: f64,
    steps_taken: usize,
    frame_count: usize,
    water_budget: WaterBudgetJson,
    budget_assessment: BudgetAssessmentJson,
    earthwork: EarthworkSummaryJson,
    metadata: GridMetadataJson,
    envelope: EnvelopeSummaryJson,
}

struct PreparedProblem {
    domain: Domain,
    initial: FlowState,
    boundaries: SurfaceF32Boundaries,
    open_masks: SurfaceF32OpenMasks,
    soil: Option<SurfaceF32Soil>,
    coastal: SurfaceF32CoastalForcing,
    intervals: Vec<ForcingInterval>,
    metadata: GridMetadataJson,
    earthwork: EarthworkSummaryJson,
    threshold_m: f64,
    duration_s: f64,
    cols: usize,
    rows: usize,
}

struct ForcingInterval {
    end_s: f64,
    rain: Vec<f32>,
    evap: Vec<f32>,
    withdrawal: Vec<f32>,
    coastal: Option<SurfaceF32CoastalForcing>,
    boundaries: Option<SurfaceF32Boundaries>,
}

fn active_drainage_mm_hr(sorted_schedule: &[DrainageStop], time_s: f64) -> f64 {
    let mut active = 0.0;
    for stop in sorted_schedule {
        if stop.time_s <= time_s + 1e-9 {
            active = stop.drain_mm_hr;
        } else {
            break;
        }
    }
    active
}

fn active_wind_shift(sorted_schedule: &[WindShift], time_s: f64) -> Option<WindShift> {
    let mut active = None;
    for &shift in sorted_schedule {
        if shift.time_s <= time_s + 1e-9 {
            active = Some(shift);
        } else {
            break;
        }
    }
    active
}

fn wind_shift_to_xy(shift: WindShift) -> (f64, f64) {
    let rad = shift.direction_deg.to_radians();
    (shift.speed_m_s * rad.sin(), shift.speed_m_s * rad.cos())
}

fn prepare_problem(req: &WasmSimRequest, max_cells: usize) -> Result<PreparedProblem, String> {
    let cols = req.cols;
    let rows = req.rows;
    let n = cols.saturating_mul(rows);
    if cols < 4 || rows < 4 || n > max_cells {
        return Err(format!(
            "grid {cols}x{rows} must be at least 4x4 and <= {max_cells} cells"
        ));
    }
    if !req.dx_m.is_finite() || !(1.0..=2500.0).contains(&req.dx_m) {
        return Err("dx_m must be finite in [1, 2500]".to_owned());
    }
    if !req.duration_s.is_finite() || !(10.0..=3600.0).contains(&req.duration_s) {
        return Err("duration_s must be finite in [10, 3600]".to_owned());
    }
    if req.drainage_schedule.len() > MAX_SCHEDULE_STOPS {
        return Err(format!(
            "drainage_schedule cannot exceed {MAX_SCHEDULE_STOPS} entries"
        ));
    }
    for stop in &req.drainage_schedule {
        if !stop.time_s.is_finite()
            || stop.time_s < 0.0
            || !stop.drain_mm_hr.is_finite()
            || !(0.0..=500.0).contains(&stop.drain_mm_hr)
        {
            return Err(
                "drainage_schedule entries must have finite time_s >= 0.0 and drain_mm_hr in [0.0, 500.0]"
                    .to_owned(),
            );
        }
    }
    if req.wind_schedule.len() > MAX_SCHEDULE_STOPS {
        return Err(format!(
            "wind_schedule cannot exceed {MAX_SCHEDULE_STOPS} entries"
        ));
    }
    for shift in &req.wind_schedule {
        if !shift.time_s.is_finite()
            || shift.time_s < 0.0
            || !shift.speed_m_s.is_finite()
            || !(0.0..=120.0).contains(&shift.speed_m_s)
            || !shift.direction_deg.is_finite()
            || !shift.surge_m.is_finite()
            || !(-5.0..=15.0).contains(&shift.surge_m)
        {
            return Err(
                "wind_schedule entries must have finite time_s >= 0.0, speed_m_s in [0.0, 120.0], direction_deg finite, and surge_m in [-5.0, 15.0]"
                    .to_owned(),
            );
        }
    }

    let bounds = compute_wgs84_bounds(req.center_lon, req.center_lat, cols, rows, req.dx_m);
    let (mut cells, terrain_provenance, vertical_datum) = match &req.terrain_elevations_m {
        Some(sampled) if sampled.len() == n => {
            let prov = req
                .terrain_provenance
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "BrowserTerrariumScreening".to_owned());
            let mut conditioned = sampled.clone();
            if prov == "BrowserTerrariumScreening" {
                condition_hydrological_dem(&mut conditioned, cols, rows);
                burn_river_channels(&mut conditioned, cols, rows, req.dx_m);
            }
            (conditioned, prov, "egm96-terrarium-screening".to_owned())
        }
        _ => (
            build_synthetic_valley_cells(cols, rows),
            "SyntheticDemoBasin".to_owned(),
            "local-synthetic-datum".to_owned(),
        ),
    };

    let cell_area = req.dx_m * req.dx_m;
    let mut modified_cells = 0usize;
    let mut cut_volume_m3 = 0.0f64;
    let mut fill_volume_m3 = 0.0f64;
    for iv in &req.interventions {
        if iv.col < cols
            && iv.row < rows
            && iv.delta_m.is_finite()
            && let Some(z) = cells[iv.row * cols + iv.col].as_mut()
        {
            *z += iv.delta_m;
            modified_cells += 1;
            if iv.delta_m >= 0.0 {
                fill_volume_m3 += iv.delta_m * cell_area;
            } else {
                cut_volume_m3 += (-iv.delta_m) * cell_area;
            }
        }
    }
    let earthwork = EarthworkSummaryJson {
        modified_cells,
        cut_volume_m3,
        fill_volume_m3,
        net_volume_m3: fill_volume_m3 - cut_volume_m3,
    };

    let mut bed = Vec::with_capacity(n);
    let mut active = Vec::with_capacity(n);
    let mut bed_f32 = Vec::with_capacity(n);
    for z_opt in &cells {
        match *z_opt {
            Some(z) if z.is_finite() => {
                bed.push(z);
                bed_f32.push(z as f32);
                active.push(true);
            }
            _ => {
                bed.push(0.0);
                bed_f32.push(0.0);
                active.push(false);
            }
        }
    }

    // Per-face open masks on low-lying 45th-percentile perimeter cells (matching server F64).
    let (boundaries, open_masks) = match req.boundary {
        BoundaryChoice::Closed => (
            SurfaceF32Boundaries::impermeable_walls(),
            SurfaceF32OpenMasks::default(),
        ),
        BoundaryChoice::Transmissive | BoundaryChoice::OpenStage { .. } => {
            let mut perim_z: Vec<f64> = Vec::new();
            for r in 0..rows {
                for c in 0..cols {
                    if (r == 0 || r + 1 == rows || c == 0 || c + 1 == cols)
                        && let Some(z) = cells[r * cols + c]
                    {
                        perim_z.push(z);
                    }
                }
            }
            perim_z.sort_by(f64::total_cmp);
            let outlet_max_z = if perim_z.is_empty() {
                f64::INFINITY
            } else {
                perim_z[(perim_z.len() * 45) / 100]
            };
            let west: Vec<bool> = (0..rows)
                .map(|r| cells[r * cols].is_some_and(|z| z <= outlet_max_z))
                .collect();
            let east: Vec<bool> = (0..rows)
                .map(|r| cells[r * cols + (cols - 1)].is_some_and(|z| z <= outlet_max_z))
                .collect();
            let south: Vec<bool> = (0..cols)
                .map(|c| cells[c].is_some_and(|z| z <= outlet_max_z))
                .collect();
            let north: Vec<bool> = (0..cols)
                .map(|c| cells[(rows - 1) * cols + c].is_some_and(|z| z <= outlet_max_z))
                .collect();
            let side = match req.boundary {
                BoundaryChoice::OpenStage { elevation_m } => {
                    SurfaceF32SideBoundary::Stage(elevation_m as f32)
                }
                _ => SurfaceF32SideBoundary::Transmissive,
            };
            (
                SurfaceF32Boundaries {
                    west: side,
                    east: side,
                    south: side,
                    north: side,
                },
                SurfaceF32OpenMasks {
                    west: Some(west),
                    east: Some(east),
                    south: Some(south),
                    north: Some(north),
                },
            )
        }
    };

    let accum = compute_d8_flow_accum(&cells, cols, rows);
    let mut valid_z: Vec<f64> = cells.iter().filter_map(|&z| z).collect();
    valid_z.sort_by(f64::total_cmp);
    let low_z_cutoff = if valid_z.is_empty() {
        10.0
    } else {
        valid_z[(valid_z.len() * 30) / 100]
    };
    let channel_accum_min = ((n as f64).sqrt() * 0.28).max(5.0) as u32;

    let has_storm_stops = req.storm_stops.as_ref().is_some_and(|s| !s.is_empty());
    let has_spatial = req.spatial_rain_grid.as_ref().is_some_and(|g| {
        g.nx >= 2 && g.ny >= 2 && g.hourly_mm.len() == g.nx * g.ny && !g.hourly_mm[0].is_empty()
    });
    let has_nwp = !has_storm_stops && (has_spatial || !req.hourly_rain_mm.is_empty());

    let effective_time_compression = if let Some(stops) =
        req.storm_stops.as_ref().filter(|s| !s.is_empty())
    {
        let total_storm_s = stops
            .iter()
            .filter(|s| s.end_min.is_finite() && s.end_min > 0.0)
            .map(|s| s.end_min * 60.0)
            .fold(0.0_f64, f64::max);
        (total_storm_s / req.duration_s).clamp(1.0, 240.0)
    } else if has_nwp {
        let n_hours = if let Some(sg) = &req.spatial_rain_grid
            && has_spatial
        {
            sg.hourly_mm[0].len()
        } else {
            req.hourly_rain_mm.len()
        };
        ((n_hours as f64) * 3600.0 / req.duration_s).clamp(1.0, 240.0)
    } else {
        1.0
    };

    let (manning, urban_drain_cap): (Vec<f64>, Option<Vec<f64>>) =
        if let Some(lc) = &req.land_cover_classes
            && lc.len() == n
        {
            let (lc_manning, lc_drain) =
                derive_urban_hydraulics(lc, req.urban_drain_mm_hr.unwrap_or(30.0));
            let scaled_drain = lc_drain
                .into_iter()
                .map(|d| d * effective_time_compression)
                .collect();
            (lc_manning, Some(scaled_drain))
        } else {
            let base_manning = if has_nwp {
                cells
                    .iter()
                    .enumerate()
                    .map(|(idx, z_opt)| match *z_opt {
                        Some(_) if accum[idx] >= channel_accum_min => 0.032,
                        Some(z) if z <= low_z_cutoff => 0.060,
                        Some(_) => 0.110,
                        None => req.manning_n,
                    })
                    .collect()
            } else {
                vec![req.manning_n; n]
            };
            let uniform_drain = req
                .urban_drain_mm_hr
                .filter(|&v| v.is_finite() && v > 0.0)
                .map(|mm_hr| vec![(mm_hr / 3_600_000.0) * effective_time_compression; n]);
            (base_manning, uniform_drain)
        };

    let grid = CartesianGrid::new(cols, rows, req.dx_m, req.dx_m).map_err(|e| e.to_string())?;
    let projected_crs = format!(
        "local-metric-tangent@{:.4},{:.4}",
        req.center_lat, req.center_lon
    );
    let reference =
        SpatialReference::new(projected_crs.clone(), vertical_datum.clone(), [0.0, 0.0])
            .map_err(|e| e.to_string())?;
    let domain =
        Domain::new(grid, bed, manning, active.clone(), reference).map_err(|e| e.to_string())?;

    let has_prestate =
        !req.start_dry && (req.antecedent_rain_mm > 0.0 || !req.observed_gauges.is_empty());
    let init_depths = if has_prestate {
        build_channel_prestate(
            &cells,
            cols,
            rows,
            bounds,
            req.antecedent_rain_mm,
            &req.observed_gauges,
        )
    } else {
        vec![0.0; n]
    };
    let init_cells: Vec<CellState> = init_depths
        .into_iter()
        .zip(active.iter())
        .map(|(h, &a)| CellState {
            h: if a { h } else { 0.0 },
            qx: 0.0,
            qy: 0.0,
        })
        .collect();
    let initial = FlowState::new(&domain, init_cells).map_err(|e| e.to_string())?;

    let soil = match req.land {
        LandChoice::Impervious => None,
        LandChoice::ModifiedGreenAmpt {
            suction_m,
            conductivity_m_per_s,
            maximum_deficit,
        } => Some(SurfaceF32Soil::uniform(
            n,
            (conductivity_m_per_s * effective_time_compression) as f32,
            suction_m as f32,
            maximum_deficit as f32,
        )),
    };

    let coastal = SurfaceF32CoastalForcing {
        wind_x_m_per_s: req.wind_x_m_per_s as f32,
        wind_y_m_per_s: req.wind_y_m_per_s as f32,
        ..SurfaceF32CoastalForcing::default()
    };

    let base_drain_m_s = if req.enable_drainage {
        req.drainage_mm_per_hr.max(0.0) / 3_600_000.0
    } else {
        0.0
    };
    let base_evap_m_s = if req.enable_evaporation {
        req.evaporation_mm_per_day.max(0.0) / 86_400_000.0
    } else {
        0.0
    };

    let mut intervals = Vec::new();
    if let Some(stops) = req.storm_stops.as_ref().filter(|s| !s.is_empty()) {
        let mut sorted_stops: Vec<StormStop> = stops
            .iter()
            .filter(|s| {
                s.start_min.is_finite()
                    && s.end_min.is_finite()
                    && s.rain_mm_hr.is_finite()
                    && s.start_min >= 0.0
                    && s.end_min > s.start_min
            })
            .cloned()
            .collect();
        sorted_stops.sort_by(|a, b| a.start_min.total_cmp(&b.start_min));
        let time_compression = effective_time_compression;
        let spring_tide_drain_scale = if req.tide_mode == TideMode::SpringHigh {
            0.25
        } else {
            1.0
        };
        let eff_drain = base_drain_m_s * spring_tide_drain_scale * time_compression;
        let withdrawal_vec: Vec<f32> = (0..n)
            .map(|idx| {
                if !active[idx] {
                    0.0
                } else {
                    let urban_d = urban_drain_cap.as_ref().map_or(0.0, |g| g[idx]);
                    (eff_drain + urban_d) as f32
                }
            })
            .collect();
        let dry_evap = (base_evap_m_s * time_compression) as f32;
        let wet_evap = (base_evap_m_s * 0.15 * time_compression) as f32;
        let mut cursor_s = 0.0_f64;
        for stop in &sorted_stops {
            let seg_start_s = (stop.start_min * 60.0 / time_compression).clamp(0.0, req.duration_s);
            let seg_end_s = (stop.end_min * 60.0 / time_compression).clamp(0.0, req.duration_s);
            if seg_start_s > cursor_s + 1e-6 {
                intervals.push(ForcingInterval {
                    end_s: seg_start_s,
                    rain: vec![0.0; n],
                    evap: vec![dry_evap; n],
                    withdrawal: withdrawal_vec.clone(),
                    coastal: None,
                    boundaries: None,
                });
                cursor_s = seg_start_s;
            }
            if seg_end_s > cursor_s + 1e-6 {
                let rain_rate =
                    ((stop.rain_mm_hr.max(0.0) / 3_600_000.0) * time_compression) as f32;
                let evap_rate = if stop.rain_mm_hr > 0.2 {
                    wet_evap
                } else {
                    dry_evap
                };
                intervals.push(ForcingInterval {
                    end_s: seg_end_s,
                    rain: vec![rain_rate; n],
                    evap: vec![evap_rate; n],
                    withdrawal: withdrawal_vec.clone(),
                    coastal: None,
                    boundaries: None,
                });
                cursor_s = seg_end_s;
            }
        }
        if cursor_s < req.duration_s - 1e-6 {
            intervals.push(ForcingInterval {
                end_s: req.duration_s,
                rain: vec![0.0; n],
                evap: vec![dry_evap; n],
                withdrawal: withdrawal_vec,
                coastal: None,
                boundaries: None,
            });
        }
    } else if has_nwp {
        let n_hours = if let Some(sg) = &req.spatial_rain_grid
            && has_spatial
        {
            sg.hourly_mm[0].len()
        } else {
            req.hourly_rain_mm.len()
        };
        let n_bins = n_hours.clamp(1, 168);
        let bin_dur_s = req.duration_s / (n_bins as f64);
        let time_compression = ((n_hours as f64) * 3600.0 / req.duration_s).clamp(1.0, 240.0);
        let nowcast_hourly_mm: Vec<f64> = req
            .nowcast_15min_mm
            .chunks(4)
            .map(|chunk| chunk.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum::<f64>())
            .collect();

        for b in 0..n_bins {
            let h0 = (b * n_hours) / n_bins;
            let h1 = (((b + 1) * n_hours) / n_bins).max(h0 + 1).min(n_hours);
            let bin_len = (h1 - h0).max(1) as f64;
            let bin_pt_means: Vec<f64> = if let Some(sg) = &req.spatial_rain_grid
                && has_spatial
            {
                sg.hourly_mm
                    .iter()
                    .map(|series| {
                        let end = h1.min(series.len());
                        let start = h0.min(end);
                        series[start..end]
                            .iter()
                            .copied()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .sum::<f64>()
                            / (end.saturating_sub(start).max(1) as f64)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let fallback_mean_mm = if !nowcast_hourly_mm.is_empty() && h0 < nowcast_hourly_mm.len() {
                let nc_end = h1.min(nowcast_hourly_mm.len());
                nowcast_hourly_mm[h0..nc_end].iter().sum::<f64>()
                    / (nc_end.saturating_sub(h0).max(1) as f64)
            } else if !has_spatial {
                req.hourly_rain_mm[h0..h1]
                    .iter()
                    .copied()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .sum::<f64>()
                    / bin_len
            } else {
                bin_pt_means.iter().sum::<f64>() / (bin_pt_means.len().max(1) as f64)
            };

            let bin_tide_m = match req.tide_mode {
                TideMode::Off => 0.0,
                TideMode::SpringHigh => 2.2,
                TideMode::Live => {
                    if !req.hourly_tide_m.is_empty() {
                        let t_end = h1.min(req.hourly_tide_m.len());
                        let t_start = h0.min(t_end);
                        req.hourly_tide_m[t_start..t_end]
                            .iter()
                            .copied()
                            .fold(f64::NEG_INFINITY, f64::max)
                            .max(0.0)
                    } else {
                        0.0
                    }
                }
            };
            let tide_lock = if bin_tide_m > 1.2 {
                ((bin_tide_m - 1.2) / 1.0).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let has_spatial_et0 = req.enable_evaporation
                && req.spatial_rain_grid.as_ref().is_some_and(|g| {
                    has_spatial && g.et0_mm.len() == g.nx * g.ny && !g.et0_mm[0].is_empty()
                });
            let bin_et0_means: Vec<f64> = if let Some(sg) = &req.spatial_rain_grid
                && has_spatial_et0
            {
                sg.et0_mm
                    .iter()
                    .map(|series| {
                        let end = h1.min(series.len());
                        let start = h0.min(end);
                        series[start..end]
                            .iter()
                            .copied()
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .sum::<f64>()
                            / (end.saturating_sub(start).max(1) as f64)
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let mut valid_z: Vec<f64> = cells.iter().filter_map(|&z| z).collect();
            valid_z.sort_by(f64::total_cmp);
            let low_z_cutoff = if valid_z.is_empty() {
                10.0
            } else {
                valid_z[(valid_z.len() * 30) / 100]
            };

            let mut rain = vec![0.0f32; n];
            let mut evap = vec![0.0f32; n];
            let mut withdrawal = vec![0.0f32; n];
            for r in 0..rows {
                for c in 0..cols {
                    let idx = r * cols + c;
                    let Some(z) = cells[idx] else { continue };
                    let u = (c as f64 + 0.5) / (cols as f64);
                    let v = (r as f64 + 0.5) / (rows as f64);
                    let local_mm = if let Some(sg) = &req.spatial_rain_grid
                        && has_spatial
                    {
                        bilinear_sample_grid(&bin_pt_means, sg.nx, sg.ny, u, v)
                    } else {
                        fallback_mean_mm
                    };
                    let routing_mult = 1.0;
                    rain[idx] =
                        ((local_mm / 3_600_000.0) * time_compression * routing_mult) as f32;
                    let local_evap = if let Some(sg) = &req.spatial_rain_grid
                        && has_spatial_et0
                    {
                        (bilinear_sample_grid(&bin_et0_means, sg.nx, sg.ny, u, v) / 3_600_000.0)
                            * time_compression
                    } else {
                        base_evap_m_s * time_compression
                    };
                    evap[idx] = if local_mm > 0.2 {
                        0.0
                    } else {
                        local_evap as f32
                    };
                    let mut max_drop = 0.0f64;
                    for (dr, dc) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                        let nr = r as isize + dr;
                        let nc = c as isize + dc;
                        if nr >= 0
                            && nc >= 0
                            && nr < rows as isize
                            && nc < cols as isize
                            && let Some(nz) = cells[(nr as usize) * cols + (nc as usize)]
                        {
                            max_drop = max_drop.max(z - nz);
                        }
                    }
                    let dx_m = req.dx_m.max(1.0);
                    let slope = max_drop / dx_m;
                    let relief_m = (z - low_z_cutoff).max(0.0);
                    let dx_slope_scale = (500.0 / dx_m).clamp(0.25, 1.0);
                    let slope_cutoff = 0.030 * dx_slope_scale;
                    let slope_span = 0.050 * dx_slope_scale;
                    let upland_mm_hr = if slope > slope_cutoff {
                        ((slope - slope_cutoff) / slope_span).clamp(0.0, 1.0) * 2.0
                            + ((relief_m - 40.0).max(0.0) / 120.0).clamp(0.0, 1.0) * 1.0
                    } else {
                        0.0
                    };
                    let cell_sd = req
                        .storm_drain_grid
                        .as_ref()
                        .and_then(|g| g.get(idx).copied())
                        .unwrap_or(req.storm_drain_score)
                        .clamp(0.0, 1.0);
                    let mut sd_factor = cell_sd * 0.25;
                    if z <= 3.5 && tide_lock > 0.0 {
                        sd_factor *= 1.0 - 0.80 * tide_lock;
                    }
                    let touches_sea = [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)]
                        .into_iter()
                        .any(|(dr, dc)| {
                            let nr = r as isize + dr;
                            let nc = c as isize + dc;
                            nr >= 0
                                && nc >= 0
                                && nr < rows as isize
                                && nc < cols as isize
                                && cells[(nr as usize) * cols + (nc as usize)].is_none()
                        });
                    let sea_outfall_mm_hr = if touches_sea {
                        120.0 * (1.0 - 0.25 * tide_lock)
                    } else {
                        0.0
                    };
                    let urban_d = urban_drain_cap.as_ref().map_or(0.0, |g| g[idx]);
                    withdrawal[idx] = ((base_drain_m_s * (0.25 + sd_factor)
                        + (upland_mm_hr + sea_outfall_mm_hr) / 3_600_000.0)
                        * time_compression
                        + urban_d) as f32;
                }
            }
            intervals.push(ForcingInterval {
                end_s: ((b + 1) as f64) * bin_dur_s,
                rain,
                evap,
                withdrawal,
                coastal: None,
                boundaries: None,
            });
        }
    } else {
        let rain_rate = (req.rainfall_mm_per_hr / 3_600_000.0) as f32;
        let spring_tide_drain_scale = if req.tide_mode == TideMode::SpringHigh {
            0.25
        } else {
            1.0
        };
        let eff_drain = base_drain_m_s * spring_tide_drain_scale;
        let withdrawal_vec: Vec<f32> = (0..n)
            .map(|idx| {
                if !active[idx] {
                    0.0
                } else {
                    let urban_d = urban_drain_cap.as_ref().map_or(0.0, |g| g[idx]);
                    (eff_drain + urban_d) as f32
                }
            })
            .collect();
        match req.hyetograph {
            HyetographPreset::Uniform => {
                intervals.push(ForcingInterval {
                    end_s: req.duration_s,
                    rain: vec![rain_rate; n],
                    evap: vec![base_evap_m_s as f32; n],
                    withdrawal: withdrawal_vec,
                    coastal: None,
                    boundaries: None,
                });
            }
            HyetographPreset::PeakStorm => {
                let t1 = req.duration_s * 0.25;
                let t2 = req.duration_s * 0.55;
                intervals.push(ForcingInterval {
                    end_s: t1,
                    rain: vec![rain_rate * 0.65; n],
                    evap: vec![base_evap_m_s as f32; n],
                    withdrawal: withdrawal_vec.clone(),
                    coastal: None,
                    boundaries: None,
                });
                intervals.push(ForcingInterval {
                    end_s: t2,
                    rain: vec![rain_rate * 1.6; n],
                    evap: vec![(base_evap_m_s * 0.5) as f32; n],
                    withdrawal: withdrawal_vec.clone(),
                    coastal: None,
                    boundaries: None,
                });
                intervals.push(ForcingInterval {
                    end_s: req.duration_s,
                    rain: vec![0.0; n],
                    evap: vec![(base_evap_m_s * 1.8) as f32; n],
                    withdrawal: withdrawal_vec,
                    coastal: None,
                    boundaries: None,
                });
            }
        }
    }

    let mut sorted_drain_schedule = req.drainage_schedule.clone();
    sorted_drain_schedule.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));
    let mut sorted_wind_schedule = req.wind_schedule.clone();
    sorted_wind_schedule.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));

    if !sorted_drain_schedule.is_empty() || !sorted_wind_schedule.is_empty() {
        let mut breakpoints: Vec<f64> = sorted_drain_schedule
            .iter()
            .map(|s| s.time_s)
            .chain(sorted_wind_schedule.iter().map(|s| s.time_s))
            .filter(|&t| t > 1e-6 && t < req.duration_s - 1e-6)
            .collect();
        breakpoints.sort_by(f64::total_cmp);
        breakpoints.dedup_by(|a, b| (*a - *b).abs() <= 1e-6);

        let mut split_intervals = Vec::with_capacity(intervals.len() + breakpoints.len());
        let mut seg_start = 0.0_f64;
        for iv in intervals {
            let mut cursor = seg_start;
            for &bp in &breakpoints {
                if bp > cursor + 1e-6 && bp < iv.end_s - 1e-6 {
                    split_intervals.push(ForcingInterval {
                        end_s: bp,
                        rain: iv.rain.clone(),
                        evap: iv.evap.clone(),
                        withdrawal: iv.withdrawal.clone(),
                        coastal: None,
                        boundaries: None,
                    });
                    cursor = bp;
                }
            }
            split_intervals.push(ForcingInterval {
                end_s: iv.end_s,
                rain: iv.rain,
                evap: iv.evap,
                withdrawal: iv.withdrawal,
                coastal: None,
                boundaries: None,
            });
            seg_start = iv.end_s;
        }
        intervals = split_intervals;

        let mut cursor_s = 0.0_f64;
        for iv in &mut intervals {
            let mid_s = 0.5 * (cursor_s + iv.end_s);
            if !sorted_drain_schedule.is_empty() {
                let sched_mm_hr = active_drainage_mm_hr(&sorted_drain_schedule, mid_s);
                let sched_m_per_s =
                    ((sched_mm_hr / 3_600_000.0) * effective_time_compression) as f32;
                for (w, &is_active) in iv.withdrawal.iter_mut().zip(active.iter()) {
                    if is_active {
                        *w += sched_m_per_s;
                    }
                }
            }
            if !sorted_wind_schedule.is_empty() {
                let active_shift = active_wind_shift(&sorted_wind_schedule, cursor_s);
                let (wx, wy) = active_shift
                    .map(wind_shift_to_xy)
                    .unwrap_or((req.wind_x_m_per_s, req.wind_y_m_per_s));
                iv.coastal = Some(SurfaceF32CoastalForcing {
                    wind_x_m_per_s: wx as f32,
                    wind_y_m_per_s: wy as f32,
                    ..SurfaceF32CoastalForcing::default()
                });
                if let (BoundaryChoice::OpenStage { elevation_m }, Some(shift)) =
                    (req.boundary, active_shift)
                    && shift.surge_m != 0.0
                {
                    let side = SurfaceF32SideBoundary::Stage((elevation_m + shift.surge_m) as f32);
                    iv.boundaries = Some(SurfaceF32Boundaries {
                        west: side,
                        east: side,
                        south: side,
                        north: side,
                    });
                }
            }
            cursor_s = iv.end_s;
        }
    }

    let metadata = GridMetadataJson {
        cols,
        rows,
        dx_m: req.dx_m,
        dy_m: req.dx_m,
        projected_crs,
        vertical_datum,
        origin_m: [0.0, 0.0],
        wgs84_bounds: bounds,
        terrain_provenance,
        bed_m: bed_f32,
        active_mask: active,
    };

    Ok(PreparedProblem {
        domain,
        initial,
        boundaries,
        open_masks,
        soil,
        coastal,
        intervals,
        metadata,
        earthwork,
        threshold_m: req.threshold_m,
        duration_s: req.duration_s,
        cols,
        rows,
    })
}

fn attach_options<R: Runtime<DType = numr::dtype::DType>>(
    mut solver: SurfaceSolverF32<R>,
    prob: &PreparedProblem,
) -> Result<SurfaceSolverF32<R>, String>
where
    R::Client: numr::ops::BinaryOps<R>
        + numr::ops::CompareOps<R>
        + numr::ops::ConditionalOps<R>
        + numr::ops::ReduceOps<R>
        + numr::ops::ScalarOps<R>
        + numr::ops::ShapeOps<R>
        + numr::ops::UnaryOps<R>,
{
    solver = solver
        .with_boundaries(prob.boundaries)
        .map_err(|e| e.to_string())?;
    solver = solver
        .with_open_masks(&prob.open_masks)
        .map_err(|e| e.to_string())?;
    if let Some(soil) = &prob.soil {
        solver = solver.with_soil(soil).map_err(|e| e.to_string())?;
    }
    if prob.coastal.is_active() {
        solver = solver
            .with_coastal_forcing(prob.coastal)
            .map_err(|e| e.to_string())?;
    }
    Ok(solver)
}

struct FrameCollector {
    cols: usize,
    rows: usize,
    active: Vec<bool>,
    threshold_m: f64,
    max_depth_m: Vec<f32>,
    max_speed_m_s: Vec<f32>,
    max_hazard_m2_s: Vec<f32>,
    onset_time_s: Vec<f32>,
    frame_count: usize,
    frames_bytes: Vec<u8>,
}

impl FrameCollector {
    fn new(cols: usize, rows: usize, active: Vec<bool>, threshold_m: f64) -> Self {
        let n = cols * rows;
        let mut frames_bytes = Vec::with_capacity(20 + MAX_BROWSER_FRAMES * (4 + n * 12));
        frames_bytes.extend_from_slice(FRAME_STREAM_MAGIC);
        frames_bytes.extend_from_slice(&(cols as u32).to_le_bytes());
        frames_bytes.extend_from_slice(&(rows as u32).to_le_bytes());
        frames_bytes.extend_from_slice(&0u32.to_le_bytes());
        Self {
            cols,
            rows,
            active,
            threshold_m,
            max_depth_m: vec![0.0; n],
            max_speed_m_s: vec![0.0; n],
            max_hazard_m2_s: vec![0.0; n],
            onset_time_s: vec![-1.0; n],
            frame_count: 0,
            frames_bytes,
        }
    }

    fn push_state(&mut self, time_s: f64, cells: &[CellState]) {
        let n = self.cols * self.rows;
        self.frames_bytes
            .extend_from_slice(&(time_s as f32).to_le_bytes());
        let mut vx_buf = Vec::with_capacity(n);
        let mut vy_buf = Vec::with_capacity(n);
        for (idx, (cell, &is_active)) in cells.iter().zip(self.active.iter()).enumerate() {
            if !is_active || !cell.h.is_finite() || cell.h <= 0.0 {
                self.frames_bytes.extend_from_slice(&0.0f32.to_le_bytes());
                vx_buf.push(0.0f32);
                vy_buf.push(0.0f32);
                continue;
            }
            let h = cell.h;
            let h_f32 = h as f32;
            self.frames_bytes.extend_from_slice(&h_f32.to_le_bytes());
            if h_f32 > self.max_depth_m[idx] {
                self.max_depth_m[idx] = h_f32;
            }
            if h >= self.threshold_m && self.onset_time_s[idx] < 0.0 {
                self.onset_time_s[idx] = time_s as f32;
            }
            let (vx, vy, speed) = if h >= VELOCITY_DRY_CUTOFF_M {
                let vx_v = cell.qx / h;
                let vy_v = cell.qy / h;
                let sp = vx_v.hypot(vy_v);
                if vx_v.is_finite() && vy_v.is_finite() && sp.is_finite() {
                    (vx_v as f32, vy_v as f32, sp)
                } else {
                    (0.0, 0.0, 0.0)
                }
            } else {
                (0.0, 0.0, 0.0)
            };
            vx_buf.push(vx);
            vy_buf.push(vy);
            if (speed as f32) > self.max_speed_m_s[idx] {
                self.max_speed_m_s[idx] = speed as f32;
            }
            let hazard = (h * (speed + 0.5)) as f32;
            if hazard > self.max_hazard_m2_s[idx] {
                self.max_hazard_m2_s[idx] = hazard;
            }
        }
        for &v in &vx_buf {
            self.frames_bytes.extend_from_slice(&v.to_le_bytes());
        }
        for &v in &vy_buf {
            self.frames_bytes.extend_from_slice(&v.to_le_bytes());
        }
        self.frame_count += 1;
    }

    fn finish(mut self) -> (EnvelopeSummaryJson, usize, Vec<u8>) {
        let count_bytes = (self.frame_count as u32).to_le_bytes();
        self.frames_bytes[16..20].copy_from_slice(&count_bytes);
        (
            EnvelopeSummaryJson {
                threshold_m: self.threshold_m,
                max_depth_m: self.max_depth_m,
                max_speed_m_s: self.max_speed_m_s,
                max_hazard_m2_s: self.max_hazard_m2_s,
                onset_time_s: self.onset_time_s,
            },
            self.frame_count,
            self.frames_bytes,
        )
    }
}

fn build_js_result(
    engine: &str,
    prob: PreparedProblem,
    accepted_time_s: f64,
    steps_taken: usize,
    ledger: SurfaceSolverF32Ledger,
    collector: FrameCollector,
) -> Result<JsValue, JsValue> {
    let (envelope, frame_count, frames_bytes) = collector.finish();
    let scale = ledger
        .initial_storage_m3
        .abs()
        .max(ledger.final_storage_m3.abs())
        .max(ledger.rain_m3.abs())
        .max(1.0);
    let rel_err = ledger.residual_m3.abs() / scale;
    let passed = rel_err <= 1e-3 || ledger.residual_m3.abs() <= 1.0;

    let response = RunGridResponseJson {
        run_id: format!("local-f32-{}", (accepted_time_s * 10.0) as u64),
        classification: "Exploratory",
        accepted_time_s,
        steps_taken,
        frame_count,
        water_budget: WaterBudgetJson {
            initial_storage_m3: ledger.initial_storage_m3,
            final_storage_m3: ledger.final_storage_m3,
            rain_m3: ledger.rain_m3,
            evaporation_m3: ledger.evaporation_m3,
            withdrawal_m3: ledger.withdrawal_m3,
            infiltration_m3: ledger.infiltration_m3,
            boundary_inflow_m3: ledger.boundary_inflow_m3,
            boundary_outflow_m3: ledger.boundary_outflow_m3,
            residual_m3: ledger.residual_m3,
            relative_error: rel_err,
        },
        budget_assessment: BudgetAssessmentJson {
            passed,
            residual_m3: ledger.residual_m3,
            relative_error: rel_err,
            max_abs_tolerance_m3: 1.0,
            max_relative_tolerance: 1e-3,
            note: format!("Browser {engine} surface solver"),
        },
        earthwork: prob.earthwork,
        metadata: prob.metadata,
        envelope,
    };

    let grid_json =
        serde_json::to_string(&response).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let frames_bin = Uint8Array::from(frames_bytes.as_slice());

    let out = Object::new();
    Reflect::set(
        &out,
        &JsValue::from_str("engine"),
        &JsValue::from_str(engine),
    )?;
    Reflect::set(
        &out,
        &JsValue::from_str("gridJson"),
        &JsValue::from_str(&grid_json),
    )?;
    Reflect::set(&out, &JsValue::from_str("framesBin"), &frames_bin)?;
    Ok(out.into())
}

fn solver_config() -> SurfaceSolverF32Config {
    SurfaceSolverF32Config {
        spatial_order: SurfaceF32SpatialOrder::SecondOrderMuscl,
        ..SurfaceSolverF32Config::default()
    }
}

/// Runs the 2D shallow-water simulation asynchronously on Browser WebGPU (`SurfaceSolverF32<WgpuRuntime>`).
#[wasm_bindgen]
pub async fn run_surface_webgpu(spec_json: String) -> Result<JsValue, JsValue> {
    let req: WasmSimRequest =
        serde_json::from_str(&spec_json).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let prob = prepare_problem(&req, MAX_WEBGPU_CELLS).map_err(|e| JsValue::from_str(&e))?;

    let client = WgpuClient::new_async(WgpuDevice::new(0))
        .await
        .map_err(|e| JsValue::from_str(&format!("WebGPU init failed: {e}")))?;

    let solver = SurfaceSolverF32::<WgpuRuntime>::new(
        client,
        prob.domain.clone(),
        prob.initial.clone(),
        solver_config(),
    )
    .map_err(|e| JsValue::from_str(&e.to_string()))?;
    let mut solver = attach_options(solver, &prob).map_err(|e| JsValue::from_str(&e))?;

    let mut collector = FrameCollector::new(
        prob.cols,
        prob.rows,
        prob.metadata.active_mask.clone(),
        prob.threshold_m,
    );
    let init_state = solver
        .state_async()
        .await
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    collector.push_state(0.0, &init_state);

    let target_frames = MAX_BROWSER_FRAMES.saturating_sub(1).max(1);
    let frame_dt = prob.duration_s / (target_frames as f64);
    let mut next_frame_s = frame_dt;
    let mut total_steps = 0usize;

    for iv in &prob.intervals {
        if let Some(coastal) = iv.coastal {
            solver
                .set_coastal_forcing(coastal)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        if let Some(boundaries) = iv.boundaries {
            solver
                .set_boundaries(boundaries)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        while solver.time_s() < iv.end_s - 1e-6 {
            let stop_s = next_frame_s.min(iv.end_s);
            let remaining = MAX_BROWSER_STEPS.saturating_sub(total_steps);
            if remaining == 0 {
                break;
            }
            let taken = solver
                .advance_controlled_async(
                    stop_s,
                    &iv.rain,
                    &iv.evap,
                    &iv.withdrawal,
                    remaining,
                    || false,
                    |_, _, _| {},
                )
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            total_steps += taken;
            if solver.time_s() + 1e-6 >= next_frame_s && collector.frame_count < MAX_BROWSER_FRAMES
            {
                let cells = solver
                    .state_async()
                    .await
                    .map_err(|e| JsValue::from_str(&e.to_string()))?;
                collector.push_state(solver.time_s(), &cells);
                while next_frame_s <= solver.time_s() + 1e-6 {
                    next_frame_s += frame_dt;
                }
            }
        }
    }

    if collector.frame_count < 2 {
        let cells = solver
            .state_async()
            .await
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        collector.push_state(solver.time_s(), &cells);
    }

    let accepted_time_s = solver.time_s();
    let ledger = solver.ledger();
    build_js_result(
        "WebGPU · F32",
        prob,
        accepted_time_s,
        total_steps,
        ledger,
        collector,
    )
}

/// Runs the 2D shallow-water simulation on Browser WASM CPU (`SurfaceSolverF32<CpuRuntime>`).
#[wasm_bindgen]
pub fn run_surface_wasm_cpu(spec_json: String) -> Result<JsValue, JsValue> {
    let req: WasmSimRequest =
        serde_json::from_str(&spec_json).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let prob = prepare_problem(&req, MAX_WASM_CPU_CELLS).map_err(|e| JsValue::from_str(&e))?;

    let client = CpuRuntime::default_client(&CpuDevice::new());
    let solver = SurfaceSolverF32::<CpuRuntime>::new(
        client,
        prob.domain.clone(),
        prob.initial.clone(),
        solver_config(),
    )
    .map_err(|e| JsValue::from_str(&e.to_string()))?;
    let mut solver = attach_options(solver, &prob).map_err(|e| JsValue::from_str(&e))?;

    let mut collector = FrameCollector::new(
        prob.cols,
        prob.rows,
        prob.metadata.active_mask.clone(),
        prob.threshold_m,
    );
    let init_state = solver
        .state()
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    collector.push_state(0.0, &init_state);

    let target_frames = MAX_BROWSER_FRAMES.saturating_sub(1).max(1);
    let frame_dt = prob.duration_s / (target_frames as f64);
    let mut next_frame_s = frame_dt;
    let mut total_steps = 0usize;

    for iv in &prob.intervals {
        if let Some(coastal) = iv.coastal {
            solver
                .set_coastal_forcing(coastal)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        if let Some(boundaries) = iv.boundaries {
            solver
                .set_boundaries(boundaries)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        while solver.time_s() < iv.end_s - 1e-6 {
            let stop_s = next_frame_s.min(iv.end_s);
            let remaining = MAX_BROWSER_STEPS.saturating_sub(total_steps);
            if remaining == 0 {
                break;
            }
            let taken = solver
                .advance_to(stop_s, &iv.rain, &iv.evap, &iv.withdrawal, remaining)
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
            total_steps += taken;
            if solver.time_s() + 1e-6 >= next_frame_s && collector.frame_count < MAX_BROWSER_FRAMES
            {
                let cells = solver
                    .state()
                    .map_err(|e| JsValue::from_str(&e.to_string()))?;
                collector.push_state(solver.time_s(), &cells);
                while next_frame_s <= solver.time_s() + 1e-6 {
                    next_frame_s += frame_dt;
                }
            }
        }
    }

    if collector.frame_count < 2 {
        let cells = solver
            .state()
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        collector.push_state(solver.time_s(), &cells);
    }

    let accepted_time_s = solver.time_s();
    let ledger = solver.ledger();
    build_js_result(
        "WASM · F32",
        prob,
        accepted_time_s,
        total_steps,
        ledger,
        collector,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_cpu_frames(req: &WasmSimRequest) -> Result<(Vec<(f64, Vec<f64>)>, SurfaceSolverF32Ledger), String> {
        let prob = prepare_problem(req, MAX_WASM_CPU_CELLS)?;
        let client = CpuRuntime::default_client(&CpuDevice::new());
        let solver = SurfaceSolverF32::<CpuRuntime>::new(
            client,
            prob.domain.clone(),
            prob.initial.clone(),
            solver_config(),
        )
        .map_err(|e| e.to_string())?;
        let mut solver = attach_options(solver, &prob)?;

        let mut frames = Vec::new();
        let init_state = solver.state().map_err(|e| e.to_string())?;
        frames.push((0.0, init_state.iter().map(|c| c.h).collect()));

        let target_frames = MAX_BROWSER_FRAMES.saturating_sub(1).max(1);
        let frame_dt = prob.duration_s / (target_frames as f64);
        let mut next_frame_s = frame_dt;
        let mut total_steps = 0usize;

        for iv in &prob.intervals {
            if let Some(coastal) = iv.coastal {
                solver.set_coastal_forcing(coastal).map_err(|e| e.to_string())?;
            }
            if let Some(boundaries) = iv.boundaries {
                solver.set_boundaries(boundaries).map_err(|e| e.to_string())?;
            }
            while solver.time_s() < iv.end_s - 1e-6 {
                let stop_s = next_frame_s.min(iv.end_s);
                let remaining = MAX_BROWSER_STEPS.saturating_sub(total_steps);
                if remaining == 0 {
                    break;
                }
                let taken = solver
                    .advance_to(stop_s, &iv.rain, &iv.evap, &iv.withdrawal, remaining)
                    .map_err(|e| e.to_string())?;
                total_steps += taken;
                if solver.time_s() + 1e-6 >= next_frame_s && frames.len() < MAX_BROWSER_FRAMES {
                    let cells = solver.state().map_err(|e| e.to_string())?;
                    frames.push((solver.time_s(), cells.iter().map(|c| c.h).collect()));
                    while next_frame_s <= solver.time_s() + 1e-6 {
                        next_frame_s += frame_dt;
                    }
                }
            }
        }
        Ok((frames, solver.ledger()))
    }

    #[test]
    fn storm_stops_dry_lead_in_peak_and_urban_drain_recession() -> Result<(), String> {
        let mut req: WasmSimRequest = serde_json::from_str(
            r#"{
                "cols": 6,
                "rows": 6,
                "dx_m": 20.0,
                "duration_s": 360.0,
                "boundary": {"kind": "closed"},
                "start_dry": true,
                "enable_evaporation": false,
                "enable_drainage": false,
                "urban_drain_mm_hr": 30.0,
                "storm_stops": [
                    {"start_min": 0.0, "end_min": 60.0, "rain_mm_hr": 0.0},
                    {"start_min": 60.0, "end_min": 120.0, "rain_mm_hr": 55.0},
                    {"start_min": 120.0, "end_min": 360.0, "rain_mm_hr": 0.0}
                ]
            }"#,
        )
        .map_err(|e| e.to_string())?;
        req.terrain_elevations_m = Some(vec![Some(10.0); 36]);

        let (frames, ledger) = run_cpu_frames(&req)?;
        if frames.len() < 10 {
            return Err(format!("expected >= 10 frames, got {}", frames.len()));
        }

        let mean_h = |hs: &[f64]| hs.iter().sum::<f64>() / (hs.len() as f64);

        for (t, hs) in frames.iter().filter(|(t, _)| *t <= 58.0) {
            if mean_h(hs) >= 1e-6 {
                return Err(format!("expected dry lead-in at t={t}s, got {}m", mean_h(hs)));
            }
        }

        let mut peak_idx = 0usize;
        let mut peak_depth = -1.0f64;
        for (i, (_, hs)) in frames.iter().enumerate() {
            let m = mean_h(hs);
            if m > peak_depth {
                peak_depth = m;
                peak_idx = i;
            }
        }
        let peak_time_s = frames[peak_idx].0;
        let final_depth = frames
            .last()
            .map(|(_, hs)| mean_h(hs))
            .ok_or_else(|| "missing final frame".to_owned())?;

        if peak_depth <= 0.015 {
            return Err(format!("expected ponding > 0.015m, got {peak_depth}m"));
        }
        if !(95.0..=150.0).contains(&peak_time_s) {
            return Err(format!("expected peak near 120s, got {peak_time_s}s"));
        }
        if peak_idx >= frames.len() - 1 {
            return Err(format!("peak must not be at final frame (peak_idx={peak_idx})"));
        }
        if final_depth >= peak_depth * 0.25 {
            return Err(format!(
                "expected recession after rain stops: peak={peak_depth}m, final={final_depth}m"
            ));
        }
        if ledger.withdrawal_m3 <= 0.0 {
            return Err("expected positive urban drainage withdrawal_m3".to_owned());
        }
        Ok(())
    }

    #[test]
    fn urban_drain_mm_hr_and_peak_storm_parity() -> Result<(), String> {
        let mut req_no_drain: WasmSimRequest = serde_json::from_str(
            r#"{
                "cols": 6,
                "rows": 6,
                "dx_m": 20.0,
                "rainfall_mm_per_hr": 100.0,
                "hyetograph": "peak-storm",
                "duration_s": 360.0,
                "boundary": {"kind": "closed"},
                "start_dry": true,
                "enable_evaporation": false,
                "enable_drainage": false
            }"#,
        )
        .map_err(|e| e.to_string())?;
        req_no_drain.terrain_elevations_m = Some(vec![Some(10.0); 36]);

        let prob = prepare_problem(&req_no_drain, MAX_WASM_CPU_CELLS)?;
        if prob.intervals.len() != 3 {
            return Err(format!(
                "PeakStorm must have 3 intervals matching server, got {}",
                prob.intervals.len()
            ));
        }
        if (prob.intervals[0].end_s - 90.0).abs() > 1e-6
            || (prob.intervals[1].end_s - 198.0).abs() > 1e-6
            || (prob.intervals[2].end_s - 360.0).abs() > 1e-6
        {
            return Err("PeakStorm interval boundaries do not match 0.25/0.55/1.0".to_owned());
        }
        if prob.intervals[2].rain[0] != 0.0 {
            return Err("PeakStorm final recession bin must have 0 rain".to_owned());
        }

        let mut req_drain = req_no_drain.clone();
        req_drain.urban_drain_mm_hr = Some(40.0);

        let (frames_no_drain, _) = run_cpu_frames(&req_no_drain)?;
        let (frames_drain, ledger_drain) = run_cpu_frames(&req_drain)?;

        let final_no_drain = frames_no_drain
            .last()
            .map(|(_, hs)| hs.iter().sum::<f64>() / (hs.len() as f64))
            .ok_or_else(|| "missing final frame".to_owned())?;
        let final_drain = frames_drain
            .last()
            .map(|(_, hs)| hs.iter().sum::<f64>() / (hs.len() as f64))
            .ok_or_else(|| "missing final frame".to_owned())?;

        if final_drain >= final_no_drain * 0.75 {
            return Err(format!(
                "urban_drain_mm_hr did not reduce final depth: no_drain={final_no_drain}m, drain={final_drain}m"
            ));
        }
        if ledger_drain.withdrawal_m3 <= 0.0 {
            return Err("expected positive withdrawal_m3 with urban_drain_mm_hr".to_owned());
        }
        Ok(())
    }

    #[test]
    fn split_cell_caps_webgpu_65536_and_wasm_cpu_16384() -> Result<(), String> {
        assert_eq!(MAX_WEBGPU_CELLS, 65_536);
        assert_eq!(MAX_WASM_CPU_CELLS, 16_384);

        let req_200x200: WasmSimRequest = serde_json::from_str(
            r#"{"cols":200,"rows":200,"dx_m":20.0,"duration_s":60.0,"start_dry":true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(prepare_problem(&req_200x200, MAX_WASM_CPU_CELLS).is_err());
        assert!(prepare_problem(&req_200x200, MAX_WEBGPU_CELLS).is_ok());

        let req_256x256: WasmSimRequest = serde_json::from_str(
            r#"{"cols":256,"rows":256,"dx_m":20.0,"duration_s":60.0,"start_dry":true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(prepare_problem(&req_256x256, MAX_WEBGPU_CELLS).is_ok());

        let req_257x256: WasmSimRequest = serde_json::from_str(
            r#"{"cols":257,"rows":256,"dx_m":20.0,"duration_s":60.0,"start_dry":true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(prepare_problem(&req_257x256, MAX_WEBGPU_CELLS).is_err());
        Ok(())
    }

    #[test]
    fn drainage_schedule_and_wind_schedule_parity() -> Result<(), String> {
        let mut req: WasmSimRequest = serde_json::from_str(
            r#"{
                "cols": 6,
                "rows": 6,
                "dx_m": 20.0,
                "rainfall_mm_per_hr": 120.0,
                "hyetograph": "peak-storm",
                "duration_s": 360.0,
                "boundary": {"kind": "closed"},
                "start_dry": true,
                "enable_evaporation": false,
                "enable_drainage": false,
                "drainage_schedule": [
                    {"time_s": 0.0, "drain_mm_hr": 0.0},
                    {"time_s": 200.0, "drain_mm_hr": 40.0}
                ],
                "wind_schedule": [
                    {"time_s": 0.0, "speed_m_s": 12.0, "direction_deg": 90.0, "surge_m": 0.0},
                    {"time_s": 180.0, "speed_m_s": 15.0, "direction_deg": 270.0, "surge_m": 0.0}
                ]
            }"#,
        )
        .map_err(|e| e.to_string())?;
        req.terrain_elevations_m = Some(vec![Some(10.0); 36]);

        let (frames, ledger) = run_cpu_frames(&req)?;
        if frames.len() < 10 {
            return Err(format!("expected >= 10 frames, got {}", frames.len()));
        }
        for pair in frames.windows(2) {
            if pair[1].0 <= pair[0].0 + 1e-5 {
                return Err(format!(
                    "duplicate or non-monotonic frame across wind/drain schedule: t0={}, t1={}",
                    pair[0].0, pair[1].0
                ));
            }
        }
        let mean_h = |hs: &[f64]| hs.iter().sum::<f64>() / (hs.len() as f64);
        let depth_at_200 = frames
            .iter()
            .min_by(|a, b| (a.0 - 200.0).abs().total_cmp(&(b.0 - 200.0).abs()))
            .map(|(_, hs)| mean_h(hs))
            .ok_or_else(|| "missing frames".to_owned())?;
        let final_depth = frames
            .last()
            .map(|(_, hs)| mean_h(hs))
            .ok_or_else(|| "missing final frame".to_owned())?;
        if depth_at_200 <= 0.007 {
            return Err(format!(
                "expected ponding while clogged (~0.00771m analytical): {depth_at_200}m"
            ));
        }
        if final_depth >= depth_at_200 * 0.85 {
            return Err(format!(
                "expected recession after drain cleared: at_200={depth_at_200}m, final={final_depth}m"
            ));
        }
        if ledger.withdrawal_m3 <= 0.0 {
            return Err("expected positive withdrawal_m3 from drainage_schedule".to_owned());
        }

        let mut bad_drain = req.clone();
        bad_drain.drainage_schedule = vec![DrainageStop {
            time_s: 0.0,
            drain_mm_hr: 501.0,
        }];
        assert!(prepare_problem(&bad_drain, MAX_WASM_CPU_CELLS).is_err());

        let mut bad_wind = req;
        bad_wind.wind_schedule = vec![WindShift {
            time_s: 0.0,
            speed_m_s: 121.0,
            direction_deg: 0.0,
            surge_m: 0.0,
        }];
        assert!(prepare_problem(&bad_wind, MAX_WASM_CPU_CELLS).is_err());
        Ok(())
    }
}
