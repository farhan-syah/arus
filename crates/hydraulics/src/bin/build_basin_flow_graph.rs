//! Generic offline CLI builder for `basin-flow-graph.v1.json`.
//!
//! Reads a region-agnostic JSON manifest describing one or more fine-DEM basins (raw little-endian
//! `f32` grids), extracts each river network DAG in parallel via `extract_river_network`, snaps
//! hydrometric gauges with audited overrides, tags dams and tidal zones, and writes a compact
//! `basin-flow-graph.v1.json` artifact for `arus-api`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use arus_domain::{GridSpec, SpatialReference};
use arus_geo::TerrainGrid;
use arus_hydraulics::{
    BasinExtractionInput, BasinFlowGraphBuildConfig, DEFAULT_TIDAL_ELEV_THRESHOLD_M,
    DEFAULT_TILE_DEG, GaugeDescriptor, GaugeSnapOverride, GridGeoTransform,
    HydraulicGeometryConfig, build_basin_flow_graph, extract_river_network,
};
use rayon::prelude::*;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct BuildManifest {
    generated_utc: String,
    dem_source: String,
    dem_resolution_m: u32,
    #[serde(default = "default_tile_deg")]
    tile_deg: f64,
    #[serde(default = "default_max_samples")]
    max_rain_samples_per_reach: usize,
    basins: Vec<BasinManifestEntry>,
}

fn default_tile_deg() -> f64 {
    DEFAULT_TILE_DEG
}

fn default_max_samples() -> usize {
    6
}

fn default_min_area_km2() -> f64 {
    25.0
}

fn default_max_snap_m() -> f64 {
    3_000.0
}

fn default_tidal_elev_m() -> f64 {
    DEFAULT_TIDAL_ELEV_THRESHOLD_M
}

#[derive(Debug, Deserialize)]
struct ManifestGauge {
    id: String,
    name: String,
    lat: f64,
    lon: f64,
    #[serde(default)]
    reference_elevation_m: Option<f64>,
    #[serde(default)]
    expected_area_km2: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct BasinManifestEntry {
    basin_id: String,
    basin_name: String,
    /// Path to raw little-endian `f32` DEM raster (`rows * columns` floats; `NaN` or `<= nodata` = nodata).
    dem_f32_path: PathBuf,
    columns: usize,
    rows: usize,
    dx_m: f64,
    dy_m: f64,
    geo: GridGeoTransform,
    #[serde(default)]
    nodata_le: Option<f32>,
    #[serde(default = "default_min_area_km2")]
    min_drainage_area_km2: f64,
    #[serde(default)]
    include_all_outlets: bool,
    #[serde(default)]
    gauges: Vec<ManifestGauge>,
    #[serde(default)]
    gauge_overrides: Vec<GaugeSnapOverride>,
    #[serde(default = "default_max_snap_m")]
    max_gauge_snap_m: f64,
    #[serde(default)]
    reach_names: HashMap<String, String>,
    #[serde(default)]
    dam_branch_ids: HashSet<String>,
    #[serde(default = "default_tidal_elev_m")]
    tidal_elev_threshold_m: f64,
}

fn load_dem_f32(
    path: &Path,
    columns: usize,
    rows: usize,
    dx_m: f64,
    dy_m: f64,
    nodata_le: Option<f32>,
    label: &str,
) -> Result<TerrainGrid, String> {
    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let expected = columns
        .checked_mul(rows)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| format!("{}: grid dimensions {columns}x{rows} overflow", path.display()))?;
    if bytes.len() != expected {
        return Err(format!(
            "{}: expected {} bytes ({}x{} f32), got {}",
            path.display(),
            expected,
            columns,
            rows,
            bytes.len()
        ));
    }
    let mut cells = Vec::with_capacity(columns * rows);
    for chunk in bytes.chunks_exact(4) {
        let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !v.is_finite() || nodata_le.is_some_and(|nd| v <= nd) {
            cells.push(None);
        } else {
            cells.push(Some(v as f64));
        }
    }
    TerrainGrid::new(
        GridSpec {
            columns,
            rows,
            dx_m,
            dy_m,
        },
        SpatialReference {
            projected_crs: "EPSG:4326-local".to_owned(),
            vertical_datum: "MSL".to_owned(),
            origin_m: [0.0, 0.0],
        },
        label,
        cells,
    )
    .map_err(|e| format!("TerrainGrid error for {label}: {e}"))
}

fn parse_args() -> Result<(PathBuf, PathBuf), String> {
    let args: Vec<String> = env::args().collect();
    let mut manifest: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--manifest" if i + 1 < args.len() => {
                manifest = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                return Err(format!(
                    "unknown argument '{other}'. Usage: build_basin_flow_graph --manifest <manifest.json> --out <basin-flow-graph.v1.json>"
                ));
            }
        }
    }
    match (manifest, out) {
        (Some(m), Some(o)) => Ok((m, o)),
        _ => Err(
            "Usage: build_basin_flow_graph --manifest <manifest.json> --out <basin-flow-graph.v1.json>"
                .to_owned(),
        ),
    }
}

fn main() -> Result<(), String> {
    let (manifest_path, out_path) = parse_args()?;
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|e| format!("failed to read {}: {e}", manifest_path.display()))?;
    let manifest: BuildManifest = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {e}", manifest_path.display()))?;

    let extracted: Result<Vec<_>, String> = manifest
        .basins
        .par_iter()
        .map(|entry| {
            let terrain = load_dem_f32(
                &entry.dem_f32_path,
                entry.columns,
                entry.rows,
                entry.dx_m,
                entry.dy_m,
                entry.nodata_le,
                &entry.basin_id,
            )?;
            let gauges: Vec<GaugeDescriptor> = entry
                .gauges
                .iter()
                .map(|g| {
                    let (x_m, y_m) = entry.geo.lat_lon_to_xy_m(g.lat, g.lon, entry.dx_m, entry.dy_m);
                    GaugeDescriptor {
                        id: g.id.clone(),
                        name: g.name.clone(),
                        x_m,
                        y_m,
                        reference_elevation_m: g.reference_elevation_m,
                        expected_area_km2: g.expected_area_km2,
                        catchment_id: Some(entry.basin_id.clone()),
                    }
                })
                .collect();
            let cfg = HydraulicGeometryConfig {
                min_drainage_area_km2: entry.min_drainage_area_km2,
                include_all_outlets: entry.include_all_outlets,
                ..HydraulicGeometryConfig::default()
            };
            let network = extract_river_network(&terrain, &cfg)
                .map_err(|e| format!("extract_river_network failed for {}: {e}", entry.basin_id))?;
            Ok((entry, terrain, network, gauges))
        })
        .collect();
    let extracted = extracted?;

    let inputs: Vec<BasinExtractionInput<'_>> = extracted
        .iter()
        .map(|(entry, terrain, network, gauges)| BasinExtractionInput {
            basin_id: entry.basin_id.clone(),
            basin_name: entry.basin_name.clone(),
            network,
            terrain,
            geo: entry.geo,
            catchment_mask: None,
            gauges,
            gauge_overrides: &entry.gauge_overrides,
            max_gauge_snap_m: entry.max_gauge_snap_m,
            reach_names: &entry.reach_names,
            dam_branch_ids: &entry.dam_branch_ids,
            tidal_elev_threshold_m: entry.tidal_elev_threshold_m,
        })
        .collect();

    let graph = build_basin_flow_graph(
        &inputs,
        &BasinFlowGraphBuildConfig {
            generated_utc: manifest.generated_utc,
            dem_source: manifest.dem_source,
            dem_resolution_m: manifest.dem_resolution_m,
            tile_deg: manifest.tile_deg,
            max_rain_samples_per_reach: manifest.max_rain_samples_per_reach,
        },
    );

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let tmp_path = out_path.with_extension("json.tmp");
    let json = serde_json::to_string(&graph).map_err(|e| format!("serialize error: {e}"))?;
    fs::write(&tmp_path, json)
        .map_err(|e| format!("failed to write {}: {e}", tmp_path.display()))?;
    fs::rename(&tmp_path, &out_path)
        .map_err(|e| format!("failed to rename to {}: {e}", out_path.display()))?;

    eprintln!(
        "Built {} ({} basins, {} reaches, {} tiles)",
        out_path.display(),
        graph.basins.len(),
        graph.reaches.len(),
        graph.tile_index.len()
    );
    Ok(())
}
