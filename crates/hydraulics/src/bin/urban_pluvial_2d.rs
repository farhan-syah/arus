//! Standalone 2D urban pluvial-fluvial hydraulic solver CLI and throughput benchmark.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use arus_domain::{GridSpec, RunClassification, SpatialReference};
use arus_geo::TerrainGrid;
use arus_hydraulics::{
    EnvelopeSummary, FrameCaptureConfig, GridMetadata, LandCoverClass, LandSpec,
    MM_PER_HR_TO_M_PER_S, RainIntervalSpec, SurfacePhysicsOverrides, SurfaceRunSpec,
    derive_urban_hydraulics,
};
use arus_jobs::{CancellationToken, StepBudget};
use arus_model_api::WaterBudget;
use serde::{Deserialize, Serialize};

fn default_run_id() -> String {
    "urban-pluvial-2d".to_owned()
}

fn default_tier() -> String {
    "urban-2d".to_owned()
}

const fn default_max_frames() -> usize {
    128
}

const fn default_max_steps() -> usize {
    500_000
}

const fn default_threshold_m() -> f64 {
    0.05
}

#[derive(Debug, Clone, Deserialize)]
struct UrbanPluvialSpec {
    #[serde(default = "default_run_id")]
    run_id: String,
    #[serde(default = "default_tier")]
    tier: String,
    terrain: TerrainGrid,
    land_cover_classes: Vec<u8>,
    urban_drain_mm_hr: f64,
    rain_series_m_per_s: Vec<f64>,
    #[serde(default)]
    interval_rain_grids_m_per_s: Option<Vec<Vec<f64>>>,
    dt_forcing_s: f64,
    frame_stride_s: f64,
    wgs84_bounds: [f64; 4],
    #[serde(default = "default_max_frames")]
    max_frames: usize,
    #[serde(default = "default_max_steps")]
    max_steps: usize,
    #[serde(default = "default_threshold_m")]
    threshold_m: f64,
    #[serde(default)]
    initial_depth_m: f64,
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
struct UrbanGridResponse {
    run_id: String,
    tier: String,
    classification: RunClassification,
    accepted_time_s: f64,
    steps_taken: usize,
    frame_count: usize,
    water_budget: WaterBudget,
    budget_assessment: BudgetAssessmentJson,
    earthwork: EarthworkSummaryJson,
    metadata: GridMetadata,
    envelope: EnvelopeSummary,
}

enum Command {
    Run {
        spec_path: PathBuf,
        out_dir: PathBuf,
    },
    Benchmark {
        sizes: Vec<usize>,
        duration_s: f64,
    },
}

fn parse_args() -> Result<Command, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Err(usage());
    }

    let mut benchmark = false;
    let mut sizes: Option<Vec<usize>> = None;
    let mut duration_s: f64 = 6.0 * 3600.0;
    let mut spec_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--benchmark" => {
                benchmark = true;
                i += 1;
            }
            "--sizes" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --sizes".to_owned())?;
                let parsed: Result<Vec<usize>, _> = raw
                    .split(',')
                    .map(|part| part.trim().parse::<usize>())
                    .collect();
                let list = parsed.map_err(|e| format!("invalid --sizes '{raw}': {e}"))?;
                if list.is_empty() || list.iter().any(|&s| s < 4) {
                    return Err("--sizes values must be >= 4".to_owned());
                }
                sizes = Some(list);
                i += 2;
            }
            "--duration-s" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --duration-s".to_owned())?;
                let val = raw
                    .parse::<f64>()
                    .map_err(|e| format!("invalid --duration-s '{raw}': {e}"))?;
                if !val.is_finite() || val <= 0.0 {
                    return Err("--duration-s must be finite positive".to_owned());
                }
                duration_s = val;
                i += 2;
            }
            "--spec" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --spec".to_owned())?;
                spec_path = Some(PathBuf::from(raw));
                i += 2;
            }
            "--out-dir" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "missing value for --out-dir".to_owned())?;
                out_dir = Some(PathBuf::from(raw));
                i += 2;
            }
            "-h" | "--help" => return Err(usage()),
            other => return Err(format!("unknown argument '{other}'\n{}", usage())),
        }
    }

    if benchmark {
        return Ok(Command::Benchmark {
            sizes: sizes.unwrap_or_else(|| vec![256, 512]),
            duration_s,
        });
    }

    match (spec_path, out_dir) {
        (Some(spec_path), Some(out_dir)) => Ok(Command::Run { spec_path, out_dir }),
        _ => Err(format!(
            "both --spec and --out-dir are required unless --benchmark is set\n{}",
            usage()
        )),
    }
}

fn usage() -> String {
    "Usage:\n  urban_pluvial_2d --spec <spec.json> --out-dir <dir>\n  urban_pluvial_2d --benchmark [--sizes 256,512]".to_owned()
}

fn run_spec(spec_path: &Path, out_dir: &Path) -> Result<(), String> {
    let raw = fs::read_to_string(spec_path)
        .map_err(|e| format!("failed to read {}: {e}", spec_path.display()))?;
    let spec: UrbanPluvialSpec = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {e}", spec_path.display()))?;

    let grid = spec.terrain.grid();
    let n = grid
        .cell_count()
        .ok_or_else(|| "terrain cell count overflow".to_owned())?;
    if spec.land_cover_classes.len() != n {
        return Err(format!(
            "land_cover_classes len {} != grid cell count {n}",
            spec.land_cover_classes.len()
        ));
    }
    if spec.rain_series_m_per_s.is_empty() {
        return Err("rain_series_m_per_s must not be empty".to_owned());
    }
    if !spec.dt_forcing_s.is_finite() || spec.dt_forcing_s <= 0.0 {
        return Err(format!(
            "dt_forcing_s={} must be finite positive",
            spec.dt_forcing_s
        ));
    }

    let urban = derive_urban_hydraulics(&spec.land_cover_classes, spec.urban_drain_mm_hr);
    let forcing: Vec<RainIntervalSpec> = spec
        .rain_series_m_per_s
        .iter()
        .enumerate()
        .map(|(idx, &rain)| RainIntervalSpec {
            start_s: idx as f64 * spec.dt_forcing_s,
            end_s: (idx + 1) as f64 * spec.dt_forcing_s,
            uniform_rain_m_per_s: rain.max(0.0),
            boundaries: Vec::new(),
        })
        .collect();
    let target_time_s = spec.rain_series_m_per_s.len() as f64 * spec.dt_forcing_s;

    let run_spec = SurfaceRunSpec {
        run_id: spec.run_id.clone(),
        classification: RunClassification::NumericalDemonstration,
        terrain: spec.terrain.clone(),
        uniform_manning_n: 0.045,
        land: LandSpec::SpatiallyVaryingModifiedGreenAmpt {
            suction_m: 0.11,
            conductivity_m_per_s: urban.ks_m_per_s.clone(),
            maximum_deficit: 0.25,
        },
        initial_depth_m: spec.initial_depth_m,
        open_faces: Vec::new(),
        forcing,
        target_time_s,
        max_steps: spec.max_steps,
        probes: Vec::new(),
        threshold_m: spec.threshold_m,
        hysteresis_m: 0.01,
        recession_persistence_s: 60.0,
        coastal: None,
    };

    let mut engine = run_spec
        .build_engine_with_overrides(SurfacePhysicsOverrides {
            manning_n_per_cell: Some(&urban.manning_n),
            interval_rain_grids: spec.interval_rain_grids_m_per_s.as_deref(),
            drainage_capacity_m_per_s: Some(&urban.drainage_capacity_m_per_s),
            ..SurfacePhysicsOverrides::default()
        })
        .map_err(|e| format!("failed to build SurfaceEngine: {e}"))?;

    let token = CancellationToken::new();
    let frame_config = FrameCaptureConfig {
        frame_interval_s: spec.frame_stride_s,
        max_frames: spec.max_frames,
        threshold_m: spec.threshold_m,
        wgs84_bounds: spec.wgs84_bounds,
        terrain_provenance: spec.terrain.source_provenance().to_owned(),
    };
    let (advance, series) = engine
        .advance_with_frames(
            target_time_s,
            StepBudget::new(spec.max_steps),
            &token,
            frame_config,
        )
        .map_err(|e| format!("simulation failed: {e}"))?;

    let water_budget = engine.water_budget();
    let scale = water_budget
        .inputs_m3
        .abs()
        .max(water_budget.outputs_m3.abs())
        .max(1.0);
    let relative_error = water_budget.residual_m3.abs() / scale;
    let passed = water_budget.residual_m3.abs() <= water_budget.residual_bound_m3;
    let budget_assessment = BudgetAssessmentJson {
        passed,
        residual_m3: water_budget.residual_m3,
        relative_error,
        max_abs_tolerance_m3: water_budget.residual_bound_m3,
        max_relative_tolerance: 1e-6,
        note: if passed {
            "exact water budget within solver tolerance".to_owned()
        } else {
            "water budget residual exceeded solver bound".to_owned()
        },
    };

    let frames_bin = series
        .encode_frames_bin()
        .map_err(|e| format!("failed to encode ARUSFRM1: {e}"))?;

    let response = UrbanGridResponse {
        run_id: spec.run_id,
        tier: spec.tier,
        classification: RunClassification::NumericalDemonstration,
        accepted_time_s: advance.accepted_time_s,
        steps_taken: advance.steps_taken,
        frame_count: series.frames.len(),
        water_budget,
        budget_assessment,
        earthwork: EarthworkSummaryJson {
            modified_cells: 0,
            cut_volume_m3: 0.0,
            fill_volume_m3: 0.0,
            net_volume_m3: 0.0,
        },
        metadata: series.metadata,
        envelope: series.envelope,
    };

    fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;
    let grid_json = serde_json::to_vec_pretty(&response)
        .map_err(|e| format!("failed to serialize grid.json: {e}"))?;
    fs::write(out_dir.join("grid.json"), grid_json)
        .map_err(|e| format!("failed to write grid.json: {e}"))?;
    fs::write(out_dir.join("frames.bin"), frames_bin)
        .map_err(|e| format!("failed to write frames.bin: {e}"))?;

    Ok(())
}

fn run_benchmark(sizes: &[usize], duration_s: f64) -> Result<(), String> {
    let threads = std::env::var("ARUS_HYDR_THREADS").unwrap_or_else(|_| "1".to_owned());
    let dx_m = 30.0;
    let rain_mm_hr = [20.0, 80.0, 35.0, 0.0, 0.0, 0.0];
    let interval_s = duration_s / rain_mm_hr.len() as f64;

    for &size in sizes {
        let cols = size;
        let rows = size;
        let n = cols * rows;
        let cx = (cols as f64 - 1.0) * 0.5;
        let cy = (rows as f64 - 1.0) * 0.5;
        let r_max = (cx * cx + cy * cy).sqrt().max(1.0);

        let mut elevations = Vec::with_capacity(n);
        let mut classes = Vec::with_capacity(n);
        for row in 0..rows {
            for col in 0..cols {
                let dx = col as f64 - cx;
                let dy = row as f64 - cy;
                let r_norm = (dx * dx + dy * dy).sqrt() / r_max;
                elevations.push(Some(3.0 * r_norm * r_norm));
                let code = if r_norm < 0.65 {
                    LandCoverClass::BuiltUp.code()
                } else {
                    LandCoverClass::Grassland.code()
                };
                classes.push(code);
            }
        }

        let terrain = TerrainGrid::new(
            GridSpec {
                columns: cols,
                rows,
                dx_m,
                dy_m: dx_m,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "local-datum".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "synthetic-urban-benchmark",
            elevations,
        )
        .map_err(|e| format!("failed to build benchmark terrain: {e}"))?;

        let urban = derive_urban_hydraulics(&classes, 30.0);
        let forcing: Vec<RainIntervalSpec> = rain_mm_hr
            .iter()
            .enumerate()
            .map(|(idx, &mm_hr)| RainIntervalSpec {
                start_s: idx as f64 * interval_s,
                end_s: (idx + 1) as f64 * interval_s,
                uniform_rain_m_per_s: mm_hr / MM_PER_HR_TO_M_PER_S,
                boundaries: Vec::new(),
            })
            .collect();

        let spec = SurfaceRunSpec {
            run_id: format!("bench-urban-{size}x{size}"),
            classification: RunClassification::NumericalDemonstration,
            terrain,
            uniform_manning_n: 0.045,
            land: LandSpec::SpatiallyVaryingModifiedGreenAmpt {
                suction_m: 0.11,
                conductivity_m_per_s: urban.ks_m_per_s.clone(),
                maximum_deficit: 0.25,
            },
            initial_depth_m: 0.0,
            open_faces: Vec::new(),
            forcing,
            target_time_s: duration_s,
            max_steps: 200_000,
            probes: Vec::new(),
            threshold_m: 0.05,
            hysteresis_m: 0.01,
            recession_persistence_s: 60.0,
            coastal: None,
        };

        let start = Instant::now();
        let mut engine = spec
            .build_engine_with_overrides(SurfacePhysicsOverrides {
                manning_n_per_cell: Some(&urban.manning_n),
                drainage_capacity_m_per_s: Some(&urban.drainage_capacity_m_per_s),
                ..SurfacePhysicsOverrides::default()
            })
            .map_err(|e| format!("failed to build benchmark engine: {e}"))?;

        let summary = engine
            .advance_to(duration_s, StepBudget::new(200_000))
            .map_err(|e| format!("benchmark advance failed: {e}"))?;
        let elapsed_s = start.elapsed().as_secs_f64();

        let depths = engine
            .current_depths_m()
            .map_err(|e| format!("failed to read depths: {e}"))?;
        let max_depth_m = depths.iter().copied().fold(0.0_f64, f64::max);
        let budget = engine.water_budget();

        let ms_per_step = if summary.steps_taken > 0 {
            elapsed_s * 1000.0 / summary.steps_taken as f64
        } else {
            0.0
        };
        let sim_per_wall = if elapsed_s > 0.0 {
            duration_s / elapsed_s
        } else {
            0.0
        };
        println!(
            "grid={size}x{size} dx_m={dx_m:.0} duration_s={duration_s:.0} threads={threads} wall_s={elapsed_s:.3} steps={} ms_per_step={ms_per_step:.3} sim_x={sim_per_wall:.1} max_depth_m={max_depth_m:.4} residual_m3={:.3e}",
            summary.steps_taken, budget.residual_m3
        );
    }

    Ok(())
}

fn main() -> ExitCode {
    let result = match parse_args() {
        Ok(Command::Run { spec_path, out_dir }) => run_spec(&spec_path, &out_dir),
        Ok(Command::Benchmark { sizes, duration_s }) => run_benchmark(&sizes, duration_s),
        Err(msg) => Err(msg),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}
