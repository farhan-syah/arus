//! Precomputed basin flow graph artifact (`basin-flow-graph.v1`) and fast in-memory query index.
//!
//! Exports DEM-derived river network DAGs, audited gauge snaps, watershed-divide proximity, and
//! representative catchment rainfall sample points into a compact, region-agnostic artifact that
//! API/MCP servers load once and query in sub-millisecond time.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use arus_geo::TerrainGrid;
use serde::{Deserialize, Serialize};

use crate::gauge_match::{
    GaugeDescriptor, GaugeSnapOverride, MatchQuality, apply_gauge_snap_overrides,
    match_gauges_to_catchment_network,
};
use crate::reach_extract::ExtractedRiverNetwork;

/// Current schema version string for `basin-flow-graph.v1.json`.
pub const BASIN_FLOW_GRAPH_SCHEMA_VERSION: &str = "basin-flow-graph.v1";

/// Default tile size in degrees for spatial lookup (~5.5 km at the equator).
pub const DEFAULT_TILE_DEG: f64 = 0.05;

/// Distance threshold (km) below which a query point is flagged `near_divide: true`.
pub const NEAR_DIVIDE_THRESHOLD_KM: f64 = 2.0;

/// Default tail elevation threshold (m) below which a reach is flagged `tidal_backwater_zone`.
pub const DEFAULT_TIDAL_ELEV_THRESHOLD_M: f64 = 2.5;

/// Geographic bounding box in WGS84 degrees.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CoverageBbox {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

impl CoverageBbox {
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.south && lat <= self.north && lon >= self.west && lon <= self.east
    }

    pub fn expand(&mut self, lat: f64, lon: f64) {
        self.south = self.south.min(lat);
        self.north = self.north.max(lat);
        self.west = self.west.min(lon);
        self.east = self.east.max(lon);
    }
}

/// Affine mapping from 2D grid `(col, row)` cell centers to WGS84 `(lat, lon)` degrees.
///
/// Row 0 is the northern edge (`north_lat - 0.5 * dlat_deg`), matching standard raster DEM layout.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GridGeoTransform {
    pub west_lon: f64,
    pub north_lat: f64,
    pub dlon_deg: f64,
    pub dlat_deg: f64,
}

impl GridGeoTransform {
    pub fn cell_center_lat_lon(&self, col: usize, row: usize) -> (f64, f64) {
        let lat = self.north_lat - (row as f64 + 0.5) * self.dlat_deg;
        let lon = self.west_lon + (col as f64 + 0.5) * self.dlon_deg;
        (lat, lon)
    }

    pub fn lat_lon_to_xy_m(&self, lat: f64, lon: f64, dx_m: f64, dy_m: f64) -> (f64, f64) {
        let col_f = (lon - self.west_lon) / self.dlon_deg;
        let row_f = (self.north_lat - lat) / self.dlat_deg;
        (col_f * dx_m, row_f * dy_m)
    }
}

/// Basin summary metadata in `basin-flow-graph.v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinFlowBasin {
    pub basin_id: String,
    pub name: String,
    pub outlet_lat: f64,
    pub outlet_lon: f64,
    pub area_km2: f64,
    /// `[west, south, east, north]` in degrees.
    pub bbox: [f64; 4],
}

/// Pre-snapped hydrometric gauge attached to a reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinFlowGauge {
    pub station_id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub dist_from_reach_head_km: f64,
    pub snap_distance_km: f64,
    pub match_quality: MatchQuality,
}

/// Optional hydraulic travel-time window (populated only when calibrated and unregulated).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydraulicTravelWindow {
    pub min_h: f64,
    pub max_h: f64,
    pub basis: String,
    #[serde(default)]
    pub n_events: Option<u32>,
    pub valid_for_in_channel_only: bool,
    pub does_not_predict_peak_stage: bool,
}

/// Classification of a terminal reach's downstream boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    OceanOutlet,
    Lake,
    Reservoir,
    ClosedDepression,
    ExternalDomain,
    Unresolved,
}

/// Canonical rainfall raster encoding specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RainEncoding {
    LinearF32,
    LinearU16,
    SqrtU8,
}

/// Producer/consumer contract for decoding encoded precipitation raster pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RainGridSpec {
    pub encoding: RainEncoding,
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
    pub interval_s: u32,
    #[serde(default)]
    pub nodata: Option<f64>,
}

/// Decodes a canonical `sqrt_u8` rainfall pixel (`0..=255`) into `mm/hr`.
#[inline]
pub fn decode_rain_u8(encoded: u8, max_mm_hr: f64) -> f64 {
    let f = f64::from(encoded) / 255.0;
    f * f * max_mm_hr
}

/// Encodes a rainfall rate (`mm/hr`) into a canonical `sqrt_u8` pixel (`0..=255`).
#[inline]
pub fn encode_rain_u8(mm_hr: f64, max_mm_hr: f64) -> u8 {
    if !mm_hr.is_finite() || !max_mm_hr.is_finite() || max_mm_hr <= 0.0 || mm_hr <= 0.0 {
        return 0;
    }
    ((mm_hr / max_mm_hr).clamp(0.0, 1.0).sqrt() * 255.0).round() as u8
}

/// Structural graph termination state independent of downstream physical destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphTerminal {
    OceanMouth,
    Lake,
    Reservoir,
    ExternalDomain,
    Disconnected,
    Unresolved,
}

/// Physical destination of drainage from a reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainageDestination {
    Ocean,
    InlandWater,
    Endorheic,
    ExternalDomain,
    Unknown,
}

/// Downstream hydraulic boundary condition type assigned to a solver reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydraulicBoundary {
    TidalStage,
    PrescribedStage,
    NormalDepth,
    CoupledReach,
    Storage,
    Unresolved,
}

/// Content digest entry inside [`AtlasTerrainManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDigestEntry {
    pub sha256: String,
    pub bytes: u64,
    #[serde(default)]
    pub path: Option<String>,
}

/// Content-digest manifest binding atlas, terrain, graph, CSR, and solver artifacts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasTerrainManifest {
    pub schema_version: String,
    #[serde(default)]
    pub release_id: Option<String>,
    pub manifest_sha256: String,
    pub graph_revision: String,
    pub terrain_revision: String,
    pub atlas_revision: String,
    #[serde(default)]
    pub inputs: HashMap<String, ManifestDigestEntry>,
    #[serde(default)]
    pub artifacts: HashMap<String, ManifestDigestEntry>,
    #[serde(default)]
    pub atlas_query_index: Option<ManifestDigestEntry>,
    #[serde(default)]
    pub reach_solver_crosswalk: Option<ManifestDigestEntry>,
    #[serde(default)]
    pub solver_spec: Option<ManifestDigestEntry>,
    #[serde(default)]
    pub terrain_inputs: HashMap<String, ManifestDigestEntry>,
}

/// Explicit terrain ownership completeness classification for a reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerrainCoverage {
    Complete,
    Partial,
    MissingDem,
    NoOwnedCells,
    ExternalDomain,
    Ambiguous,
    Unresolved,
}

/// One directed confluence-to-confluence reach in `basin-flow-graph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinFlowReach {
    pub reach_id: String,
    pub basin_id: String,
    #[serde(default)]
    pub subbasin_id: Option<String>,
    pub name: String,
    pub strahler_order: u32,
    #[serde(default)]
    pub downstream_reach_id: Option<String>,
    #[serde(default)]
    pub terminal_kind: Option<TerminalKind>,
    #[serde(default)]
    pub terminal_confidence: Option<String>,
    #[serde(default)]
    pub graph_terminal: Option<GraphTerminal>,
    #[serde(default)]
    pub drainage_destination: Option<DrainageDestination>,
    #[serde(default)]
    pub hydraulic_boundary: Option<HydraulicBoundary>,
    #[serde(default)]
    pub terminal_evidence: Option<String>,
    #[serde(default)]
    pub ownership_status: Option<TerrainCoverage>,
    #[serde(default)]
    pub ownership_method: Option<String>,
    #[serde(default)]
    pub terrain_resolution_m: Option<u32>,
    #[serde(default)]
    pub confluence_lat: Option<f64>,
    #[serde(default)]
    pub confluence_lon: Option<f64>,
    #[serde(default)]
    pub confluence_label: Option<String>,
    pub dem_d8_distance_km: f64,
    #[serde(default)]
    pub chainage_start_m: Option<f64>,
    #[serde(default)]
    pub chainage_end_m: Option<f64>,
    pub head_elev_m: f64,
    pub tail_elev_m: f64,
    pub mean_slope: f64,
    pub local_area_km2: f64,
    pub upstream_area_km2: f64,
    #[serde(default)]
    pub catchment_area_source: Option<String>,
    pub regulated_by_dam: bool,
    pub tidal_backwater_zone: bool,
    /// Representative area-weighted `[lat, lon, weight]` points (weights sum to 1.0).
    pub rain_sample_points: Vec<[f64; 3]>,
    /// Precomputed area-conservative catchment cell `[lat, lon, weight]` samples (`sum == 1.0`).
    #[serde(default)]
    pub rain_cell_weights: Vec<[f64; 3]>,
    #[serde(default)]
    pub gauges: Vec<BasinFlowGauge>,
    #[serde(default)]
    pub travel_window_h: Option<HydraulicTravelWindow>,
}

/// One spatial tile entry mapping a `(lat_idx, lon_idx)` bucket to a reach and divide metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TileReachEntry {
    pub reach_id: String,
    pub basin_id: String,
    /// Representative latitude of this reach inside the tile.
    pub rep_lat: f64,
    /// Representative longitude of this reach inside the tile.
    pub rep_lon: f64,
    /// Distance (km) to the nearest neighboring basin across a watershed divide (`None` if > 10 km).
    #[serde(default)]
    pub divide_distance_km: Option<f64>,
    #[serde(default)]
    pub alt_reach_id: Option<String>,
    #[serde(default)]
    pub alt_basin_id: Option<String>,
}

/// Complete serializable `basin-flow-graph` artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinFlowGraph {
    pub schema_version: String,
    pub generated_utc: String,
    #[serde(default)]
    pub graph_revision: Option<String>,
    #[serde(default)]
    pub terrain_revision: Option<String>,
    #[serde(default)]
    pub atlas_revision: Option<String>,
    #[serde(default)]
    pub manifest_sha256: Option<String>,
    #[serde(default)]
    pub legacy_compat: bool,
    pub dem_source: String,
    pub dem_resolution_m: u32,
    pub coverage_bbox: CoverageBbox,
    pub tile_deg: f64,
    pub basins: Vec<BasinFlowBasin>,
    pub reaches: Vec<BasinFlowReach>,
    pub tile_index: BTreeMap<String, Vec<TileReachEntry>>,
}

/// Input bundle describing one extracted watershed to merge into a [`BasinFlowGraph`].
pub struct BasinExtractionInput<'a> {
    pub basin_id: String,
    pub basin_name: String,
    pub network: &'a ExtractedRiverNetwork,
    pub terrain: &'a TerrainGrid,
    pub geo: GridGeoTransform,
    pub catchment_mask: Option<&'a [bool]>,
    pub gauges: &'a [GaugeDescriptor],
    pub gauge_overrides: &'a [GaugeSnapOverride],
    pub max_gauge_snap_m: f64,
    /// Optional reach names keyed by `ExtractedBranch::id`.
    pub reach_names: &'a HashMap<String, String>,
    /// Branch IDs containing major dams/reservoirs (propagated downstream within the basin).
    pub dam_branch_ids: &'a HashSet<String>,
    pub tidal_elev_threshold_m: f64,
}

/// Global builder configuration for [`build_basin_flow_graph`].
#[derive(Debug, Clone)]
pub struct BasinFlowGraphBuildConfig {
    pub generated_utc: String,
    pub dem_source: String,
    pub dem_resolution_m: u32,
    pub tile_deg: f64,
    pub max_rain_samples_per_reach: usize,
}

impl Default for BasinFlowGraphBuildConfig {
    fn default() -> Self {
        Self {
            generated_utc: "1970-01-01T00:00:00Z".to_owned(),
            dem_source: "DEM".to_owned(),
            dem_resolution_m: 30,
            tile_deg: DEFAULT_TILE_DEG,
            max_rain_samples_per_reach: 6,
        }
    }
}

/// Builds a compact, region-agnostic [`BasinFlowGraph`] from one or more extracted river networks.
pub fn build_basin_flow_graph(
    inputs: &[BasinExtractionInput<'_>],
    cfg: &BasinFlowGraphBuildConfig,
) -> BasinFlowGraph {
    let tile_deg = if cfg.tile_deg.is_finite() && cfg.tile_deg > 0.0 {
        cfg.tile_deg
    } else {
        DEFAULT_TILE_DEG
    };
    let max_samples = cfg.max_rain_samples_per_reach.clamp(1, 16);

    let mut coverage_bbox = CoverageBbox {
        south: f64::INFINITY,
        west: f64::INFINITY,
        north: f64::NEG_INFINITY,
        east: f64::NEG_INFINITY,
    };
    let mut basins = Vec::with_capacity(inputs.len());
    let mut reaches = Vec::new();
    // Map tile_key -> (reach_id, basin_id) -> (sum_lat, sum_lon, count, min_lat, max_lat, min_lon, max_lon)
    let mut raw_tiles: BTreeMap<
        String,
        HashMap<(String, String), (f64, f64, usize, f64, f64, f64, f64)>,
    > = BTreeMap::new();

    for input in inputs {
        let net = input.network;
        let terrain = input.terrain;
        let grid = terrain.grid();
        let cols = grid.columns;
        let cell_area_km2 = (grid.dx_m * grid.dy_m) / 1.0e6;

        // 1. Match gauges and apply audited confluence overrides.
        let mut gauge_matches = match_gauges_to_catchment_network(
            input.gauges,
            net,
            terrain,
            Some(&input.basin_id),
            input.catchment_mask,
            input.max_gauge_snap_m,
        );
        apply_gauge_snap_overrides(
            &mut gauge_matches,
            input.gauges,
            input.gauge_overrides,
            net,
            terrain,
        );
        let gauge_by_id: HashMap<&str, &GaugeDescriptor> =
            input.gauges.iter().map(|g| (g.id.as_str(), g)).collect();

        // 2. Propagate dam regulation downstream along the branch DAG.
        let mut dam_flags = vec![false; net.branches.len()];
        for (idx, br) in net.branches.iter().enumerate() {
            if input.dam_branch_ids.contains(&br.id) {
                let mut cur = Some(idx);
                let mut steps = 0usize;
                while let Some(bi) = cur {
                    if dam_flags[bi] || steps > net.branches.len() {
                        break;
                    }
                    dam_flags[bi] = true;
                    cur = net.branches[bi].downstream_branch;
                    steps += 1;
                }
            }
        }

        // 3. Assign globally unique reach IDs scoped by basin_id.
        let reach_ids: Vec<String> = net
            .branches
            .iter()
            .map(|b| format!("{}:{}", input.basin_id, b.id))
            .collect();

        // 4. Accumulate subcatchment cell tiles and basin bbox.
        let mut basin_bbox = CoverageBbox {
            south: f64::INFINITY,
            west: f64::INFINITY,
            north: f64::NEG_INFINITY,
            east: f64::NEG_INFINITY,
        };
        let mut local_cells_per_branch: Vec<usize> = vec![0; net.branches.len()];
        for (cell_idx, slot) in net.cell_to_branch.iter().enumerate() {
            let Some((b_idx, _)) = slot else {
                continue;
            };
            local_cells_per_branch[*b_idx] += 1;
            let row = cell_idx / cols;
            let col = cell_idx % cols;
            let (lat, lon) = input.geo.cell_center_lat_lon(col, row);
            basin_bbox.expand(lat, lon);
            coverage_bbox.expand(lat, lon);
            let tk = tile_key(lat, lon, tile_deg);
            let entry = raw_tiles
                .entry(tk)
                .or_default()
                .entry((reach_ids[*b_idx].clone(), input.basin_id.clone()))
                .or_insert((
                    0.0,
                    0.0,
                    0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                ));
            entry.0 += lat;
            entry.1 += lon;
            entry.2 += 1;
            entry.3 = entry.3.min(lat);
            entry.4 = entry.4.max(lat);
            entry.5 = entry.5.min(lon);
            entry.6 = entry.6.max(lon);
        }

        // 5. Build BasinFlowReach per branch.
        let mut outlet_lat = 0.0;
        let mut outlet_lon = 0.0;
        let mut best_outlet_area_km2 = -1.0f64;
        let mut basin_area_km2 = 0.0f64;

        for (b_idx, br) in net.branches.iter().enumerate() {
            if br.cells.is_empty() {
                continue;
            }
            let first = &br.cells[0];
            let last = br.cells.last().expect("non-empty branch");
            let head_elev_m = net
                .filled_elevation_m
                .get(first.grid_cell)
                .and_then(|v| *v)
                .unwrap_or(first.floodplain_elevation_m);
            let tail_elev_m = net
                .filled_elevation_m
                .get(last.grid_cell)
                .and_then(|v| *v)
                .unwrap_or(last.floodplain_elevation_m)
                .min(head_elev_m);
            let dist_km = ((last.distance_from_headwater_m - first.distance_from_headwater_m)
                .max(0.0))
                / 1000.0;
            let mean_slope = if dist_km > 1e-6 {
                ((head_elev_m - tail_elev_m) / (dist_km * 1000.0)).max(0.0)
            } else {
                0.0
            };
            let upstream_area_km2 = last.contributing_area_m2 / 1.0e6;
            let local_area_km2 = (local_cells_per_branch[b_idx] as f64) * cell_area_km2;
            basin_area_km2 = basin_area_km2.max(upstream_area_km2);

            let (tail_lat, tail_lon) = input.geo.cell_center_lat_lon(last.column, last.row);
            if br.downstream_branch.is_none() && upstream_area_km2 > best_outlet_area_km2 {
                best_outlet_area_km2 = upstream_area_km2;
                outlet_lat = tail_lat;
                outlet_lon = tail_lon;
            }

            let (downstream_reach_id, confluence_lat, confluence_lon, confluence_label) =
                match br.downstream_branch {
                    Some(ds_idx) if ds_idx < net.branches.len() => {
                        let ds_br = &net.branches[ds_idx];
                        let ds_name = input
                            .reach_names
                            .get(&ds_br.id)
                            .cloned()
                            .unwrap_or_else(|| ds_br.id.clone());
                        let (clat, clon) = br
                            .confluence_cell
                            .and_then(|ci| ds_br.cells.get(ci))
                            .map(|c| input.geo.cell_center_lat_lon(c.column, c.row))
                            .unwrap_or((tail_lat, tail_lon));
                        (
                            Some(reach_ids[ds_idx].clone()),
                            Some(clat),
                            Some(clon),
                            Some(format!("Confluence with {ds_name}")),
                        )
                    }
                    _ => (None, None, None, None),
                };

            let rain_sample_points = sample_reach_rain_points(br, &input.geo, max_samples);

            // Attach snapped gauges ordered downstream along the reach.
            let mut branch_gauges: Vec<BasinFlowGauge> = gauge_matches
                .iter()
                .filter(|m| m.branch_index == Some(b_idx) && m.quality != MatchQuality::Unmatched)
                .filter_map(|m| {
                    let g = gauge_by_id.get(m.gauge_id.as_str())?;
                    let c_idx = m.cell_index?;
                    let cell = br.cells.get(c_idx)?;
                    let (glat, glon) = input.geo.cell_center_lat_lon(cell.column, cell.row);
                    let dist_from_head = ((cell.distance_from_headwater_m
                        - first.distance_from_headwater_m)
                        .max(0.0))
                        / 1000.0;
                    Some(BasinFlowGauge {
                        station_id: g.id.clone(),
                        name: g.name.clone(),
                        lat: glat,
                        lon: glon,
                        dist_from_reach_head_km: round3(dist_from_head),
                        snap_distance_km: round3(m.distance_m / 1000.0),
                        match_quality: m.quality,
                    })
                })
                .collect();
            branch_gauges.sort_by(|a, b| {
                a.dist_from_reach_head_km
                    .total_cmp(&b.dist_from_reach_head_km)
            });

            let reach_name = input
                .reach_names
                .get(&br.id)
                .cloned()
                .unwrap_or_else(|| br.id.clone());

            reaches.push(BasinFlowReach {
                reach_id: reach_ids[b_idx].clone(),
                basin_id: input.basin_id.clone(),
                subbasin_id: None,
                name: reach_name,
                strahler_order: br.strahler_order,
                downstream_reach_id,
                terminal_kind: None,
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: confluence_lat.map(round5),
                confluence_lon: confluence_lon.map(round5),
                confluence_label,
                dem_d8_distance_km: round3(dist_km),
                chainage_start_m: None,
                chainage_end_m: None,
                head_elev_m: round2(head_elev_m),
                tail_elev_m: round2(tail_elev_m),
                mean_slope: (mean_slope * 1.0e6).round() / 1.0e6,
                local_area_km2: round2(local_area_km2),
                upstream_area_km2: round2(upstream_area_km2),
                catchment_area_source: None,
                regulated_by_dam: dam_flags[b_idx],
                tidal_backwater_zone: tail_elev_m <= input.tidal_elev_threshold_m,
                rain_sample_points,
                rain_cell_weights: Vec::new(),
                gauges: branch_gauges,
                travel_window_h: None,
            });
        }

        if basin_bbox.south.is_finite() {
            basins.push(BasinFlowBasin {
                basin_id: input.basin_id.clone(),
                name: input.basin_name.clone(),
                outlet_lat: round5(outlet_lat),
                outlet_lon: round5(outlet_lon),
                area_km2: round2(basin_area_km2),
                bbox: [
                    round5(basin_bbox.west),
                    round5(basin_bbox.south),
                    round5(basin_bbox.east),
                    round5(basin_bbox.north),
                ],
            });
        }
    }

    if !coverage_bbox.south.is_finite() {
        coverage_bbox = CoverageBbox {
            south: 0.0,
            west: 0.0,
            north: 0.0,
            east: 0.0,
        };
    }

    // 6. Finalize tile_index with watershed-divide boundary distance and nearest cross-basin alternative.
    #[allow(clippy::type_complexity)]
    let tile_centroids: BTreeMap<
        String,
        Vec<(String, String, f64, f64, usize, f64, f64, f64, f64)>,
    > = raw_tiles
        .into_iter()
        .map(|(tk, map)| {
            let mut list: Vec<(String, String, f64, f64, usize, f64, f64, f64, f64)> = map
                .into_iter()
                .map(|((rid, bid), (slat, slon, cnt, min_la, max_la, min_lo, max_lo))| {
                    (
                        rid,
                        bid,
                        slat / cnt as f64,
                        slon / cnt as f64,
                        cnt,
                        min_la,
                        max_la,
                        min_lo,
                        max_lo,
                    )
                })
                .collect();
            // Sort by descending cell count (dominant reach first), deterministic tie-break.
            list.sort_by(|a, b| b.4.cmp(&a.4).then_with(|| a.0.cmp(&b.0)));
            (tk, list)
        })
        .collect();

    let mut tile_index: BTreeMap<String, Vec<TileReachEntry>> = BTreeMap::new();
    for (tk, entries) in &tile_centroids {
        let Some((ti, tj)) = parse_tile_key(tk) else {
            continue;
        };
        let mut out_entries = Vec::with_capacity(entries.len());
        for (rid, bid, rlat, rlon, _, min_la, max_la, min_lo, max_lo) in entries {
            let mut best_alt: Option<(f64, String, String)> = None;
            for di in -1..=1 {
                for dj in -1..=1 {
                    let nkey = format!("{}_{}", ti + di, tj + dj);
                    let Some(neighbors) = tile_centroids.get(&nkey) else {
                        continue;
                    };
                    for (n_rid, n_bid, _, _, _, n_min_la, n_max_la, n_min_lo, n_max_lo) in neighbors
                    {
                        if n_bid == bid {
                            continue;
                        }
                        let d_km = bbox_gap_km(
                            *min_la, *max_la, *min_lo, *max_lo, *n_min_la, *n_max_la, *n_min_lo,
                            *n_max_lo,
                        );
                        if d_km <= 10.0 {
                            let replace = match &best_alt {
                                None => true,
                                Some((best_d, _, _)) => d_km < *best_d,
                            };
                            if replace {
                                best_alt = Some((d_km, n_rid.clone(), n_bid.clone()));
                            }
                        }
                    }
                }
            }
            let (divide_distance_km, alt_reach_id, alt_basin_id) = match best_alt {
                Some((d, ar, ab)) => (Some(round3(d)), Some(ar), Some(ab)),
                None => (None, None, None),
            };
            out_entries.push(TileReachEntry {
                reach_id: rid.clone(),
                basin_id: bid.clone(),
                rep_lat: round5(*rlat),
                rep_lon: round5(*rlon),
                divide_distance_km,
                alt_reach_id,
                alt_basin_id,
            });
        }
        tile_index.insert(tk.clone(), out_entries);
    }

    BasinFlowGraph {
        schema_version: BASIN_FLOW_GRAPH_SCHEMA_VERSION.to_owned(),
        generated_utc: cfg.generated_utc.clone(),
        graph_revision: None,
        terrain_revision: None,
        atlas_revision: None,
        manifest_sha256: None,
        legacy_compat: true,
        dem_source: cfg.dem_source.clone(),
        dem_resolution_m: cfg.dem_resolution_m,
        coverage_bbox,
        tile_deg,
        basins,
        reaches,
        tile_index,
    }
}

/// Snap result for a `(lat, lon)` or `station_id` query against [`BasinFlowIndex`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasinSnapResult {
    pub basin_id: String,
    pub basin_name: String,
    #[serde(default)]
    pub subbasin_id: Option<String>,
    pub reach_id: String,
    pub reach_name: String,
    #[serde(default)]
    pub terminal_kind: Option<TerminalKind>,
    #[serde(default)]
    pub catchment_area_source: Option<String>,
    pub snap_distance_km: f64,
    pub divide_distance_km: Option<f64>,
    pub near_divide: bool,
    pub alternative_basin_id: Option<String>,
    pub alternative_basin_name: Option<String>,
    pub alternative_reach_id: Option<String>,
    pub alternative_reach_name: Option<String>,
}

/// One node in a traced downstream river chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownstreamChainNode {
    pub order: usize,
    pub reach_id: String,
    pub river_name: String,
    pub cumulative_dem_d8_km: f64,
    pub mean_slope: f64,
    pub regulated_by_dam: bool,
    pub tidal_backwater_zone: bool,
    #[serde(default)]
    pub terminal_kind: Option<TerminalKind>,
    pub confluence_label: Option<String>,
    pub gauges: Vec<BasinFlowGauge>,
    pub hydraulic_travel_window_h: Option<HydraulicTravelWindow>,
}

/// Complete trace output returned by [`BasinFlowIndex`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownstreamTraceResult {
    pub snap: BasinSnapResult,
    pub upstream_area_km2: f64,
    pub upstream_rain_samples: Vec<[f64; 3]>,
    pub downstream_chain: Vec<DownstreamChainNode>,
    pub constraints: Vec<String>,
}

/// Area-weighted upstream rainfall sampling summary excluding unmeasured-area reaches.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamRainAggregation {
    pub points: Vec<[f64; 3]>,
    pub measured_area_km2: f64,
    pub valid_area_coverage_frac: f64,
    pub used_unmeasured_fallback: bool,
}

/// Weather grid metadata for validating a [`CatchmentRainOperator`] against loaded raster frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeatherGridSpec {
    pub grid_id: String,
    #[serde(default)]
    pub crs: Option<String>,
    #[serde(default)]
    pub pixel_registration: Option<String>,
    pub cols: usize,
    pub rows: usize,
    /// `[min_lon, min_lat, max_lon, max_lat]` in WGS84 degrees.
    pub bounds_wgs84: [f64; 4],
    pub row_order: String,
    #[serde(default)]
    pub dx_deg: Option<f64>,
    #[serde(default)]
    pub dy_deg: Option<f64>,
    #[serde(default)]
    pub origin_lon: Option<f64>,
    #[serde(default)]
    pub origin_lat: Option<f64>,
    #[serde(default)]
    pub lon_wrap: Option<String>,
    #[serde(default)]
    pub accumulation_interval_min: Option<u32>,
}

/// Evaluation result returned by [`CatchmentRainOperator::evaluate_upstream_rain`].
#[derive(Debug, Clone, PartialEq)]
pub struct CsrRainEvaluation {
    pub mean_mm: Option<f64>,
    pub max_mm: Option<f64>,
    pub ownership_method: String,
    pub terrain_resolution_m: Option<u32>,
    pub mapped_reach_fraction: f64,
    pub terrain_area_fraction: f64,
    pub legacy_area_fraction: f64,
    pub outside_weather_domain_area_fraction: f64,
    pub missing_weather_area_fraction: f64,
    pub mapped_area_m2: f64,
    pub valid_area_m2: f64,
    pub weather_valid_area_fraction: Option<f64>,
    pub mapped_reaches: usize,
    pub total_reaches: usize,
}

/// Area-conservative sparse CSR catchment-to-weather-grid intersection operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentRainOperator {
    pub grid_id: String,
    pub cols: usize,
    pub rows: usize,
    /// `[min_lon, min_lat, max_lon, max_lat]` in WGS84 degrees.
    pub bounds_wgs84: [f64; 4],
    pub row_order: String,
    pub reach_ids: Vec<String>,
    pub row_offsets: Vec<usize>,
    pub weather_cell_ids: Vec<usize>,
    pub intersection_area_m2: Vec<f64>,
    pub catchment_area_m2: Vec<f64>,
    #[serde(default)]
    pub ownership_method: Vec<String>,
    #[serde(default)]
    pub terrain_resolution_m: Vec<u32>,
    #[serde(default)]
    pub covered_area_km2: Vec<f64>,
    #[serde(default)]
    pub outside_domain_area_km2: Vec<f64>,
    #[serde(skip)]
    reach_idx_by_id: HashMap<String, usize>,
}

impl CatchmentRainOperator {
    /// Returns the grid specification header for matching against loaded raster frames.
    pub fn grid_spec(&self) -> WeatherGridSpec {
        let dx = (self.bounds_wgs84[2] - self.bounds_wgs84[0]) / self.cols.max(1) as f64;
        let dy = (self.bounds_wgs84[3] - self.bounds_wgs84[1]) / self.rows.max(1) as f64;
        WeatherGridSpec {
            grid_id: self.grid_id.clone(),
            crs: Some("EPSG:4326".to_owned()),
            pixel_registration: Some("area".to_owned()),
            cols: self.cols,
            rows: self.rows,
            bounds_wgs84: self.bounds_wgs84,
            row_order: self.row_order.clone(),
            dx_deg: Some(dx),
            dy_deg: Some(dy),
            origin_lon: Some(self.bounds_wgs84[0]),
            origin_lat: Some(if self.row_order == "north_to_south" {
                self.bounds_wgs84[3]
            } else {
                self.bounds_wgs84[1]
            }),
            lon_wrap: None,
            accumulation_interval_min: None,
        }
    }

    /// Returns true if `(cols, rows, bounds_wgs84, row_order)` match this CSR operator
    /// within resolution-aware tolerance (`max(min(dx, dy) * 1e-3, 1e-6)` deg).
    pub fn matches_grid(
        &self,
        cols: usize,
        rows: usize,
        bounds_wgs84: [f64; 4],
        row_order: &str,
    ) -> bool {
        if self.cols != cols || self.rows != rows || self.row_order != row_order {
            return false;
        }
        let dx = (self.bounds_wgs84[2] - self.bounds_wgs84[0]).abs() / self.cols.max(1) as f64;
        let dy = (self.bounds_wgs84[3] - self.bounds_wgs84[1]).abs() / self.rows.max(1) as f64;
        let tol = (dx.min(dy) * 1e-3).max(1e-6);
        (0..4).all(|i| (self.bounds_wgs84[i] - bounds_wgs84[i]).abs() <= tol)
    }

    /// Builds the internal `reach_id -> row` lookup map for `O(1)` queries.
    pub fn build_index(&mut self) {
        self.reach_idx_by_id.clear();
        self.reach_idx_by_id.reserve(self.reach_ids.len());
        for (i, id) in self.reach_ids.iter().enumerate() {
            self.reach_idx_by_id.insert(id.clone(), i);
        }
    }

    /// Validates CSR shape, cell bounds, monotonicity, finiteness, and area conservation.
    pub fn validate(&self) -> Result<(), String> {
        if self.cols == 0 || self.rows == 0 {
            return Err(format!(
                "invalid grid dims {}x{} for {}",
                self.cols, self.rows, self.grid_id
            ));
        }
        let n_cells = self
            .cols
            .checked_mul(self.rows)
            .ok_or_else(|| format!("grid dims overflow for {}", self.grid_id))?;
        let n_reaches = self.reach_ids.len();
        if self.row_offsets.len() != n_reaches + 1 {
            return Err(format!(
                "row_offsets len {} != reach_ids len + 1 ({}) for {}",
                self.row_offsets.len(),
                n_reaches + 1,
                self.grid_id
            ));
        }
        if self.catchment_area_m2.len() != n_reaches {
            return Err(format!(
                "catchment_area_m2 len {} != reach_ids len {} for {}",
                self.catchment_area_m2.len(),
                n_reaches,
                self.grid_id
            ));
        }
        if self.weather_cell_ids.len() != self.intersection_area_m2.len() {
            return Err(format!(
                "weather_cell_ids len {} != intersection_area_m2 len {} for {}",
                self.weather_cell_ids.len(),
                self.intersection_area_m2.len(),
                self.grid_id
            ));
        }
        if self.row_offsets[0] != 0 || *self.row_offsets.last().unwrap() != self.weather_cell_ids.len()
        {
            return Err(format!("invalid row_offsets endpoints for {}", self.grid_id));
        }
        for (r, win) in self.row_offsets.windows(2).enumerate() {
            if win[1] < win[0] {
                return Err(format!(
                    "non-monotonic row_offsets at row {r} for {}",
                    self.grid_id
                ));
            }
            let c_area = self.catchment_area_m2[r];
            if !c_area.is_finite() || c_area < 0.0 {
                return Err(format!(
                    "invalid catchment_area_m2 {c_area} at row {r} for {}",
                    self.grid_id
                ));
            }
            let mut sum_a = 0.0_f64;
            for idx in win[0]..win[1] {
                let cid = self.weather_cell_ids[idx];
                if cid >= n_cells {
                    return Err(format!(
                        "weather_cell_id {cid} >= {n_cells} at row {r} for {}",
                        self.grid_id
                    ));
                }
                let a = self.intersection_area_m2[idx];
                if !a.is_finite() || a < 0.0 {
                    return Err(format!(
                        "invalid intersection_area_m2 {a} at idx {idx} for {}",
                        self.grid_id
                    ));
                }
                sum_a += a;
            }
            if c_area > 0.0 && sum_a > c_area * 1.001 + 1e-6 {
                return Err(format!(
                    "intersection area {sum_a} exceeds catchment_area_m2 {c_area} at row {r} for {}",
                    self.grid_id
                ));
            }
        }
        Ok(())
    }

    /// Evaluates area-weighted precipitation over `reach_ids`, excluding missing/invalid
    /// weather cells (`None`, non-finite, or negative sentinel) from both numerator and denominator.
    pub fn evaluate_upstream_rain(
        &self,
        reach_ids: &[&str],
        weather_values: &[Option<f64>],
    ) -> CsrRainEvaluation {
        let total_reaches = reach_ids.len();
        if total_reaches == 0 {
            return CsrRainEvaluation {
                mean_mm: None,
                max_mm: None,
                ownership_method: "unknown".to_owned(),
                terrain_resolution_m: None,
                mapped_reach_fraction: 0.0,
                terrain_area_fraction: 0.0,
                legacy_area_fraction: 0.0,
                outside_weather_domain_area_fraction: 0.0,
                missing_weather_area_fraction: 0.0,
                mapped_area_m2: 0.0,
                valid_area_m2: 0.0,
                weather_valid_area_fraction: None,
                mapped_reaches: 0,
                total_reaches: 0,
            };
        }
        let mut mapped_reaches = 0usize;
        let mut mapped_area_m2 = 0.0_f64;
        let mut terrain_area_m2 = 0.0_f64;
        let mut legacy_area_m2 = 0.0_f64;
        let mut outside_domain_m2 = 0.0_f64;
        let mut total_inter_area_m2 = 0.0_f64;
        let mut valid_area_m2 = 0.0_f64;
        let mut weighted_rain = 0.0_f64;
        let mut max_mm: Option<f64> = None;
        let mut terrain_res_m: Option<u32> = None;

        for &rid in reach_ids {
            let row_opt = if !self.reach_idx_by_id.is_empty() {
                self.reach_idx_by_id.get(rid).copied()
            } else {
                self.reach_ids.iter().position(|x| x == rid)
            };
            let Some(row) = row_opt else {
                continue;
            };
            let s = self.row_offsets[row];
            let e = self.row_offsets[row + 1];
            let c_area = self.catchment_area_m2[row];
            let out_km2 = self
                .outside_domain_area_km2
                .get(row)
                .copied()
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(0.0);
            if c_area <= 0.0 {
                continue;
            }
            // Preserve entirely out-of-domain rows so outside_weather_domain_area_fraction stays honest.
            if e <= s {
                if out_km2 > 0.0 {
                    mapped_reaches += 1;
                    mapped_area_m2 += c_area;
                    outside_domain_m2 += out_km2 * 1.0e6;
                }
                continue;
            }
            mapped_reaches += 1;
            mapped_area_m2 += c_area;
            let om = self
                .ownership_method
                .get(row)
                .map(String::as_str)
                .unwrap_or("legacy_partition");
            if om == "fabdem_d8" {
                terrain_area_m2 += c_area;
                if let Some(&res) = self.terrain_resolution_m.get(row)
                    && res > 0
                {
                    terrain_res_m = Some(terrain_res_m.map_or(res, |cur| cur.max(res)));
                }
            } else if om == "legacy_partition" {
                legacy_area_m2 += c_area;
            }
            outside_domain_m2 += out_km2 * 1.0e6;
            for idx in s..e {
                let cid = self.weather_cell_ids[idx];
                let a = self.intersection_area_m2[idx];
                if !a.is_finite() || a <= 0.0 {
                    continue;
                }
                total_inter_area_m2 += a;
                if let Some(Some(p)) = weather_values.get(cid)
                    && p.is_finite()
                    && *p >= 0.0
                {
                    valid_area_m2 += a;
                    weighted_rain += a * p;
                    max_mm = Some(max_mm.map_or(*p, |m| m.max(*p)));
                }
            }
        }

        let mean_mm = if valid_area_m2 > 0.0 {
            Some(weighted_rain / valid_area_m2)
        } else {
            None
        };
        let weather_valid_area_fraction = if total_inter_area_m2 > 0.0 {
            Some((valid_area_m2 / total_inter_area_m2).clamp(0.0, 1.0))
        } else {
            None
        };
        let terrain_area_fraction = if mapped_area_m2 > 0.0 {
            (terrain_area_m2 / mapped_area_m2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let legacy_area_fraction = if mapped_area_m2 > 0.0 {
            (legacy_area_m2 / mapped_area_m2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let outside_weather_domain_area_fraction = if mapped_area_m2 > 0.0 {
            (outside_domain_m2 / mapped_area_m2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let missing_weather_area_fraction = if total_inter_area_m2 > 0.0 {
            ((total_inter_area_m2 - valid_area_m2).max(0.0) / total_inter_area_m2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ownership_method = if terrain_area_m2 > 0.0 && legacy_area_m2 > 0.0 {
            "mixed"
        } else if terrain_area_m2 > 0.0 {
            "fabdem_d8"
        } else if legacy_area_m2 > 0.0 {
            "legacy_partition"
        } else {
            "unknown"
        }
        .to_owned();
        CsrRainEvaluation {
            mean_mm,
            max_mm,
            ownership_method,
            terrain_resolution_m: terrain_res_m,
            mapped_reach_fraction: mapped_reaches as f64 / total_reaches as f64,
            terrain_area_fraction,
            legacy_area_fraction,
            outside_weather_domain_area_fraction,
            missing_weather_area_fraction,
            mapped_area_m2,
            valid_area_m2,
            weather_valid_area_fraction,
            mapped_reaches,
            total_reaches,
        }
    }
}

/// Complete serializable `arus.catchment_rain_csr.v1` artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatchmentRainCsrFile {
    pub schema_version: String,
    #[serde(default)]
    pub atlas_revision: String,
    #[serde(default)]
    pub graph_revision: Option<String>,
    #[serde(default)]
    pub terrain_revision: Option<String>,
    #[serde(default)]
    pub manifest_sha256: Option<String>,
    #[serde(default)]
    pub legacy_compat: bool,
    pub grids: HashMap<String, CatchmentRainOperator>,
}

impl CatchmentRainCsrFile {
    /// Parses, validates, and indexes a `catchment-rain-weights.csr.json` buffer.
    pub fn from_json_slice(raw: &[u8]) -> Result<Self, String> {
        let mut parsed: Self = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        for op in parsed.grids.values_mut() {
            op.validate()?;
            op.build_index();
        }
        Ok(parsed)
    }

    /// Strictly checks whether this CSR artifact matches the loaded `BasinFlowGraph` revisions.
    /// Omitted revisions are rejected unless `legacy_compat` is enabled on either side.
    pub fn validate_against_graph(&self, graph: &BasinFlowGraph) -> Result<(), String> {
        let allow_missing = self.legacy_compat || graph.legacy_compat;
        match (self.graph_revision.as_deref(), graph.graph_revision.as_deref()) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("CSR graph_revision mismatch: csr={a}, graph={b}"));
            }
            (Some(_), Some(_)) => {}
            _ if allow_missing => {}
            (a, b) => {
                return Err(format!(
                    "CSR graph_revision missing without legacy_compat: csr={a:?}, graph={b:?}"
                ));
            }
        }
        match (
            self.terrain_revision.as_deref(),
            graph.terrain_revision.as_deref(),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("CSR terrain_revision mismatch: csr={a}, graph={b}"));
            }
            (Some(_), Some(_)) => {}
            _ if allow_missing => {}
            (a, b) => {
                return Err(format!(
                    "CSR terrain_revision missing without legacy_compat: csr={a:?}, graph={b:?}"
                ));
            }
        }
        match (
            if self.atlas_revision.is_empty() {
                None
            } else {
                Some(self.atlas_revision.as_str())
            },
            graph.atlas_revision.as_deref(),
        ) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("CSR atlas_revision mismatch: csr={a}, graph={b}"));
            }
            (Some(_), Some(_)) => {}
            _ if allow_missing => {}
            (a, b) => {
                return Err(format!(
                    "CSR atlas_revision missing without legacy_compat: csr={a:?}, graph={b:?}"
                ));
            }
        }
        if let (Some(a), Some(b)) = (
            self.manifest_sha256.as_deref(),
            graph.manifest_sha256.as_deref(),
        ) && a != b
        {
            return Err(format!("CSR manifest_sha256 mismatch: csr={a}, graph={b}"));
        }
        Ok(())
    }
}

/// Fast in-memory query index built once from [`BasinFlowGraph`] and cached in `ApiState`.
#[derive(Debug, Clone)]
pub struct BasinFlowIndex {
    graph: BasinFlowGraph,
    basin_by_id: HashMap<String, usize>,
    reach_by_id: HashMap<String, usize>,
    reaches_by_atlas_parent: HashMap<String, Vec<usize>>,
    upstream_reaches: HashMap<String, Vec<usize>>,
    station_to_reach: HashMap<String, (usize, usize)>,
    reach_len_m: Vec<f64>,
    dist_to_terminal_from_start_m: Vec<f64>,
    dist_to_ocean_from_start_m: Vec<Option<f64>>,
    is_true_junction_at_end: Vec<bool>,
    dist_to_next_junction_from_start_m: Vec<Option<f64>>,
    terminal_kind_by_reach: Vec<Option<TerminalKind>>,
    terminal_confidence_by_reach: Vec<Option<String>>,
    graph_terminal_by_reach: Vec<Option<GraphTerminal>>,
    drainage_destination_by_reach: Vec<Option<DrainageDestination>>,
    hydraulic_boundary_by_reach: Vec<Option<HydraulicBoundary>>,
    terminal_evidence_by_reach: Vec<Option<String>>,
}

impl BasinFlowIndex {
    pub fn from_graph(mut graph: BasinFlowGraph) -> Self {
        if !graph.tile_deg.is_finite() || graph.tile_deg <= 0.0 {
            graph.tile_deg = DEFAULT_TILE_DEG;
        }
        let mut basin_by_id = HashMap::with_capacity(graph.basins.len());
        for (i, b) in graph.basins.iter().enumerate() {
            basin_by_id.insert(b.basin_id.clone(), i);
        }
        let mut reach_by_id = HashMap::with_capacity(graph.reaches.len());
        let mut reaches_by_atlas_parent: HashMap<String, Vec<usize>> = HashMap::new();
        let mut upstream_reaches: HashMap<String, Vec<usize>> = HashMap::new();
        let mut station_to_reach = HashMap::new();
        for (i, r) in graph.reaches.iter().enumerate() {
            reach_by_id.insert(r.reach_id.clone(), i);
            if r.reach_id.starts_with("atlas:") {
                let parent = r
                    .reach_id
                    .split_once('#')
                    .map(|(p, _)| p)
                    .unwrap_or(r.reach_id.as_str());
                reaches_by_atlas_parent
                    .entry(parent.to_owned())
                    .or_default()
                    .push(i);
            }
            if let Some(ds) = &r.downstream_reach_id {
                upstream_reaches.entry(ds.clone()).or_default().push(i);
            }
            for (gi, g) in r.gauges.iter().enumerate() {
                station_to_reach.insert(g.station_id.clone(), (i, gi));
            }
        }
        // Sort segmented Atlas parent reaches by chainage_start_m for binary search.
        for segs in reaches_by_atlas_parent.values_mut() {
            segs.sort_by(|&a, &b| {
                let sa = graph.reaches[a].chainage_start_m.unwrap_or(f64::INFINITY);
                let sb = graph.reaches[b].chainage_start_m.unwrap_or(f64::INFINITY);
                sa.total_cmp(&sb).then_with(|| a.cmp(&b))
            });
        }
        // Precompute exact reach lengths and reverse-topological max_nodes-invariant distances.
        let n = graph.reaches.len();
        let reach_len_m: Vec<f64> = graph
            .reaches
            .iter()
            .map(|r| {
                if let (Some(cs), Some(ce)) = (r.chainage_start_m, r.chainage_end_m)
                    && cs.is_finite()
                    && ce.is_finite()
                    && ce > cs
                {
                    ce - cs
                } else {
                    (r.dem_d8_distance_km * 1000.0).max(0.0)
                }
            })
            .collect();
        let ds_idx: Vec<Option<usize>> = graph
            .reaches
            .iter()
            .map(|r| {
                r.downstream_reach_id
                    .as_deref()
                    .and_then(|id| reach_by_id.get(id).copied())
            })
            .collect();
        let mut in_degree = vec![0usize; n];
        let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (i, &ds) in ds_idx.iter().enumerate() {
            if let Some(d) = ds {
                in_degree[d] += 1;
                rev_adj[d].push(i);
            }
        }
        let is_true_junction_at_end: Vec<bool> = ds_idx
            .iter()
            .map(|ds| ds.is_some_and(|d| in_degree[d] > 1))
            .collect();

        let mut dist_to_terminal_from_start_m = reach_len_m.clone();
        let mut dist_to_ocean_from_start_m: Vec<Option<f64>> = vec![None; n];
        let mut dist_to_next_junction_from_start_m: Vec<Option<f64>> = vec![None; n];
        let mut terminal_kind_by_reach: Vec<Option<TerminalKind>> = vec![None; n];
        let mut terminal_confidence_by_reach: Vec<Option<String>> = vec![None; n];
        let mut graph_terminal_by_reach: Vec<Option<GraphTerminal>> = vec![None; n];
        let mut drainage_destination_by_reach: Vec<Option<DrainageDestination>> = vec![None; n];
        let mut hydraulic_boundary_by_reach: Vec<Option<HydraulicBoundary>> = vec![None; n];
        let mut terminal_evidence_by_reach: Vec<Option<String>> = vec![None; n];
        let mut visited = vec![false; n];
        let mut queue = VecDeque::new();
        for i in 0..n {
            if ds_idx[i].is_none() {
                let r = &graph.reaches[i];
                visited[i] = true;
                dist_to_terminal_from_start_m[i] = reach_len_m[i];
                terminal_kind_by_reach[i] = r.terminal_kind;
                terminal_confidence_by_reach[i] = r.terminal_confidence.clone();
                graph_terminal_by_reach[i] = r.graph_terminal;
                drainage_destination_by_reach[i] = r.drainage_destination;
                // Safety invariant: disconnected inland terminal NEVER receives tidal_stage.
                hydraulic_boundary_by_reach[i] = match (r.graph_terminal, r.hydraulic_boundary) {
                    (Some(GraphTerminal::Disconnected), Some(HydraulicBoundary::TidalStage)) => {
                        Some(HydraulicBoundary::Unresolved)
                    }
                    (_, hb) => hb,
                };
                terminal_evidence_by_reach[i] = r.terminal_evidence.clone();
                if r.terminal_kind == Some(TerminalKind::OceanOutlet) {
                    dist_to_ocean_from_start_m[i] = Some(reach_len_m[i]);
                }
                dist_to_next_junction_from_start_m[i] = None;
                queue.push_back(i);
            }
        }
        while let Some(d) = queue.pop_front() {
            for &u in &rev_adj[d] {
                if visited[u] {
                    continue;
                }
                visited[u] = true;
                dist_to_terminal_from_start_m[u] =
                    reach_len_m[u] + dist_to_terminal_from_start_m[d];
                dist_to_ocean_from_start_m[u] =
                    dist_to_ocean_from_start_m[d].map(|od| reach_len_m[u] + od);
                terminal_kind_by_reach[u] = terminal_kind_by_reach[d];
                terminal_confidence_by_reach[u] = terminal_confidence_by_reach[d].clone();
                graph_terminal_by_reach[u] = graph_terminal_by_reach[d];
                drainage_destination_by_reach[u] = drainage_destination_by_reach[d];
                hydraulic_boundary_by_reach[u] = hydraulic_boundary_by_reach[d];
                terminal_evidence_by_reach[u] = terminal_evidence_by_reach[d].clone();
                dist_to_next_junction_from_start_m[u] = if is_true_junction_at_end[u] {
                    Some(reach_len_m[u])
                } else {
                    dist_to_next_junction_from_start_m[d].map(|jd| reach_len_m[u] + jd)
                };
                queue.push_back(u);
            }
        }
        Self {
            graph,
            basin_by_id,
            reach_by_id,
            reaches_by_atlas_parent,
            upstream_reaches,
            station_to_reach,
            reach_len_m,
            dist_to_terminal_from_start_m,
            dist_to_ocean_from_start_m,
            is_true_junction_at_end,
            dist_to_next_junction_from_start_m,
            terminal_kind_by_reach,
            terminal_confidence_by_reach,
            graph_terminal_by_reach,
            drainage_destination_by_reach,
            hydraulic_boundary_by_reach,
            terminal_evidence_by_reach,
        }
    }

    pub fn graph(&self) -> &BasinFlowGraph {
        &self.graph
    }

    /// Returns the reach vector index for `reach_id` in `O(1)` time.
    pub fn reach_index_by_id(&self, reach_id: &str) -> Option<usize> {
        self.reach_by_id.get(reach_id).copied()
    }

    /// Length (m) of reach `idx`.
    pub fn reach_length_m(&self, idx: usize) -> f64 {
        self.reach_len_m.get(idx).copied().unwrap_or(0.0)
    }

    /// Precomputed distance (m) from the start of reach `idx` to its terminal reach.
    pub fn dist_to_terminal_from_start_m(&self, idx: usize) -> f64 {
        self.dist_to_terminal_from_start_m
            .get(idx)
            .copied()
            .unwrap_or(0.0)
    }

    /// Precomputed distance (m) from the start of reach `idx` to an `OceanOutlet` terminal.
    pub fn dist_to_ocean_from_start_m(&self, idx: usize) -> Option<f64> {
        self.dist_to_ocean_from_start_m.get(idx).copied().flatten()
    }

    /// True if the downstream node of reach `idx` is a real tributary confluence (`in_degree > 1`).
    pub fn is_true_junction_at_end(&self, idx: usize) -> bool {
        self.is_true_junction_at_end
            .get(idx)
            .copied()
            .unwrap_or(false)
    }

    /// Precomputed distance (m) from the start of reach `idx` to the next true confluence.
    pub fn dist_to_next_junction_from_start_m(&self, idx: usize) -> Option<f64> {
        self.dist_to_next_junction_from_start_m
            .get(idx)
            .copied()
            .flatten()
    }

    /// Precomputed `max_nodes`-invariant terminal kind for reach `idx`.
    pub fn terminal_kind_for_reach(&self, idx: usize) -> Option<TerminalKind> {
        self.terminal_kind_by_reach.get(idx).copied().flatten()
    }

    /// Precomputed `max_nodes`-invariant terminal confidence for reach `idx`.
    pub fn terminal_confidence_for_reach(&self, idx: usize) -> Option<&str> {
        self.terminal_confidence_by_reach
            .get(idx)
            .and_then(|o| o.as_deref())
    }

    pub fn graph_terminal_for_reach(&self, idx: usize) -> Option<GraphTerminal> {
        self.graph_terminal_by_reach.get(idx).copied().flatten()
    }

    pub fn drainage_destination_for_reach(&self, idx: usize) -> Option<DrainageDestination> {
        self.drainage_destination_by_reach
            .get(idx)
            .copied()
            .flatten()
    }

    pub fn hydraulic_boundary_for_reach(&self, idx: usize) -> Option<HydraulicBoundary> {
        self.hydraulic_boundary_by_reach.get(idx).copied().flatten()
    }

    pub fn terminal_evidence_for_reach(&self, idx: usize) -> Option<&str> {
        self.terminal_evidence_by_reach
            .get(idx)
            .and_then(|o| o.as_deref())
    }

    /// Validates topology integrity (rejects dangling `downstream_reach_id` refs and cycles).
    pub fn validate_topology(&self) -> Result<(), String> {
        let n = self.graph.reaches.len();
        let mut color = vec![0u8; n]; // 0=unvisited, 1=visiting, 2=done
        for i in 0..n {
            if let Some(ds) = self.graph.reaches[i].downstream_reach_id.as_deref()
                && !self.reach_by_id.contains_key(ds)
            {
                return Err(format!(
                    "dangling downstream_reach_id '{ds}' on reach '{}'",
                    self.graph.reaches[i].reach_id
                ));
            }
        }
        for start in 0..n {
            if color[start] != 0 {
                continue;
            }
            let mut path = Vec::new();
            let mut cur = Some(start);
            while let Some(u) = cur {
                if color[u] == 1 {
                    return Err(format!(
                        "directed cycle detected at reach '{}'",
                        self.graph.reaches[u].reach_id
                    ));
                }
                if color[u] == 2 {
                    break;
                }
                color[u] = 1;
                path.push(u);
                cur = self.graph.reaches[u]
                    .downstream_reach_id
                    .as_deref()
                    .and_then(|id| self.reach_by_id.get(id).copied());
            }
            for u in path {
                color[u] = 2;
            }
        }
        Ok(())
    }

    /// Collects all reach IDs in the upstream basin draining into `start_reach_idx` (inclusive).
    pub fn upstream_reach_ids(&self, start_reach_idx: usize) -> Vec<&str> {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(start_reach_idx);
        queue.push_back(start_reach_idx);
        let mut out = Vec::new();
        while let Some(idx) = queue.pop_front() {
            let r = &self.graph.reaches[idx];
            out.push(r.reach_id.as_str());
            if let Some(parents) = self.upstream_reaches.get(&r.reach_id) {
                for &p in parents {
                    if visited.insert(p) {
                        queue.push_back(p);
                    }
                }
            }
        }
        out
    }

    /// Returns all reach indices belonging to an Atlas parent key (e.g. `"atlas:3009"`),
    /// sorted by `chainage_start_m` when present.
    pub fn reach_indices_by_atlas_parent(&self, parent_id: &str) -> &[usize] {
        self.reaches_by_atlas_parent
            .get(parent_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Selects the sub-reach belonging to `parent_id` whose `[chainage_start_m, chainage_end_m]`
    /// interval contains `chainage_m` via binary search. Returns `None` if intervals are absent.
    pub fn reach_index_by_atlas_chainage(&self, parent_id: &str, chainage_m: f64) -> Option<usize> {
        if !chainage_m.is_finite() {
            return None;
        }
        let segs = self.reach_indices_by_atlas_parent(parent_id);
        if segs.is_empty() {
            return None;
        }
        if !segs.iter().all(|&idx| {
            let r = &self.graph.reaches[idx];
            r.chainage_start_m.is_some_and(f64::is_finite)
                && r.chainage_end_m.is_some_and(f64::is_finite)
        }) {
            return None;
        }
        let pos = segs.partition_point(|&idx| {
            self.graph.reaches[idx].chainage_start_m.unwrap_or(f64::INFINITY) <= chainage_m
        });
        if pos == 0 {
            return Some(segs[0]);
        }
        let cand = segs[pos - 1];
        let r = &self.graph.reaches[cand];
        if let (Some(cs), Some(ce)) = (r.chainage_start_m, r.chainage_end_m)
            && chainage_m >= cs - 1e-6
            && chainage_m <= ce + 1e-6
        {
            return Some(cand);
        }
        Some(cand)
    }

    /// Returns the display name for `basin_id` in `O(1)` time without allocating.
    pub fn basin_name_str<'a>(&'a self, basin_id: &'a str) -> &'a str {
        self.basin_by_id
            .get(basin_id)
            .map(|&i| self.graph.basins[i].name.as_str())
            .unwrap_or(basin_id)
    }

    /// Traces downstream from a WGS84 `(lat, lon)` coordinate. Returns `None` outside coverage.
    pub fn trace_from_lat_lon(
        &self,
        lat: f64,
        lon: f64,
        max_nodes: usize,
    ) -> Option<DownstreamTraceResult> {
        if !self.graph.coverage_bbox.contains(lat, lon) {
            return None;
        }
        let ti = (lat / self.graph.tile_deg).floor() as i64;
        let tj = (lon / self.graph.tile_deg).floor() as i64;

        let mut best: Option<(f64, &TileReachEntry)> = None;
        for di in -1..=1 {
            for dj in -1..=1 {
                let key = format!("{}_{}", ti + di, tj + dj);
                let Some(entries) = self.graph.tile_index.get(&key) else {
                    continue;
                };
                for e in entries {
                    let d = haversine_km(lat, lon, e.rep_lat, e.rep_lon);
                    let replace = match best {
                        None => true,
                        Some((best_d, _)) => d < best_d,
                    };
                    if replace {
                        best = Some((d, e));
                    }
                }
            }
        }

        let (snap_dist_km, entry) = best?;
        let start_idx = *self.reach_by_id.get(&entry.reach_id)?;
        let start_reach = &self.graph.reaches[start_idx];
        let basin_name = self.basin_name(&start_reach.basin_id);
        let near_divide = entry
            .divide_distance_km
            .is_some_and(|d| d < NEAR_DIVIDE_THRESHOLD_KM);
        let alt_basin_name = entry
            .alt_basin_id
            .as_deref()
            .map(|id| self.basin_name(id));
        let alt_reach_name = entry
            .alt_reach_id
            .as_deref()
            .and_then(|id| self.reach_by_id.get(id))
            .map(|&idx| self.graph.reaches[idx].name.clone());

        let snap = BasinSnapResult {
            basin_id: start_reach.basin_id.clone(),
            basin_name,
            subbasin_id: start_reach.subbasin_id.clone(),
            reach_id: start_reach.reach_id.clone(),
            reach_name: start_reach.name.clone(),
            terminal_kind: start_reach.terminal_kind,
            catchment_area_source: start_reach.catchment_area_source.clone(),
            snap_distance_km: round3(snap_dist_km),
            divide_distance_km: entry.divide_distance_km,
            near_divide,
            alternative_basin_id: entry.alt_basin_id.clone(),
            alternative_basin_name: alt_basin_name,
            alternative_reach_id: entry.alt_reach_id.clone(),
            alternative_reach_name: alt_reach_name,
        };

        Some(self.build_trace(start_idx, snap, max_nodes))
    }

    /// Traces downstream from a pre-snapped `station_id`. Returns `None` if unknown.
    pub fn trace_from_station_id(
        &self,
        station_id: &str,
        max_nodes: usize,
    ) -> Option<DownstreamTraceResult> {
        let &(reach_idx, gauge_idx) = self.station_to_reach.get(station_id)?;
        let reach = &self.graph.reaches[reach_idx];
        let gauge = &reach.gauges[gauge_idx];
        let snap = BasinSnapResult {
            basin_id: reach.basin_id.clone(),
            basin_name: self.basin_name(&reach.basin_id),
            subbasin_id: reach.subbasin_id.clone(),
            reach_id: reach.reach_id.clone(),
            reach_name: reach.name.clone(),
            terminal_kind: reach.terminal_kind,
            catchment_area_source: reach.catchment_area_source.clone(),
            snap_distance_km: gauge.snap_distance_km,
            divide_distance_km: None,
            near_divide: false,
            alternative_basin_id: None,
            alternative_basin_name: None,
            alternative_reach_id: None,
            alternative_reach_name: None,
        };
        Some(self.build_trace(reach_idx, snap, max_nodes))
    }

    /// Aggregates exact area-weighted rainfall sample points across `reach_id` and all upstream
    /// reaches. Excludes reaches with unknown or non-positive local area from measured weighting.
    pub fn upstream_rain_aggregation(&self, start_reach_idx: usize) -> UpstreamRainAggregation {
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(start_reach_idx);
        queue.push_back(start_reach_idx);

        let mut weighted_pts: Vec<[f64; 3]> = Vec::new();
        let mut fallback_pts: Vec<[f64; 3]> = Vec::new();
        let mut total_w = 0.0f64;
        let mut fallback_w = 0.0f64;
        let mut measured_area_km2 = 0.0f64;
        let mut measured_reaches = 0usize;
        let mut total_reaches = 0usize;

        while let Some(idx) = queue.pop_front() {
            let r = &self.graph.reaches[idx];
            total_reaches += 1;
            let pts = if !r.rain_cell_weights.is_empty() {
                &r.rain_cell_weights
            } else {
                &r.rain_sample_points
            };
            let is_measured = r.local_area_km2.is_finite()
                && r.local_area_km2 > 0.0
                && r.catchment_area_source.as_deref() != Some("unknown");
            if is_measured {
                measured_reaches += 1;
                measured_area_km2 += r.local_area_km2;
                let area_w = r.local_area_km2;
                let mut local_w_sum = 0.0f64;
                for &[_, _, w] in pts {
                    if w.is_finite() && w > 0.0 {
                        local_w_sum += w;
                    }
                }
                if local_w_sum > 0.0 {
                    for &[lat, lon, w] in pts {
                        if w.is_finite() && w > 0.0 {
                            let aw = area_w * (w / local_w_sum);
                            weighted_pts.push([lat, lon, aw]);
                            total_w += aw;
                        }
                    }
                }
            } else {
                for &[lat, lon, w] in pts {
                    if w.is_finite() && w > 0.0 {
                        fallback_pts.push([lat, lon, w]);
                        fallback_w += w;
                    }
                }
            }
            if let Some(parents) = self.upstream_reaches.get(&r.reach_id) {
                for &p in parents {
                    if visited.insert(p) {
                        queue.push_back(p);
                    }
                }
            }
        }

        let valid_area_coverage_frac = if total_reaches > 0 {
            measured_reaches as f64 / total_reaches as f64
        } else {
            0.0
        };

        if total_w > 0.0 {
            for pt in &mut weighted_pts {
                pt[2] /= total_w;
            }
            UpstreamRainAggregation {
                points: weighted_pts,
                measured_area_km2,
                valid_area_coverage_frac,
                used_unmeasured_fallback: false,
            }
        } else if fallback_w > 0.0 {
            for pt in &mut fallback_pts {
                pt[2] /= fallback_w;
            }
            UpstreamRainAggregation {
                points: fallback_pts,
                measured_area_km2: 0.0,
                valid_area_coverage_frac,
                used_unmeasured_fallback: true,
            }
        } else {
            UpstreamRainAggregation {
                points: Vec::new(),
                measured_area_km2,
                valid_area_coverage_frac,
                used_unmeasured_fallback: false,
            }
        }
    }

    /// Aggregates area-weighted rainfall sample points across `reach_id` and all upstream reaches.
    pub fn upstream_rain_sample_points(&self, start_reach_idx: usize) -> Vec<[f64; 3]> {
        self.upstream_rain_aggregation(start_reach_idx).points
    }

    fn build_trace(
        &self,
        start_idx: usize,
        snap: BasinSnapResult,
        max_nodes: usize,
    ) -> DownstreamTraceResult {
        let cap = max_nodes.clamp(1, 40);
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        let mut cur = Some(start_idx);
        let mut cum_km = 0.0f64;
        let mut any_dam = false;
        let mut any_tidal = false;

        while let Some(idx) = cur {
            if chain.len() >= cap || !visited.insert(idx) {
                break;
            }
            let r = &self.graph.reaches[idx];
            any_dam |= r.regulated_by_dam;
            any_tidal |= r.tidal_backwater_zone;
            chain.push(DownstreamChainNode {
                order: chain.len() + 1,
                reach_id: r.reach_id.clone(),
                river_name: r.name.clone(),
                cumulative_dem_d8_km: round3(cum_km),
                mean_slope: r.mean_slope,
                regulated_by_dam: r.regulated_by_dam,
                tidal_backwater_zone: r.tidal_backwater_zone,
                terminal_kind: r.terminal_kind,
                confluence_label: r.confluence_label.clone(),
                gauges: r.gauges.clone(),
                hydraulic_travel_window_h: if r.regulated_by_dam || r.tidal_backwater_zone {
                    None
                } else {
                    r.travel_window_h.clone()
                },
            });
            cum_km += r.dem_d8_distance_km;
            cur = r
                .downstream_reach_id
                .as_deref()
                .and_then(|id| self.reach_by_id.get(id).copied());
        }

        let mut constraints = Vec::new();
        if snap.near_divide {
            constraints.push("near_watershed_divide".to_owned());
        }
        if any_dam {
            constraints.push("regulated_by_dam".to_owned());
        }
        if any_tidal {
            constraints.push("tidal_backwater_zone".to_owned());
        }
        constraints.push("overbank_slowing_unmodeled".to_owned());

        let upstream_area_km2 = self.graph.reaches[start_idx].upstream_area_km2;
        let upstream_rain_samples = self.upstream_rain_sample_points(start_idx);

        DownstreamTraceResult {
            snap,
            upstream_area_km2,
            upstream_rain_samples,
            downstream_chain: chain,
            constraints,
        }
    }

    fn basin_name(&self, basin_id: &str) -> String {
        self.basin_by_id
            .get(basin_id)
            .map(|&i| self.graph.basins[i].name.clone())
            .unwrap_or_else(|| basin_id.to_owned())
    }
}

fn sample_reach_rain_points(
    br: &crate::reach_extract::ExtractedBranch,
    geo: &GridGeoTransform,
    max_samples: usize,
) -> Vec<[f64; 3]> {
    let n = br.cells.len();
    if n == 0 {
        return Vec::new();
    }
    let k = max_samples.min(n).max(1);
    let mut out = Vec::with_capacity(k);
    let w = 1.0 / k as f64;
    for i in 0..k {
        let idx = if k == 1 {
            n / 2
        } else {
            (i * (n - 1)) / (k - 1)
        };
        let c = &br.cells[idx];
        let (lat, lon) = geo.cell_center_lat_lon(c.column, c.row);
        out.push([round5(lat), round5(lon), round4(w)]);
    }
    // Normalize exact sum to 1.0 after rounding.
    let sum_w: f64 = out.iter().map(|p| p[2]).sum();
    if sum_w > 0.0 {
        let last = out.len() - 1;
        let prev_sum: f64 = out[..last].iter().map(|p| p[2]).sum();
        out[last][2] = round4((1.0 - prev_sum).max(0.0));
    }
    out
}

fn tile_key(lat: f64, lon: f64, tile_deg: f64) -> String {
    let ti = (lat / tile_deg).floor() as i64;
    let tj = (lon / tile_deg).floor() as i64;
    format!("{ti}_{tj}")
}

fn parse_tile_key(key: &str) -> Option<(i64, i64)> {
    let (a, b) = key.split_once('_')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const EARTH_R_KM: f64 = 6371.0;
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * EARTH_R_KM * a.sqrt().min(1.0).asin()
}

/// Minimum surface distance (km) between two axis-aligned lat/lon bounding boxes.
#[allow(clippy::too_many_arguments)]
fn bbox_gap_km(
    min_la1: f64,
    max_la1: f64,
    min_lo1: f64,
    max_lo1: f64,
    min_la2: f64,
    max_la2: f64,
    min_lo2: f64,
    max_lo2: f64,
) -> f64 {
    let mid_la = 0.5 * (0.5 * (min_la1 + max_la1) + 0.5 * (min_la2 + max_la2));
    let dla = if max_la1 < min_la2 {
        min_la2 - max_la1
    } else if max_la2 < min_la1 {
        min_la1 - max_la2
    } else {
        0.0
    };
    let dlo = if max_lo1 < min_lo2 {
        min_lo2 - max_lo1
    } else if max_lo2 < min_lo1 {
        min_lo1 - max_lo2
    } else {
        0.0
    };
    let dy_km = dla * 111.32;
    let dx_km = dlo * 111.32 * mid_la.to_radians().cos().abs();
    dx_km.hypot(dy_km)
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

fn round5(v: f64) -> f64 {
    (v * 100000.0).round() / 100000.0
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};

    use super::*;
    use crate::reach_extract::{HydraulicGeometryConfig, extract_river_network};

    fn make_y_basin() -> (TerrainGrid, ExtractedRiverNetwork, GridGeoTransform) {
        let cols = 12;
        let rows = 9;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let d = if c < 6 {
                    ((r as f64 - 2.0).abs()).min((r as f64 - 6.0).abs())
                } else {
                    (r as f64 - 4.0).abs()
                };
                // Slopes down to 1.5 m at the outlet so outlet triggers tidal_backwater_zone.
                let z = (30.0 - 2.5 * c as f64 + 3.0 * d).max(1.5);
                cells[r * cols + c] = Some(z);
            }
        }
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: cols,
                rows,
                dx_m: 1_000.0,
                dy_m: 1_000.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "y-basin",
            cells,
        )
        .unwrap();
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let net = extract_river_network(&terrain, &cfg).unwrap();
        let geo = GridGeoTransform {
            west_lon: 101.8,
            north_lat: 5.0,
            dlon_deg: 0.01,
            dlat_deg: 0.01,
        };
        (terrain, net, geo)
    }

    #[test]
    fn builds_graph_traces_downstream_propagates_dams_and_roundtrips_json() {
        let (terrain, net, geo) = make_y_basin();
        let first_branch_id = net.branches[0].id.clone();
        let mut dam_ids = HashSet::new();
        dam_ids.insert(first_branch_id.clone());
        let mut names = HashMap::new();
        names.insert(first_branch_id.clone(), "North Tributary".to_owned());

        let gauges = vec![GaugeDescriptor {
            id: "STN-001".to_owned(),
            name: "Lower Trunk Gauge".to_owned(),
            x_m: 9_500.0,
            y_m: 4_500.0,
            reference_elevation_m: Some(7.5),
            expected_area_km2: Some(85.0),
            catchment_id: Some("basin-a".to_owned()),
        }];

        let input = BasinExtractionInput {
            basin_id: "basin-a".to_owned(),
            basin_name: "River Alpha".to_owned(),
            network: &net,
            terrain: &terrain,
            geo,
            catchment_mask: None,
            gauges: &gauges,
            gauge_overrides: &[],
            max_gauge_snap_m: 5_000.0,
            reach_names: &names,
            dam_branch_ids: &dam_ids,
            tidal_elev_threshold_m: DEFAULT_TIDAL_ELEV_THRESHOLD_M,
        };

        let graph = build_basin_flow_graph(
            &[input],
            &BasinFlowGraphBuildConfig {
                generated_utc: "2026-12-06T12:00:00Z".to_owned(),
                dem_source: "FABDEM-30m".to_owned(),
                dem_resolution_m: 30,
                ..BasinFlowGraphBuildConfig::default()
            },
        );

        assert_eq!(graph.schema_version, BASIN_FLOW_GRAPH_SCHEMA_VERSION);
        assert_eq!(graph.basins.len(), 1);
        assert!(graph.reaches.len() >= 3);

        // JSON round-trip preserves structure cleanly.
        let json = serde_json::to_string(&graph).unwrap();
        let parsed: BasinFlowGraph = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.reaches.len(), graph.reaches.len());

        let index = BasinFlowIndex::from_graph(parsed);

        // Trace from station_id works and includes upstream rain weights summing to 1.0.
        let stn_trace = index
            .trace_from_station_id("STN-001", 25)
            .expect("station trace");
        assert_eq!(stn_trace.snap.basin_id, "basin-a");
        assert!(!stn_trace.downstream_chain.is_empty());
        assert!(stn_trace.constraints.iter().any(|c| c == "regulated_by_dam"));
        assert!(
            stn_trace
                .constraints
                .iter()
                .any(|c| c == "tidal_backwater_zone")
        );
        let w_sum: f64 = stn_trace.upstream_rain_samples.iter().map(|p| p[2]).sum();
        assert!((w_sum - 1.0).abs() < 1e-3, "rain weights sum={w_sum}");

        // Out-of-coverage coordinate returns None.
        assert!(index.trace_from_lat_lon(35.0, 139.0, 25).is_none());
    }

    #[test]
    fn flags_near_divide_between_adjacent_basins() {
        let (terrain_a, net_a, geo_a) = make_y_basin();
        let (terrain_b, net_b, _) = make_y_basin();
        // Place Basin B directly adjacent to the south edge of Basin A (sharing a divide).
        let geo_b = GridGeoTransform {
            west_lon: geo_a.west_lon,
            north_lat: geo_a.north_lat - 9.0 * geo_a.dlat_deg,
            dlon_deg: geo_a.dlon_deg,
            dlat_deg: geo_a.dlat_deg,
        };
        let empty_names = HashMap::new();
        let empty_dams = HashSet::new();
        let inputs = [
            BasinExtractionInput {
                basin_id: "basin-north".to_owned(),
                basin_name: "North Basin".to_owned(),
                network: &net_a,
                terrain: &terrain_a,
                geo: geo_a,
                catchment_mask: None,
                gauges: &[],
                gauge_overrides: &[],
                max_gauge_snap_m: 2_000.0,
                reach_names: &empty_names,
                dam_branch_ids: &empty_dams,
                tidal_elev_threshold_m: DEFAULT_TIDAL_ELEV_THRESHOLD_M,
            },
            BasinExtractionInput {
                basin_id: "basin-south".to_owned(),
                basin_name: "South Basin".to_owned(),
                network: &net_b,
                terrain: &terrain_b,
                geo: geo_b,
                catchment_mask: None,
                gauges: &[],
                gauge_overrides: &[],
                max_gauge_snap_m: 2_000.0,
                reach_names: &empty_names,
                dam_branch_ids: &empty_dams,
                tidal_elev_threshold_m: DEFAULT_TIDAL_ELEV_THRESHOLD_M,
            },
        ];

        // Uses default 0.05 deg tiles — boundary gap detects divides across adjacent tile edges.
        let mut graph = build_basin_flow_graph(&inputs, &BasinFlowGraphBuildConfig::default());
        let index = BasinFlowIndex::from_graph(graph.clone());

        // Query right along the shared divide (lat = 4.91).
        let trace = index
            .trace_from_lat_lon(4.912, 101.85, 25)
            .expect("divide trace");
        assert!(trace.snap.near_divide, "expected near_divide=true");
        assert!(trace.snap.alternative_basin_id.is_some());
        assert!(
            trace
                .constraints
                .iter()
                .any(|c| c == "near_watershed_divide")
        );

        // Malformed tile_deg <= 0.0 must clamp safely without overflow.
        graph.tile_deg = 0.0;
        let safe_index = BasinFlowIndex::from_graph(graph);
        assert!(safe_index.trace_from_lat_lon(4.912, 101.85, 10).is_some());
    }

    #[test]
    fn v3_schema_terminal_kind_rain_cell_weights_and_persistent_index_bench() {
        let mut reaches = Vec::new();
        let mut tile_index: BTreeMap<String, Vec<TileReachEntry>> = BTreeMap::new();
        for i in 0..200usize {
            let ds = if i + 1 < 200 {
                Some(format!("atlas:{}", i + 1))
            } else {
                None
            };
            let tk = if i + 1 == 200 {
                Some(TerminalKind::OceanOutlet)
            } else {
                None
            };
            let lat = 2.01 + (i as f64) * 0.001;
            let lon = 112.85 + (i as f64) * 0.001;
            reaches.push(BasinFlowReach {
                reach_id: format!("atlas:{i}"),
                basin_id: "alpha-basin".to_owned(),
                subbasin_id: Some("alpha-upper".to_owned()),
                name: "Alpha Mainstem".to_owned(),
                strahler_order: 5,
                downstream_reach_id: ds,
                terminal_kind: tk,
                terminal_confidence: None,
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: None,
                ownership_method: None,
                terrain_resolution_m: None,
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 1.5,
                chainage_start_m: Some((i as f64) * 1500.0),
                chainage_end_m: Some(((i + 1) as f64) * 1500.0),
                head_elev_m: 30.0 - (i as f64) * 0.1,
                tail_elev_m: 29.9 - (i as f64) * 0.1,
                mean_slope: 0.0001,
                local_area_km2: 20.0,
                upstream_area_km2: 20.0 * (i as f64 + 1.0),
                catchment_area_source: Some("dem_watershed".to_owned()),
                regulated_by_dam: false,
                tidal_backwater_zone: false,
                rain_sample_points: vec![[lat, lon, 1.0]],
                rain_cell_weights: vec![[lat + 0.002, lon, 0.75], [lat - 0.002, lon, 0.25]],
                gauges: vec![],
                travel_window_h: None,
            });
            let key = tile_key(lat, lon, DEFAULT_TILE_DEG);
            tile_index.entry(key).or_default().push(TileReachEntry {
                reach_id: format!("atlas:{i}"),
                basin_id: "alpha-basin".to_owned(),
                rep_lat: lat,
                rep_lon: lon,
                divide_distance_km: None,
                alt_reach_id: None,
                alt_basin_id: None,
            });
        }

        let graph = BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".to_owned(),
            generated_utc: "2026-12-31T00:00:00Z".to_owned(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".to_owned(),
            dem_resolution_m: 30,
            coverage_bbox: CoverageBbox {
                south: 1.9,
                west: 112.7,
                north: 2.5,
                east: 113.5,
            },
            tile_deg: DEFAULT_TILE_DEG,
            basins: vec![BasinFlowBasin {
                basin_id: "alpha-basin".to_owned(),
                name: "Alpha Basin".to_owned(),
                outlet_lat: 2.21,
                outlet_lon: 113.05,
                area_km2: 4000.0,
                bbox: [112.7, 1.9, 113.5, 2.5],
            }],
            reaches,
            tile_index,
        };

        let raw = serde_json::to_vec(&graph).expect("serialize v3");
        let parsed: BasinFlowGraph = serde_json::from_slice(&raw).expect("deserialize v3");
        assert_eq!(parsed.reaches[199].terminal_kind, Some(TerminalKind::OceanOutlet));

        let t_load = std::time::Instant::now();
        let idx = std::sync::Arc::new(BasinFlowIndex::from_graph(parsed));
        let load_us = t_load.elapsed().as_micros();

        assert_eq!(idx.reach_index_by_id("atlas:0"), Some(0));
        assert_eq!(idx.basin_name_str("alpha-basin"), "Alpha Basin");

        // Verify rain_cell_weights are used instead of rain_sample_points.
        let pts = idx.upstream_rain_sample_points(0);
        assert_eq!(pts.len(), 2);
        assert!((pts[0][0] - 2.012).abs() < 1e-6);
        assert!((pts[0][2] - 0.75).abs() < 1e-6);

        // Multi-node downstream trace to OceanOutlet.
        let tr = idx.trace_from_lat_lon(2.01346, 112.85664, 40).expect("trace");
        assert!(tr.downstream_chain.len() > 1);
        assert_eq!(tr.snap.subbasin_id.as_deref(), Some("alpha-upper"));
        assert_eq!(tr.snap.catchment_area_source.as_deref(), Some("dem_watershed"));

        // Latency benchmark: 1,000 warm lookups.
        let mut samples_us = Vec::with_capacity(1000);
        for k in 0..1000usize {
            let t0 = std::time::Instant::now();
            let _ = idx.reach_index_by_id(&format!("atlas:{}", k % 200));
            samples_us.push(t0.elapsed().as_nanos());
        }
        samples_us.sort_unstable();
        let p50_ns = samples_us[500];
        let p95_ns = samples_us[950];
        let p99_ns = samples_us[990];

        // Concurrent read safety across 4 threads.
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let shared = std::sync::Arc::clone(&idx);
                std::thread::spawn(move || {
                    for k in 0..100usize {
                        assert!(shared.reach_index_by_id(&format!("atlas:{}", k % 200)).is_some());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("thread join");
        }
        println!(
            "bfg_index_bench load_us={load_us} lookup_p50_ns={p50_ns} lookup_p95_ns={p95_ns} lookup_p99_ns={p99_ns}"
        );
    }

    fn mk_rain_reach(
        id: &str,
        ds: Option<&str>,
        local_area_km2: f64,
        source: Option<&str>,
        lat: f64,
    ) -> BasinFlowReach {
        BasinFlowReach {
            reach_id: id.to_owned(),
            basin_id: "b1".to_owned(),
            subbasin_id: None,
            name: id.to_owned(),
            strahler_order: 2,
            downstream_reach_id: ds.map(str::to_owned),
            terminal_kind: None,
            terminal_confidence: None,
            graph_terminal: None,
            drainage_destination: None,
            hydraulic_boundary: None,
            terminal_evidence: None,
            ownership_status: None,
            ownership_method: None,
            terrain_resolution_m: None,
            confluence_lat: None,
            confluence_lon: None,
            confluence_label: None,
            dem_d8_distance_km: 1.0,
            chainage_start_m: None,
            chainage_end_m: None,
            head_elev_m: 10.0,
            tail_elev_m: 5.0,
            mean_slope: 0.005,
            local_area_km2,
            upstream_area_km2: local_area_km2,
            catchment_area_source: source.map(str::to_owned),
            regulated_by_dam: false,
            tidal_backwater_zone: false,
            rain_sample_points: vec![[lat, 100.0, 1.0]],
            rain_cell_weights: vec![],
            gauges: vec![],
            travel_window_h: None,
        }
    }

    fn wrap_graph(reaches: Vec<BasinFlowReach>) -> BasinFlowIndex {
        BasinFlowIndex::from_graph(BasinFlowGraph {
            schema_version: "basin-flow-graph.v3".to_owned(),
            generated_utc: "2026-12-31T00:00:00Z".to_owned(),
            graph_revision: None,
            terrain_revision: None,
            atlas_revision: None,
            manifest_sha256: None,
            legacy_compat: true,
            dem_source: "synthetic".to_owned(),
            dem_resolution_m: 30,
            coverage_bbox: CoverageBbox {
                south: 0.0,
                west: 99.0,
                north: 5.0,
                east: 102.0,
            },
            tile_deg: DEFAULT_TILE_DEG,
            basins: vec![BasinFlowBasin {
                basin_id: "b1".to_owned(),
                name: "Alpha".to_owned(),
                outlet_lat: 1.0,
                outlet_lon: 100.0,
                area_km2: 10.0,
                bbox: [99.0, 0.0, 102.0, 5.0],
            }],
            reaches,
            tile_index: BTreeMap::new(),
        })
    }

    #[test]
    fn rainfall_weighting_exact_small_area_no_max_one_inflation() {
        let idx = wrap_graph(vec![
            mk_rain_reach("small", Some("big"), 0.1, Some("dem_net_v3_partition"), 1.0),
            mk_rain_reach("big", None, 1.0, Some("dem_net_v3_partition"), 2.0),
        ]);
        let agg = idx.upstream_rain_aggregation(1);
        assert!(!agg.used_unmeasured_fallback);
        assert!((agg.valid_area_coverage_frac - 1.0).abs() < 1e-12);
        let mean_mm: f64 = agg
            .points
            .iter()
            .map(|&[lat, _, w]| w * if (lat - 1.0).abs() < 1e-6 { 100.0 } else { 0.0 })
            .sum();
        assert!(
            (mean_mm - (100.0 * 0.1 / 1.1)).abs() < 1e-5,
            "got {mean_mm}, expected 9.090909"
        );
    }

    #[test]
    fn rainfall_weighting_is_invariant_to_reach_subdivision() {
        let rain_field = |lat: f64| 10.0 + 3.0 * lat;
        let single = wrap_graph(vec![mk_rain_reach(
            "whole",
            None,
            10.0,
            Some("dem_net_v3_partition"),
            2.0,
        )]);
        let mut subs = Vec::new();
        for i in 0..10usize {
            let id = format!("seg{i}");
            let ds = if i + 1 < 10 {
                Some(format!("seg{}", i + 1))
            } else {
                None
            };
            subs.push(mk_rain_reach(
                &id,
                ds.as_deref(),
                1.0,
                Some("dem_net_v3_partition"),
                2.0,
            ));
        }
        let split = wrap_graph(subs);
        let a1 = single.upstream_rain_aggregation(0);
        let a2 = split.upstream_rain_aggregation(9);
        let m1: f64 = a1.points.iter().map(|&[lat, _, w]| w * rain_field(lat)).sum();
        let m2: f64 = a2.points.iter().map(|&[lat, _, w]| w * rain_field(lat)).sum();
        assert!((m1 - m2).abs() < 1e-9);
        assert!((a1.measured_area_km2 * m1 - a2.measured_area_km2 * m2).abs() < 1e-9);
    }

    #[test]
    fn rainfall_weighting_excludes_unknown_area_reaches() {
        let idx = wrap_graph(vec![
            mk_rain_reach("small", Some("big"), 0.1, Some("dem_net_v3_partition"), 1.0),
            mk_rain_reach("unk", Some("big"), 50.0, Some("unknown"), 3.0),
            mk_rain_reach("big", None, 1.0, Some("dem_net_v3_partition"), 2.0),
        ]);
        let agg = idx.upstream_rain_aggregation(2);
        assert!(!agg.used_unmeasured_fallback);
        assert!((agg.valid_area_coverage_frac - (2.0 / 3.0)).abs() < 1e-9);
        let mean_mm: f64 = agg
            .points
            .iter()
            .map(|&[lat, _, w]| {
                w * if (lat - 1.0).abs() < 1e-6 {
                    100.0
                } else if (lat - 3.0).abs() < 1e-6 {
                    999.0
                } else {
                    0.0
                }
            })
            .sum();
        assert!((mean_mm - (100.0 * 0.1 / 1.1)).abs() < 1e-5);
    }

    #[test]
    fn csr_operator_validate_and_evaluate_excludes_missing_cells() {
        let op = CatchmentRainOperator {
            grid_id: "radar_2x2".to_owned(),
            cols: 2,
            rows: 2,
            bounds_wgs84: [112.0, 1.0, 113.0, 2.0],
            row_order: "north_to_south".to_owned(),
            reach_ids: vec!["r0".to_owned()],
            row_offsets: vec![0, 3],
            weather_cell_ids: vec![0, 1, 2],
            intersection_area_m2: vec![25.0, 50.0, 25.0],
            catchment_area_m2: vec![100.0],
            ownership_method: vec!["fabdem_d8".to_owned()],
            terrain_resolution_m: vec![120],
            covered_area_km2: vec![0.0001],
            outside_domain_area_km2: vec![0.0],
            reach_idx_by_id: HashMap::new(),
        };
        op.validate().expect("valid CSR");
        // Cell 0 (25%) = 80 mm, cell 1 (50%) = 0 mm, cell 2 (25%) = missing (excluded from both num/den).
        let eval = op.evaluate_upstream_rain(&["r0", "unmapped"], &[Some(80.0), Some(0.0), None, None]);
        assert!((eval.mean_mm.unwrap() - (2000.0 / 75.0)).abs() < 1e-9);
        assert_eq!(eval.max_mm, Some(80.0));
        assert!((eval.mapped_reach_fraction - 0.5).abs() < 1e-12);
        assert!((eval.weather_valid_area_fraction.unwrap() - 0.75).abs() < 1e-12);
        assert_eq!(eval.mapped_area_m2, 100.0);

        // Bad cell ID must fail validation.
        let mut bad = op.clone();
        bad.weather_cell_ids[0] = 99;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn reverse_topo_distances_are_max_nodes_invariant_and_detect_true_junctions() {
        let mut reaches = Vec::new();
        for i in 0..200usize {
            let ds = if i + 1 < 200 {
                Some(format!("m{i}_next", i = i))
            } else {
                None
            };
            let id = if i == 0 {
                "m0".to_owned()
            } else {
                format!("m{}_next", i - 1)
            };
            reaches.push(BasinFlowReach {
                reach_id: id,
                basin_id: "b1".to_owned(),
                subbasin_id: None,
                name: "Main".to_owned(),
                strahler_order: 4,
                downstream_reach_id: ds,
                terminal_kind: if i == 199 {
                    Some(TerminalKind::OceanOutlet)
                } else {
                    None
                },
                terminal_confidence: if i == 199 {
                    Some("verified".to_owned())
                } else {
                    None
                },
                graph_terminal: None,
                drainage_destination: None,
                hydraulic_boundary: None,
                terminal_evidence: None,
                ownership_status: Some(TerrainCoverage::Complete),
                ownership_method: Some("fabdem_d8".to_owned()),
                terrain_resolution_m: Some(120),
                confluence_lat: None,
                confluence_lon: None,
                confluence_label: None,
                dem_d8_distance_km: 1.0,
                chainage_start_m: Some((i as f64) * 1000.0),
                chainage_end_m: Some(((i + 1) as f64) * 1000.0),
                head_elev_m: 200.0 - i as f64,
                tail_elev_m: 199.0 - i as f64,
                mean_slope: 0.001,
                local_area_km2: 1.0,
                upstream_area_km2: (i + 1) as f64,
                catchment_area_source: Some("fabdem_d8_terrain_ownership".to_owned()),
                regulated_by_dam: false,
                tidal_backwater_zone: i >= 190,
                rain_sample_points: vec![],
                rain_cell_weights: vec![],
                gauges: vec![],
                travel_window_h: None,
            });
        }
        // Attach a real tributary entering node `m9_next` (index 10) -> junction at end of index 9.
        reaches.push(mk_rain_reach(
            "trib1",
            Some("m9_next"),
            5.0,
            Some("fabdem_d8_terrain_ownership"),
            2.0,
        ));
        // Unresolved separate reach must have distance_to_ocean == None.
        let mut unres = mk_rain_reach("unres", None, 2.0, Some("unknown"), 3.0);
        unres.terminal_kind = Some(TerminalKind::Unresolved);
        reaches.push(unres);

        let idx = wrap_graph(reaches);
        let m0 = idx.reach_index_by_id("m0").unwrap();
        let u0 = idx.reach_index_by_id("unres").unwrap();
        assert!((idx.dist_to_terminal_from_start_m(m0) - 200_000.0).abs() < 1e-6);
        assert_eq!(idx.dist_to_ocean_from_start_m(m0), Some(200_000.0));
        // Artificial segment boundary at index 0 is NOT a junction; index 9 IS a junction (10 km).
        assert!(!idx.is_true_junction_at_end(m0));
        assert!(idx.is_true_junction_at_end(idx.reach_index_by_id("m8_next").unwrap()));
        assert_eq!(idx.dist_to_next_junction_from_start_m(m0), Some(10_000.0));
        assert_eq!(idx.dist_to_ocean_from_start_m(u0), None);
    }

    #[test]
    fn sqrt_u8_rain_encoding_roundtrips_all_256_values() {
        let max_mm_hr = 80.0;
        for b in 0u8..=255u8 {
            let mm = decode_rain_u8(b, max_mm_hr);
            let expected = ((b as f64) / 255.0).powi(2) * max_mm_hr;
            assert!((mm - expected).abs() < 1e-12);
            assert_eq!(encode_rain_u8(mm, max_mm_hr), b);
        }
    }

    #[test]
    fn disconnected_inland_reach_never_gets_tidal_stage_boundary() {
        let mut r = mk_rain_reach("inland_disc", None, 2.0, Some("fabdem_d8"), 2.0);
        r.graph_terminal = Some(GraphTerminal::Disconnected);
        r.drainage_destination = Some(DrainageDestination::Ocean);
        r.hydraulic_boundary = Some(HydraulicBoundary::TidalStage);
        let idx = wrap_graph(vec![r]);
        let i = idx.reach_index_by_id("inland_disc").unwrap();
        assert_eq!(
            idx.graph_terminal_for_reach(i),
            Some(GraphTerminal::Disconnected)
        );
        assert_eq!(
            idx.drainage_destination_for_reach(i),
            Some(DrainageDestination::Ocean)
        );
        assert_eq!(
            idx.hydraulic_boundary_for_reach(i),
            Some(HydraulicBoundary::Unresolved)
        );
    }
}
