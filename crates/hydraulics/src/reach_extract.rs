//! Generic DEM-to-1D mainstem river reach extraction and hydraulic geometry derivation.
//!
//! Computes pit-free D8 drainage using priority-flood depression filling, traces the
//! primary mainstem channel from headwater threshold to basin outlet, maps every 2D
//! watershed cell to its receiving 1D reach cell, and derives bankfull width, depth,
//! and riverbed conductance from upstream drainage area.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use arus_geo::TerrainGrid;
use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

use crate::river_reach::ReachCellSpec;

/// Data-source priority tier for per-cell channel geometry and datum overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GeometrySourceTier {
    SurveyedCrossSection,
    ObservedBathymetry,
    SatelliteWidth,
    HighResTerrain,
    RegionalEmpirical,
    GlobalFallback,
}

/// Optional physical geometry and vertical-datum observation at a specific 2D DEM cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelGeometryOverride {
    pub grid_cell: usize,
    pub source_tier: GeometrySourceTier,
    #[serde(default)]
    pub width_m: Option<f64>,
    #[serde(default)]
    pub top_width_m: Option<f64>,
    #[serde(default)]
    pub bankfull_depth_m: Option<f64>,
    #[serde(default)]
    pub bed_elevation_m: Option<f64>,
    #[serde(default)]
    pub manning_n: Option<f64>,
    /// Data source or survey identifier documenting this physical observation.
    #[serde(default)]
    pub source_provenance: Option<String>,
    /// Vertical datum of `bed_elevation_m` (e.g. `"MSL"`, `"EGM96"`).
    #[serde(default)]
    pub vertical_datum: Option<String>,
    /// Estimated vertical or geometric uncertainty in metres (`>= 0.0`).
    #[serde(default)]
    pub uncertainty_m: Option<f64>,
}

/// Physical parameters for deriving 1D channel geometry from DEM drainage area.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydraulicGeometryConfig {
    /// Minimum upstream drainage area in km² required to initiate a channel branch.
    pub min_drainage_area_km2: f64,
    /// Power-law coefficient `a` in bankfull width `W = a * A_km2^b` (metres).
    pub width_coeff: f64,
    /// Power-law exponent `b` in bankfull width `W = a * A_km2^b`.
    pub width_exp: f64,
    /// Power-law coefficient `c` in bankfull depth `D = c * A_km2^d` (metres).
    pub depth_coeff: f64,
    /// Power-law exponent `d` in bankfull depth `D = c * A_km2^d`.
    pub depth_exp: f64,
    /// Elevation threshold below which smooth tidal estuary widening applies (metres).
    pub estuary_elevation_m: f64,
    /// Maximum width multiplier at zero elevation in the tidal estuary zone (`>= 1.0`).
    pub estuary_width_multiplier: f64,
    /// Uniform Manning roughness coefficient for extracted channels when not overridden.
    pub manning_n: f64,
    /// Riverbed vertical hydraulic conductivity for aquifer-river conductance (m/s).
    pub riverbed_k_m_per_s: f64,
    /// Riverbed semi-pervious layer thickness for conductance calculation (m).
    pub riverbed_thickness_m: f64,
    /// Initial channel depth as a fraction of bankfull depth (`(0, 1]`).
    pub initial_fill_fraction: f64,
    /// Minimum channel longitudinal bed drop between consecutive cells (metres).
    pub min_bed_drop_m: f64,
    /// Optional explicit outlet cell index (`row * columns + col`). When `None`, the
    /// active boundary cell with the largest upstream contributing area is selected.
    #[serde(default)]
    pub outlet_cell: Option<usize>,
    /// Optional per-cell physical geometry and datum overrides, applied by highest priority tier.
    #[serde(default)]
    pub geometry_overrides: Vec<ChannelGeometryOverride>,
    /// Optional 2D DEM cell indices (e.g. monitored gauges, dams, critical settlements) whose
    /// downstream drainage path must be preserved in the extracted river network regardless of
    /// `min_drainage_area_km2`.
    #[serde(default)]
    pub preserved_cells: Vec<usize>,
    /// When `true`, `extract_network` includes all independent coastal/boundary watersheds meeting
    /// `min_drainage_area_km2` inside the DEM rather than only the single largest outlet basin.
    #[serde(default)]
    pub include_all_outlets: bool,
    /// Optional per-cell minimum channel thalweg elevation in metres (`len == rows * columns`),
    /// typically aggregated from high-resolution (`30 m`) DEM data. When supplied, reach valley-floor
    /// and bed elevations use the thalweg instead of the coarse cell mean.
    #[serde(default)]
    pub thalweg_elevation_m: Option<Vec<f64>>,
    /// Optional per-cell topographic catchment mask (`len == rows * columns`). Cells with `false`
    /// are treated as inactive nodata during depression filling, D8 routing, and reach extraction.
    #[serde(default)]
    pub catchment_mask: Option<Vec<bool>>,
}

impl Default for HydraulicGeometryConfig {
    fn default() -> Self {
        Self {
            min_drainage_area_km2: 50.0,
            width_coeff: 1.6,
            width_exp: 0.45,
            depth_coeff: 0.65,
            depth_exp: 0.25,
            estuary_elevation_m: 2.5,
            estuary_width_multiplier: 2.5,
            manning_n: 0.038,
            riverbed_k_m_per_s: 5.0e-5,
            riverbed_thickness_m: 1.0,
            initial_fill_fraction: 0.45,
            min_bed_drop_m: 0.02,
            outlet_cell: None,
            geometry_overrides: Vec::new(),
            preserved_cells: Vec::new(),
            include_all_outlets: false,
            thalweg_elevation_m: None,
            catchment_mask: None,
        }
    }
}

/// Aggregates a fine-resolution DEM (e.g. `30 m`) onto a coarse solver grid (`coarse_rows x coarse_cols`)
/// by taking the low `percentile` (`0.0` = exact minimum, e.g. `0.05` = 5th percentile) of valid fine
/// elevations inside each coarse cell, preserving narrow valley thalwegs without ridge averaging.
pub fn aggregate_thalweg_from_fine_dem(
    fine: &TerrainGrid,
    coarse_rows: usize,
    coarse_cols: usize,
    percentile: f64,
) -> Result<Vec<f64>> {
    if coarse_rows == 0 || coarse_cols == 0 {
        return Err(ModelError::InvalidInput(
            "coarse_rows and coarse_cols must be positive".to_owned(),
        ));
    }
    if !percentile.is_finite() || !(0.0..=0.5).contains(&percentile) {
        return Err(ModelError::InvalidInput(
            "percentile must be finite and within [0.0, 0.5]".to_owned(),
        ));
    }
    let fg = fine.grid();
    let frows = fg.rows;
    let fcols = fg.columns;
    let fcells = fine.cells();
    let mut buckets: Vec<Vec<f64>> = vec![Vec::new(); coarse_rows * coarse_cols];
    for r in 0..frows {
        let cr = ((r * coarse_rows) / frows).min(coarse_rows - 1);
        for c in 0..fcols {
            if let Some(z) = fcells[r * fcols + c] {
                if z.is_finite() {
                    let cc = ((c * coarse_cols) / fcols).min(coarse_cols - 1);
                    buckets[cr * coarse_cols + cc].push(z);
                }
            }
        }
    }
    let mut out = vec![f64::NAN; coarse_rows * coarse_cols];
    for (idx, mut vals) in buckets.into_iter().enumerate() {
        if vals.is_empty() {
            continue;
        }
        vals.sort_by(|a, b| a.total_cmp(b));
        let k = ((vals.len() - 1) as f64 * percentile).round() as usize;
        out[idx] = vals[k.min(vals.len() - 1)];
    }
    Ok(out)
}

/// Extracted geometric and hydrologic attributes for one 1D mainstem cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedReachCell {
    pub spec: ReachCellSpec,
    pub grid_cell: usize,
    pub column: usize,
    pub row: usize,
    pub floodplain_elevation_m: f64,
    pub bankfull_depth_m: f64,
    pub contributing_area_m2: f64,
    pub incremental_area_m2: f64,
    pub distance_from_headwater_m: f64,
}

/// Complete mainstem extraction result linking a 2D DEM to a 1D channel reach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedMainstem {
    /// Ordered 1D reach cells from headwater (`0`) to outlet (`len - 1`).
    pub cells: Vec<ExtractedReachCell>,
    /// Mapping from every 2D DEM cell index to the 1D reach cell receiving its D8 drainage.
    /// Cells outside the mainstem watershed map to `None`.
    pub cell_to_reach: Vec<Option<usize>>,
    /// Total contributing area at each 2D DEM cell in m².
    pub contributing_area_m2: Vec<f64>,
    /// Priority-flood depression-filled elevations in metres (`None` for nodata).
    pub filled_elevation_m: Vec<Option<f64>>,
}

#[derive(Clone, Copy, Debug)]
struct FloodNode {
    elev: f64,
    cell: usize,
}

impl PartialEq for FloodNode {
    fn eq(&self, other: &Self) -> bool {
        self.elev.to_bits() == other.elev.to_bits() && self.cell == other.cell
    }
}

impl Eq for FloodNode {}

impl PartialOrd for FloodNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FloodNode {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by elevation, tie-broken deterministically by cell index.
        other
            .elev
            .total_cmp(&self.elev)
            .then_with(|| other.cell.cmp(&self.cell))
    }
}

const D8_OFFSETS: [(isize, isize); 8] = [
    (-1, -1),
    (0, -1),
    (1, -1),
    (-1, 0),
    (1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
];

/// Extracts the primary 1D mainstem river reach and subcatchment mapping from a 2D DEM.
pub fn extract_mainstem_reach(
    terrain: &TerrainGrid,
    config: &HydraulicGeometryConfig,
) -> Result<ExtractedMainstem> {
    if !config.min_drainage_area_km2.is_finite() || config.min_drainage_area_km2 <= 0.0 {
        return Err(ModelError::InvalidInput(
            "min_drainage_area_km2 must be positive and finite".to_owned(),
        ));
    }
    if !config.width_coeff.is_finite()
        || config.width_coeff <= 0.0
        || !config.depth_coeff.is_finite()
        || config.depth_coeff <= 0.0
        || !config.manning_n.is_finite()
        || config.manning_n <= 0.0
        || !config.estuary_width_multiplier.is_finite()
        || config.estuary_width_multiplier < 1.0
    {
        return Err(ModelError::InvalidInput(
            "hydraulic geometry parameters must be positive and finite".to_owned(),
        ));
    }

    let grid = terrain.grid();
    let cols = grid.columns;
    let rows = grid.rows;
    let n = cols * rows;
    if let Some(ref mask) = config.catchment_mask {
        if mask.len() != n {
            return Err(ModelError::InvalidInput(format!(
                "catchment_mask length {} does not match terrain cell count {n}",
                mask.len()
            )));
        }
    }
    if let Some(ref th) = config.thalweg_elevation_m {
        if th.len() != n {
            return Err(ModelError::InvalidInput(format!(
                "thalweg_elevation_m length {} does not match terrain cell count {n}",
                th.len()
            )));
        }
    }
    let raw_terrain = terrain.cells();
    let raw: Vec<Option<f64>> = (0..n)
        .map(|idx| {
            let in_mask = config.catchment_mask.as_ref().map_or(true, |m| m[idx]);
            if !in_mask {
                return None;
            }
            let z_dem = raw_terrain[idx]?;
            let z_use = config
                .thalweg_elevation_m
                .as_ref()
                .and_then(|th| th[idx].is_finite().then_some(th[idx]))
                .map_or(z_dem, |zt| zt.min(z_dem));
            Some(z_use)
        })
        .collect();
    let cell_area_m2 = grid.dx_m * grid.dy_m;
    let diag_m = grid.dx_m.hypot(grid.dy_m);

    // 1. Priority-flood depression filling (epsilon-graded for strict drainage).
    let mut visited = vec![false; n];
    let mut filled = vec![None; n];
    let mut heap = BinaryHeap::new();

    for r in 0..rows {
        for c in 0..cols {
            let idx = r * cols + c;
            let Some(z) = raw[idx] else {
                continue;
            };
            let on_edge = r == 0 || r + 1 == rows || c == 0 || c + 1 == cols;
            let adjacent_nodata = D8_OFFSETS.iter().any(|&(dc, dr)| {
                let nc = c as isize + dc;
                let nr = r as isize + dr;
                nc >= 0
                    && nc < cols as isize
                    && nr >= 0
                    && nr < rows as isize
                    && raw[nr as usize * cols + nc as usize].is_none()
            });
            if on_edge || adjacent_nodata {
                visited[idx] = true;
                filled[idx] = Some(z);
                heap.push(FloodNode { elev: z, cell: idx });
            }
        }
    }

    if heap.is_empty() {
        return Err(ModelError::InvalidInput(
            "terrain contains no active cells".to_owned(),
        ));
    }

    let eps = 1.0e-4;
    while let Some(node) = heap.pop() {
        let r = node.cell / cols;
        let c = node.cell % cols;
        for &(dc, dr) in &D8_OFFSETS {
            let nc = c as isize + dc;
            let nr = r as isize + dr;
            if nc < 0 || nc >= cols as isize || nr < 0 || nr >= rows as isize {
                continue;
            }
            let nidx = nr as usize * cols + nc as usize;
            if visited[nidx] {
                continue;
            }
            let Some(z) = raw[nidx] else {
                continue;
            };
            visited[nidx] = true;
            let z_fill = if z <= node.elev { node.elev + eps } else { z };
            filled[nidx] = Some(z_fill);
            heap.push(FloodNode {
                elev: z_fill,
                cell: nidx,
            });
        }
    }

    // 2. D8 steepest-descent flow direction on filled DEM.
    let mut flow_dir: Vec<Option<usize>> = vec![None; n];
    let mut active_cells = Vec::with_capacity(n);
    for r in 0..rows {
        for c in 0..cols {
            let idx = r * cols + c;
            let Some(z0) = filled[idx] else {
                continue;
            };
            active_cells.push((z0, idx));
            let mut best_slope = 0.0;
            let mut best_target = None;
            for &(dc, dr) in &D8_OFFSETS {
                let nc = c as isize + dc;
                let nr = r as isize + dr;
                if nc < 0 || nc >= cols as isize || nr < 0 || nr >= rows as isize {
                    continue;
                }
                let nidx = nr as usize * cols + nc as usize;
                let Some(zn) = filled[nidx] else {
                    continue;
                };
                if zn < z0 {
                    let dist = if dc != 0 && dr != 0 {
                        diag_m
                    } else if dc != 0 {
                        grid.dx_m
                    } else {
                        grid.dy_m
                    };
                    let slope = (z0 - zn) / dist;
                    if slope > best_slope {
                        best_slope = slope;
                        best_target = Some(nidx);
                    }
                }
            }
            flow_dir[idx] = best_target;
        }
    }

    // 3. Topological flow accumulation (descending filled elevation).
    active_cells.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut area_m2 = vec![0.0; n];
    for &(_, idx) in &active_cells {
        area_m2[idx] += cell_area_m2;
        if let Some(down) = flow_dir[idx] {
            area_m2[down] += area_m2[idx];
        }
    }

    // 4. Select outlet cell (explicit or highest-accumulation sink/boundary cell).
    let outlet = if let Some(explicit) = config.outlet_cell {
        if explicit >= n || raw[explicit].is_none() {
            return Err(ModelError::InvalidInput(format!(
                "explicit outlet_cell {explicit} is out of bounds or nodata"
            )));
        }
        explicit
    } else {
        active_cells
            .iter()
            .filter(|&&(_, idx)| flow_dir[idx].is_none())
            .max_by(|a, b| area_m2[a.1].total_cmp(&area_m2[b.1]))
            .map(|&(_, idx)| idx)
            .ok_or_else(|| ModelError::InvalidInput("no drainage outlet found".to_owned()))?
    };

    // 5. Trace mainstem upstream by maximum contributing area down to threshold.
    let mut upstream_lists: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (idx, target) in flow_dir.iter().enumerate() {
        if let Some(down) = *target {
            upstream_lists[down].push(idx);
        }
    }

    let min_area_m2 = config.min_drainage_area_km2 * 1.0e6;
    let mut trace = vec![outlet];
    let mut cur = outlet;
    while let Some(&best_up) = upstream_lists[cur]
        .iter()
        .max_by(|&&a, &&b| area_m2[a].total_cmp(&area_m2[b]))
    {
        if area_m2[best_up] < min_area_m2 {
            break;
        }
        trace.push(best_up);
        cur = best_up;
    }
    trace.reverse();

    if trace.is_empty() {
        return Err(ModelError::InvalidInput(
            "extracted mainstem trace is empty".to_owned(),
        ));
    }

    // 6. Map every 2D cell to the first mainstem cell it drains into.
    let mut reach_index_of_cell: Vec<Option<usize>> = vec![None; n];
    for (r_idx, &cell) in trace.iter().enumerate() {
        reach_index_of_cell[cell] = Some(r_idx);
    }

    let mut cell_to_reach: Vec<Option<usize>> = vec![None; n];
    // Traverse in ascending elevation (downstream-to-upstream) so flow_dir[idx] is already resolved.
    for &(_, idx) in active_cells.iter().rev() {
        if let Some(r_idx) = reach_index_of_cell[idx] {
            cell_to_reach[idx] = Some(r_idx);
        } else if let Some(down) = flow_dir[idx] {
            cell_to_reach[idx] = cell_to_reach[down];
        }
    }

    // 7. Build ordered 1D ReachCellSpecs with smoothed monotone incised beds and hydraulic geometry.
    let mut raw_beds: Vec<f64> = Vec::with_capacity(trace.len());
    let mut bankfull_ds: Vec<f64> = Vec::with_capacity(trace.len());
    let mut prev_bed_m = f64::INFINITY;
    for &cell in &trace {
        let a_km2 = (area_m2[cell] / 1.0e6).max(1.0);
        let z_fp = raw[cell].unwrap_or(0.0);
        let bankfull_d = (config.depth_coeff * a_km2.powf(config.depth_exp)).clamp(1.2, 10.0);
        let raw_bed = z_fp - bankfull_d;
        let bed_m = if prev_bed_m.is_finite() {
            raw_bed.min(prev_bed_m - config.min_bed_drop_m)
        } else {
            raw_bed
        };
        prev_bed_m = bed_m;
        raw_beds.push(bed_m);
        bankfull_ds.push(bankfull_d);
    }

    // Smooth coarse-DEM pixel staircases into a continuous incised longitudinal bed profile,
    // clamping each cell strictly below its valley floor so concave gorges never lift above ground.
    if raw_beds.len() >= 3 {
        let max_beds: Vec<f64> = trace
            .iter()
            .map(|&cell| raw[cell].unwrap_or(0.0) - 0.5)
            .collect();
        for _ in 0..5 {
            let prev = raw_beds.clone();
            for i in 1..raw_beds.len() - 1 {
                raw_beds[i] =
                    (0.25 * prev[i - 1] + 0.5 * prev[i] + 0.25 * prev[i + 1]).min(max_beds[i]);
            }
            for i in 1..raw_beds.len() {
                if raw_beds[i] > raw_beds[i - 1] - config.min_bed_drop_m {
                    raw_beds[i] = raw_beds[i - 1] - config.min_bed_drop_m;
                }
            }
        }
    }

    let mut extracted = Vec::with_capacity(trace.len());
    let mut cum_dist_m = 0.0;
    for (i, &cell) in trace.iter().enumerate() {
        let r = cell / cols;
        let c = cell % cols;
        let length_m = if i + 1 < trace.len() {
            let next = trace[i + 1];
            let nr = next / cols;
            let nc = next % cols;
            if nr != r && nc != c {
                diag_m
            } else if nc != c {
                grid.dx_m
            } else {
                grid.dy_m
            }
        } else {
            0.5 * (grid.dx_m + grid.dy_m)
        };

        let a_m2 = area_m2[cell];
        let a_km2 = (a_m2 / 1.0e6).max(1.0);
        let inc_m2 = if i == 0 {
            a_m2
        } else {
            (a_m2 - area_m2[trace[i - 1]]).max(cell_area_m2)
        };

        let z_fp = raw[cell].unwrap_or(0.0);
        let base_w = config.width_coeff * a_km2.powf(config.width_exp);
        let estuary_factor = if config.estuary_elevation_m > 0.0 && z_fp < config.estuary_elevation_m
        {
            let frac = ((config.estuary_elevation_m - z_fp) / config.estuary_elevation_m)
                .clamp(0.0, 1.0);
            1.0 + frac * (config.estuary_width_multiplier - 1.0)
        } else {
            1.0
        };
        let width_m = (base_w * estuary_factor).max(4.0);
        let bankfull_d = bankfull_ds[i];
        let bed_m = raw_beds[i];

        let cond = config.riverbed_k_m_per_s * length_m * width_m / config.riverbed_thickness_m;
        let init_d = (bankfull_d * config.initial_fill_fraction).clamp(0.25, bankfull_d);

        extracted.push(ExtractedReachCell {
            spec: ReachCellSpec {
                id: format!("r{i:03}"),
                length_m,
                width_m,
                side_slope_h_per_v: 0.0,
                bed_elevation_m: bed_m,
                maximum_depth_m: (bankfull_d * 5.0).max(16.0),
                manning_n: config.manning_n,
                initial_depth_m: init_d,
                aquifer_cell: cell,
                conductance_m2_per_s: cond,
            },
            grid_cell: cell,
            column: c,
            row: r,
            floodplain_elevation_m: z_fp,
            bankfull_depth_m: bankfull_d,
            contributing_area_m2: a_m2,
            incremental_area_m2: inc_m2,
            distance_from_headwater_m: cum_dist_m,
        });
        cum_dist_m += length_m;
    }

    Ok(ExtractedMainstem {
        cells: extracted,
        cell_to_reach,
        contributing_area_m2: area_m2,
        filled_elevation_m: filled,
    })
}

/// One directed reach branch within a connected multi-branch river network.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedBranch {
    pub id: String,
    pub strahler_order: u32,
    /// Downstream branch index receiving this branch's outflow (`None` for the basin outlet trunk).
    pub downstream_branch: Option<usize>,
    /// Cell index within `downstream_branch` where this tributary joins (`None` for the outlet trunk).
    pub confluence_cell: Option<usize>,
    pub cells: Vec<ExtractedReachCell>,
}

/// Confluence connecting one or more upstream tributary branches to a downstream trunk branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedJunction {
    pub grid_cell: usize,
    pub downstream_branch: usize,
    pub downstream_cell: usize,
    pub upstream_branches: Vec<usize>,
}

/// Complete connected multi-branch river network extracted from a 2D DEM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractedRiverNetwork {
    /// Topologically ordered branches (upstream tributaries before their receiving trunk).
    pub branches: Vec<ExtractedBranch>,
    /// Conservative confluences linking upstream branches into downstream trunks.
    pub junctions: Vec<ExtractedJunction>,
    /// Exact non-overlapping mapping from each 2D DEM cell to `(branch_index, cell_index)`.
    pub cell_to_branch: Vec<Option<(usize, usize)>>,
    pub contributing_area_m2: Vec<f64>,
    pub filled_elevation_m: Vec<Option<f64>>,
    pub outlet_cell: usize,
}

fn best_overrides_by_cell(
    overrides: &[ChannelGeometryOverride],
) -> HashMap<usize, &ChannelGeometryOverride> {
    let mut map: HashMap<usize, &ChannelGeometryOverride> = HashMap::new();
    for ov in overrides {
        map.entry(ov.grid_cell)
            .and_modify(|existing| {
                if ov.source_tier < existing.source_tier {
                    *existing = ov;
                }
            })
            .or_insert(ov);
    }
    map
}

/// Extracts a connected multi-branch river network (tributary DAG + junctions + exact subcatchment
/// mapping) from a 2D DEM, applying tiered physical channel geometry overrides where supplied.
pub fn extract_river_network(
    terrain: &TerrainGrid,
    config: &HydraulicGeometryConfig,
) -> Result<ExtractedRiverNetwork> {
    // Reuse depression filling and flow accumulation via mainstem extraction validation.
    let main = extract_mainstem_reach(terrain, config)?;
    let grid = terrain.grid();
    let cols = grid.columns;
    let rows = grid.rows;
    let n = cols * rows;
    let raw_terrain = terrain.cells();
    let raw: Vec<Option<f64>> = (0..n)
        .map(|idx| {
            let in_mask = config.catchment_mask.as_ref().map_or(true, |m| m[idx]);
            if !in_mask {
                return None;
            }
            let z_dem = raw_terrain[idx]?;
            let z_use = config
                .thalweg_elevation_m
                .as_ref()
                .and_then(|th| th[idx].is_finite().then_some(th[idx]))
                .map_or(z_dem, |zt| zt.min(z_dem));
            Some(z_use)
        })
        .collect();
    let filled = main.filled_elevation_m;
    let area_m2 = main.contributing_area_m2;
    let cell_area_m2 = grid.dx_m * grid.dy_m;
    let diag_m = grid.dx_m.hypot(grid.dy_m);

    // Recompute D8 flow direction on filled DEM.
    let mut flow_dir: Vec<Option<usize>> = vec![None; n];
    let mut active_cells = Vec::with_capacity(n);
    for r in 0..rows {
        for c in 0..cols {
            let idx = r * cols + c;
            let Some(z0) = filled[idx] else {
                continue;
            };
            active_cells.push((z0, idx));
            let mut best_slope = 0.0;
            let mut best_target = None;
            for &(dc, dr) in &D8_OFFSETS {
                let nc = c as isize + dc;
                let nr = r as isize + dr;
                if nc < 0 || nc >= cols as isize || nr < 0 || nr >= rows as isize {
                    continue;
                }
                let nidx = nr as usize * cols + nc as usize;
                let Some(zn) = filled[nidx] else {
                    continue;
                };
                if zn < z0 {
                    let dist = if dc != 0 && dr != 0 {
                        diag_m
                    } else if dc != 0 {
                        grid.dx_m
                    } else {
                        grid.dy_m
                    };
                    let slope = (z0 - zn) / dist;
                    if slope > best_slope {
                        best_slope = slope;
                        best_target = Some(nidx);
                    }
                }
            }
            flow_dir[idx] = best_target;
        }
    }
    active_cells.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let outlet = main
        .cells
        .last()
        .map(|c| c.grid_cell)
        .ok_or_else(|| ModelError::InvalidInput("empty extracted network".to_owned()))?;

    // Mark cells that belong to the outlet's watershed (or all independent boundary outlets
    // meeting `min_drainage_area_km2` when `include_all_outlets` is enabled).
    let min_area_m2 = config.min_drainage_area_km2 * 1.0e6;
    let mut in_watershed = vec![false; n];
    in_watershed[outlet] = true;
    if config.include_all_outlets {
        for &(_, idx) in &active_cells {
            if flow_dir[idx].is_none() && area_m2[idx] >= min_area_m2 {
                in_watershed[idx] = true;
            }
        }
    }
    for &(_, idx) in active_cells.iter().rev() {
        if let Some(down) = flow_dir[idx] {
            if in_watershed[down] {
                in_watershed[idx] = true;
            }
        }
    }

    // Stream cells are watershed cells meeting the drainage area threshold (plus the outlet)
    // and the downstream drainage paths of any caller-preserved feature cells (e.g. headwater gauges).
    let mut is_stream = vec![false; n];
    for idx in 0..n {
        if in_watershed[idx] && (area_m2[idx] >= min_area_m2 || idx == outlet) {
            is_stream[idx] = true;
        }
    }
    for &pcell in &config.preserved_cells {
        if pcell < n && in_watershed[pcell] {
            let mut cur = pcell;
            while !is_stream[cur] {
                is_stream[cur] = true;
                match flow_dir[cur] {
                    Some(down) if in_watershed[down] => cur = down,
                    _ => break,
                }
            }
        }
    }

    // Count upstream stream parents per stream cell.
    let mut up_streams: Vec<Vec<usize>> = vec![Vec::new(); n];
    for idx in 0..n {
        if is_stream[idx] {
            if let Some(down) = flow_dir[idx] {
                if is_stream[down] {
                    up_streams[down].push(idx);
                }
            }
        }
    }

    // Segment stream network into branches starting at every headwater or junction node.
    // A branch starts at `start` (headwater or junction) and walks downstream until it hits
    // another junction (which starts a new downstream branch) or the outlet.
    let mut branch_starts: Vec<usize> = Vec::new();
    for idx in 0..n {
        if is_stream[idx] && (up_streams[idx].is_empty() || up_streams[idx].len() >= 2) {
            branch_starts.push(idx);
        }
    }
    // Order starts upstream-to-downstream by ascending contributing area (topological DAG order).
    branch_starts.sort_by(|&a, &b| area_m2[a].total_cmp(&area_m2[b]).then_with(|| a.cmp(&b)));

    let mut raw_traces: Vec<(Vec<usize>, Option<usize>)> = Vec::with_capacity(branch_starts.len());
    let mut cell_branch_start: HashMap<usize, usize> = HashMap::new();
    for (b_idx, &start) in branch_starts.iter().enumerate() {
        cell_branch_start.insert(start, b_idx);
    }

    for &start in &branch_starts {
        let mut cells = vec![start];
        let mut cur = start;
        let mut next_junction = None;
        while let Some(down) = flow_dir[cur] {
            if !is_stream[down] {
                break;
            }
            if up_streams[down].len() >= 2 {
                next_junction = Some(down);
                break;
            }
            cells.push(down);
            cur = down;
            if cur == outlet {
                break;
            }
        }
        raw_traces.push((cells, next_junction));
    }

    // Map every 2D watershed cell to its receiving `(branch_idx, cell_idx)`.
    let mut stream_owner: Vec<Option<(usize, usize)>> = vec![None; n];
    for (b_idx, (trace, _)) in raw_traces.iter().enumerate() {
        for (c_idx, &cell) in trace.iter().enumerate() {
            stream_owner[cell] = Some((b_idx, c_idx));
        }
    }
    let mut cell_to_branch: Vec<Option<(usize, usize)>> = vec![None; n];
    for &(_, idx) in active_cells.iter().rev() {
        if let Some(owner) = stream_owner[idx] {
            cell_to_branch[idx] = Some(owner);
        } else if let Some(down) = flow_dir[idx] {
            cell_to_branch[idx] = cell_to_branch[down];
        }
    }

    // Compute Strahler order and junctions in topological order.
    let nb = raw_traces.len();
    let mut strahler = vec![1u32; nb];
    let mut incoming_by_branch: Vec<Vec<usize>> = vec![Vec::new(); nb];
    let mut downstream_branch: Vec<Option<usize>> = vec![None; nb];
    for (b_idx, (_, next_junc)) in raw_traces.iter().enumerate() {
        if let Some(j_cell) = *next_junc {
            if let Some(&parent_b) = cell_branch_start.get(&j_cell) {
                downstream_branch[b_idx] = Some(parent_b);
                incoming_by_branch[parent_b].push(b_idx);
            }
        }
    }
    for b_idx in 0..nb {
        if !incoming_by_branch[b_idx].is_empty() {
            let max_ord = incoming_by_branch[b_idx]
                .iter()
                .map(|&ch| strahler[ch])
                .max()
                .unwrap_or(1);
            let count_max = incoming_by_branch[b_idx]
                .iter()
                .filter(|&&ch| strahler[ch] == max_ord)
                .count();
            strahler[b_idx] = if count_max >= 2 { max_ord + 1 } else { max_ord };
        }
    }

    let overrides = best_overrides_by_cell(&config.geometry_overrides);
    let mut branches = Vec::with_capacity(nb);
    let mut junctions = Vec::new();
    for (b_idx, (trace, _)) in raw_traces.iter().enumerate() {
        if !incoming_by_branch[b_idx].is_empty() {
            junctions.push(ExtractedJunction {
                grid_cell: trace[0],
                downstream_branch: b_idx,
                downstream_cell: 0,
                upstream_branches: incoming_by_branch[b_idx].clone(),
            });
        }

        // Build monotone incised bed profile clamped below valley floor, honoring datum overrides.
        let mut raw_dem_beds = Vec::with_capacity(trace.len());
        let mut bankfull_ds = Vec::with_capacity(trace.len());
        let mut anchored: Vec<(usize, f64)> = Vec::new();
        for (i, &cell) in trace.iter().enumerate() {
            let a_km2 = (area_m2[cell] / 1.0e6).max(1.0);
            let z_fp = raw[cell].unwrap_or(0.0);
            let ov = overrides.get(&cell).copied();
            let emp_bf = (config.depth_coeff * a_km2.powf(config.depth_exp)).clamp(1.2, 10.0);
            let bankfull_d = ov
                .and_then(|o| {
                    o.bankfull_depth_m.map(|bf| match o.source_tier {
                        GeometrySourceTier::SurveyedCrossSection
                        | GeometrySourceTier::ObservedBathymetry => bf.clamp(1.2, 12.0),
                        _ => bf.clamp(emp_bf, (emp_bf * 2.5).min(11.0)),
                    })
                })
                .unwrap_or(emp_bf);
            raw_dem_beds.push(z_fp - bankfull_d);
            bankfull_ds.push(bankfull_d);
            if let Some(bed_ov) = ov.and_then(|o| o.bed_elevation_m) {
                anchored.push((i, bed_ov));
            }
        }

        // Tie branch vertical datum smoothly to surveyed bed overrides when present.
        let mut beds = raw_dem_beds.clone();
        if !anchored.is_empty() {
            let (first_i, first_z) = anchored[0];
            let first_shift = first_z - raw_dem_beds[first_i];
            for k in 0..=first_i {
                beds[k] = raw_dem_beds[k] + first_shift;
            }
            for pair in anchored.windows(2) {
                let (i0, z0) = pair[0];
                let (i1, z1) = pair[1];
                let span = (i1 - i0).max(1) as f64;
                for k in i0..=i1 {
                    let frac = (k - i0) as f64 / span;
                    beds[k] = z0 * (1.0 - frac) + z1 * frac;
                }
            }
            let (last_i, last_z) = *anchored.last().unwrap();
            let last_shift = last_z - raw_dem_beds[last_i];
            for k in last_i..beds.len() {
                beds[k] = raw_dem_beds[k] + last_shift;
            }
        }
        for i in 1..beds.len() {
            if beds[i] > beds[i - 1] - config.min_bed_drop_m {
                beds[i] = beds[i - 1] - config.min_bed_drop_m;
            }
        }
        if beds.len() >= 3 && anchored.is_empty() {
            let max_beds: Vec<f64> = trace
                .iter()
                .map(|&cell| raw[cell].unwrap_or(0.0) - 0.5)
                .collect();
            for _ in 0..5 {
                let prev = beds.clone();
                for i in 1..beds.len() - 1 {
                    beds[i] =
                        (0.25 * prev[i - 1] + 0.5 * prev[i] + 0.25 * prev[i + 1]).min(max_beds[i]);
                }
                for i in 1..beds.len() {
                    if beds[i] > beds[i - 1] - config.min_bed_drop_m {
                        beds[i] = beds[i - 1] - config.min_bed_drop_m;
                    }
                }
            }
        }

        // Compute exact incremental area from cell_to_branch (zero double counting).
        let mut inc_counts = vec![0usize; trace.len()];
        for entry in &cell_to_branch {
            if let Some((eb, ec)) = *entry {
                if eb == b_idx && ec < inc_counts.len() {
                    inc_counts[ec] += 1;
                }
            }
        }

        let mut cells = Vec::with_capacity(trace.len());
        let mut cum_dist = 0.0;
        for (i, &cell) in trace.iter().enumerate() {
            let r = cell / cols;
            let c = cell % cols;
            let length_m = if i + 1 < trace.len() {
                let next = trace[i + 1];
                let nr = next / cols;
                let nc = next % cols;
                if nr != r && nc != c {
                    diag_m
                } else if nc != c {
                    grid.dx_m
                } else {
                    grid.dy_m
                }
            } else {
                0.5 * (grid.dx_m + grid.dy_m)
            };
            let a_m2 = area_m2[cell];
            let a_km2 = (a_m2 / 1.0e6).max(1.0);
            let z_fp = raw[cell].unwrap_or(0.0);
            let ov = overrides.get(&cell).copied();
            let base_w = config.width_coeff * a_km2.powf(config.width_exp);
            let estuary_factor =
                if config.estuary_elevation_m > 0.0 && z_fp < config.estuary_elevation_m {
                    let frac = ((config.estuary_elevation_m - z_fp) / config.estuary_elevation_m)
                        .clamp(0.0, 1.0);
                    1.0 + frac * (config.estuary_width_multiplier - 1.0)
                } else {
                    1.0
                };
            let est_w = (base_w * estuary_factor).max(4.0);
            let width_m = ov
                .and_then(|o| {
                    o.width_m.map(|w| match o.source_tier {
                        GeometrySourceTier::SurveyedCrossSection
                        | GeometrySourceTier::ObservedBathymetry => w.max(4.0),
                        _ => w.max(est_w).clamp(4.0, (est_w * 2.5).max(25.0)),
                    })
                })
                .unwrap_or(est_w);
            let bankfull_d = bankfull_ds[i];
            let default_side_slope = 2.0;
            let side_slope_h_per_v = ov
                .and_then(|o| {
                    o.top_width_m.map(|tw| {
                        let raw_z = ((tw - width_m) / (2.0 * bankfull_d.max(0.5))).clamp(0.0, 6.0);
                        match o.source_tier {
                            GeometrySourceTier::SurveyedCrossSection
                            | GeometrySourceTier::ObservedBathymetry => raw_z,
                            _ => raw_z.max(default_side_slope),
                        }
                    })
                })
                .unwrap_or(default_side_slope);
            let manning_n = ov.and_then(|o| o.manning_n).unwrap_or(config.manning_n);
            let bed_m = beds[i];
            let cond =
                config.riverbed_k_m_per_s * length_m * width_m / config.riverbed_thickness_m;
            let init_d = (bankfull_d * config.initial_fill_fraction).clamp(0.25, bankfull_d);

            cells.push(ExtractedReachCell {
                spec: ReachCellSpec {
                    id: format!("b{b_idx:02}_c{i:03}"),
                    length_m,
                    width_m,
                    side_slope_h_per_v,
                    bed_elevation_m: bed_m,
                    maximum_depth_m: (bankfull_d * 5.0).max(16.0),
                    manning_n,
                    initial_depth_m: init_d,
                    aquifer_cell: cell,
                    conductance_m2_per_s: cond,
                },
                grid_cell: cell,
                column: c,
                row: r,
                floodplain_elevation_m: z_fp,
                bankfull_depth_m: bankfull_d,
                contributing_area_m2: a_m2,
                incremental_area_m2: inc_counts[i] as f64 * cell_area_m2,
                distance_from_headwater_m: cum_dist,
            });
            cum_dist += length_m;
        }

        branches.push(ExtractedBranch {
            id: format!("b{b_idx:02}"),
            strahler_order: strahler[b_idx],
            downstream_branch: downstream_branch[b_idx],
            confluence_cell: downstream_branch[b_idx].map(|_| 0),
            cells,
        });
    }

    // Network-wide hydraulic continuity pass:
    // 1) Smooth non-overridden widths & enforce monotonic downstream widening along every branch.
    for br in &mut branches {
        let n = br.cells.len();
        if n >= 3 {
            for _ in 0..2 {
                let prev_w: Vec<f64> = br.cells.iter().map(|c| c.spec.width_m).collect();
                for i in 1..n - 1 {
                    let is_overridden = overrides
                        .get(&br.cells[i].grid_cell)
                        .and_then(|o| o.width_m)
                        .is_some();
                    if !is_overridden {
                        br.cells[i].spec.width_m =
                            0.25 * prev_w[i - 1] + 0.5 * prev_w[i] + 0.25 * prev_w[i + 1];
                    }
                }
            }
        }
        for i in 1..n {
            if br.cells[i].spec.width_m < br.cells[i - 1].spec.width_m {
                br.cells[i].spec.width_m = br.cells[i - 1].spec.width_m;
            }
        }
    }

    // 1b) Apply valley-consistent bankfull floor BEFORE cross-junction continuity so junction propagation
    //     sees the true incised bankfull depth on every tributary and mainstem cell.
    for br in &mut branches {
        for cell in &mut br.cells {
            cell.spec.bed_elevation_m = cell.spec.bed_elevation_m.max(-15.0);
            let valley_bf = (cell.floodplain_elevation_m - cell.spec.bed_elevation_m).max(1.2);
            if cell.bankfull_depth_m < valley_bf {
                cell.bankfull_depth_m = valley_bf.min(12.0);
            }
        }
    }

    // 2) Fixed-point cross-junction & intra-branch confluence continuity for width, bankfull depth, and bed elevation.
    let n_br = branches.len();
    for _ in 0..n_br.min(32) {
        let mut changed = false;
        for br in &mut branches {
            for cell in &mut br.cells {
                cell.spec.bed_elevation_m = cell.spec.bed_elevation_m.max(-15.0);
                let valley_bf = (cell.floodplain_elevation_m - cell.spec.bed_elevation_m).max(1.2);
                if cell.bankfull_depth_m < valley_bf {
                    let next_bf = valley_bf.min(12.0);
                    if next_bf > cell.bankfull_depth_m + 1e-6 {
                        cell.bankfull_depth_m = next_bf;
                        changed = true;
                    }
                }
            }
            let n = br.cells.len();
            for i in 1..n {
                if br.cells[i].bankfull_depth_m < br.cells[i - 1].bankfull_depth_m - 1e-6 {
                    br.cells[i].bankfull_depth_m = br.cells[i - 1].bankfull_depth_m;
                    changed = true;
                }
            }
            if n >= 2 {
                let min_head_bf = br.cells[1].bankfull_depth_m.min(12.0);
                if br.cells[0].bankfull_depth_m < min_head_bf - 1e-6 {
                    br.cells[0].bankfull_depth_m = min_head_bf;
                    changed = true;
                }
            }
        }
        for b_idx in 0..n_br {
            let (Some(ds_idx), Some(ci)) = (
                branches[b_idx].downstream_branch,
                branches[b_idx].confluence_cell,
            ) else {
                continue;
            };
            if ds_idx >= n_br || branches[b_idx].cells.is_empty() || ci >= branches[ds_idx].cells.len() {
                continue;
            }
            let trib_last = &branches[b_idx].cells[branches[b_idx].cells.len() - 1];
            let trib_w = trib_last.spec.width_m;
            let trib_bed = trib_last.spec.bed_elevation_m.max(-15.0);
            let trib_bf = trib_last.bankfull_depth_m;

            let ds_cells = &mut branches[ds_idx].cells;
            if ds_cells[ci].spec.width_m < trib_w {
                ds_cells[ci].spec.width_m = trib_w;
                for k in (ci + 1)..ds_cells.len() {
                    if ds_cells[k].spec.width_m < ds_cells[k - 1].spec.width_m {
                        ds_cells[k].spec.width_m = ds_cells[k - 1].spec.width_m;
                    }
                }
                changed = true;
            }
            if ds_cells[ci].bankfull_depth_m < trib_bf - 1e-6 {
                ds_cells[ci].bankfull_depth_m = trib_bf.min(12.0);
                for k in (ci + 1)..ds_cells.len() {
                    if ds_cells[k].bankfull_depth_m < ds_cells[k - 1].bankfull_depth_m {
                        ds_cells[k].bankfull_depth_m = ds_cells[k - 1].bankfull_depth_m;
                    }
                }
                changed = true;
            }
            let target_bed = (trib_bed - config.min_bed_drop_m).max(-15.0);
            if ds_cells[ci].spec.bed_elevation_m > target_bed + 1e-9 {
                ds_cells[ci].spec.bed_elevation_m = target_bed;
                for k in (ci + 1)..ds_cells.len() {
                    let prev_b = ds_cells[k - 1].spec.bed_elevation_m;
                    let max_b = (prev_b - config.min_bed_drop_m).max(-15.0);
                    if ds_cells[k].spec.bed_elevation_m > max_b + 1e-9 {
                        ds_cells[k].spec.bed_elevation_m = max_b;
                    }
                }
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // 3) Recompute width-consistent conductance and safe maximum_depth_m.
    for br in &mut branches {
        for cell in &mut br.cells {
            cell.spec.bed_elevation_m = cell.spec.bed_elevation_m.max(-15.0);
            cell.spec.conductance_m2_per_s = config.riverbed_k_m_per_s
                * cell.spec.length_m
                * cell.spec.width_m
                / config.riverbed_thickness_m;
            cell.spec.maximum_depth_m = (cell.bankfull_depth_m * 5.0)
                .max(0.5 - cell.spec.bed_elevation_m + 20.0)
                .max(16.0);
        }
    }

    Ok(ExtractedRiverNetwork {
        branches,
        junctions,
        cell_to_branch,
        contributing_area_m2: area_m2,
        filled_elevation_m: filled,
        outlet_cell: outlet,
    })
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};

    use super::*;

    #[test]
    fn extracts_monotone_mainstem_and_conserves_watershed_area() {
        // 12x5 synthetic tilted V-shaped valley sloping east (col 0 -> col 11) with a pit at (col=5, row=2).
        let cols = 12;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let valley_dist = (r as f64 - 2.0).abs();
                let mut z = 30.0 - 2.5 * c as f64 + 4.0 * valley_dist;
                if c == 5 && r == 2 {
                    z -= 3.0; // Artificial depression that priority-flood must resolve.
                }
                cells[r * cols + c] = Some(z.max(0.5));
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
            "synthetic-valley",
            cells,
        )
        .unwrap();

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 12.0,
            ..HydraulicGeometryConfig::default()
        };
        let mainstem = extract_mainstem_reach(&terrain, &cfg).expect("mainstem extraction");
        assert!(mainstem.cells.len() >= 5, "should trace valley floor");

        // Bed elevations must strictly descend downstream and widths must widen at the estuary.
        for pair in mainstem.cells.windows(2) {
            assert!(
                pair[1].spec.bed_elevation_m < pair[0].spec.bed_elevation_m,
                "bed must descend monotonically"
            );
            assert!(
                pair[1].contributing_area_m2 > pair[0].contributing_area_m2,
                "drainage area must increase downstream"
            );
        }
        let head = &mainstem.cells[0];
        let mouth = mainstem.cells.last().unwrap();
        assert!(
            mouth.spec.width_m > head.spec.width_m,
            "estuary/downstream width must exceed headwater width"
        );

        // Sum of mapped subcatchment areas must equal outlet contributing area exactly.
        let mapped_area: f64 = mainstem
            .cell_to_reach
            .iter()
            .filter(|m| m.is_some())
            .count() as f64
            * 1.0e6;
        assert!(
            (mapped_area - mouth.contributing_area_m2).abs() < 1.0,
            "mapped_area={mapped_area} != outlet_area={}",
            mouth.contributing_area_m2
        );
        // Headwater cell incremental_area_m2 must equal its full upstream contributing area.
        assert!((head.incremental_area_m2 - head.contributing_area_m2).abs() < 1.0);
    }

    #[test]
    fn tiered_geometry_overrides_follow_source_priority() {
        let cols = 8;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let z = 25.0 - 2.0 * c as f64 + 3.0 * (r as f64 - 2.0).abs();
                cells[r * cols + c] = Some(z.max(1.0));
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
            "override-test",
            cells,
        )
        .unwrap();

        let target_cell = 2 * cols + 6;
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 8.0,
            geometry_overrides: vec![
                ChannelGeometryOverride {
                    grid_cell: target_cell,
                    source_tier: GeometrySourceTier::SatelliteWidth,
                    width_m: Some(90.0),
                    top_width_m: None,
                    bankfull_depth_m: None,
                    bed_elevation_m: None,
                    manning_n: None,
                    source_provenance: Some("satellite-width-v1".to_owned()),
                    vertical_datum: None,
                    uncertainty_m: Some(5.0),
                },
                ChannelGeometryOverride {
                    grid_cell: target_cell,
                    source_tier: GeometrySourceTier::SurveyedCrossSection,
                    width_m: Some(125.0),
                    top_width_m: Some(152.0),
                    bankfull_depth_m: Some(4.5),
                    bed_elevation_m: None,
                    manning_n: Some(0.028),
                    source_provenance: Some("bathymetric-survey-2026".to_owned()),
                    vertical_datum: Some("MSL".to_owned()),
                    uncertainty_m: Some(0.1),
                },
            ],
            ..HydraulicGeometryConfig::default()
        };
        let net = extract_river_network(&terrain, &cfg).expect("network with overrides");
        let matched = net
            .branches
            .iter()
            .flat_map(|b| &b.cells)
            .find(|c| c.grid_cell == target_cell)
            .expect("target cell on extracted network");
        assert!((matched.spec.width_m - 125.0).abs() < 1e-6);
        assert!((matched.spec.manning_n - 0.028).abs() < 1e-6);
        assert!((matched.bankfull_depth_m - 4.5).abs() < 1e-6);
    }

    #[test]
    fn preserved_headwater_cells_extend_network_below_area_threshold() {
        let cols = 10;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let z = 30.0 - 2.5 * c as f64 + 3.0 * (r as f64 - 2.0).abs();
                cells[r * cols + c] = Some(z.max(1.0));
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
            "preserved-headwater-test",
            cells,
        )
        .unwrap();

        let head_cell = 2 * cols; // col=0, row=2 (area = 1 km2, well below 30 km2 threshold)
        let cfg_without = HydraulicGeometryConfig {
            min_drainage_area_km2: 30.0,
            ..HydraulicGeometryConfig::default()
        };
        let net_without = extract_river_network(&terrain, &cfg_without).unwrap();
        assert!(
            !net_without
                .branches
                .iter()
                .flat_map(|b| &b.cells)
                .any(|c| c.grid_cell == head_cell)
        );

        let cfg_with = HydraulicGeometryConfig {
            min_drainage_area_km2: 30.0,
            preserved_cells: vec![head_cell],
            ..HydraulicGeometryConfig::default()
        };
        let net_with = extract_river_network(&terrain, &cfg_with).unwrap();
        assert!(
            net_with
                .branches
                .iter()
                .flat_map(|b| &b.cells)
                .any(|c| c.grid_cell == head_cell),
            "preserved headwater cell must be included in extracted network"
        );
    }

    #[test]
    fn v_valley_thalweg_preserves_channel_bed_and_avoids_ridge_averaging() {
        // Fine 30 m DEM: narrow V-valley channel at row=15 (z=80 m sloping gently east to 75 m)
        // flanked by 300 m steep mountain ridges.
        let fcols = 40;
        let frows = 30;
        let mut fcells = vec![None; fcols * frows];
        for r in 0..frows {
            let dist_from_ch = (r as isize - 15).unsigned_abs() as f64;
            for c in 0..fcols {
                let z_ch = 80.0 - 0.12 * c as f64;
                let z = if dist_from_ch <= 1.0 {
                    z_ch
                } else {
                    (z_ch + 20.0 * dist_from_ch).min(300.0)
                };
                fcells[r * fcols + c] = Some(z);
            }
        }
        let fine = TerrainGrid::new(
            GridSpec { columns: fcols, rows: frows, dx_m: 30.0, dy_m: 30.0 },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "v-valley-fine",
            fcells,
        )
        .unwrap();

        // Coarse 4x3 grid (~300 m cells): cell-mean averages ridge walls to >170 m,
        // while thalweg aggregation preserves the true ~80 m channel floor.
        let ccols = 4;
        let crows = 3;
        let mut mean_cells = vec![None; ccols * crows];
        for cr in 0..crows {
            for cc in 0..ccols {
                let mut sum = 0.0;
                let mut cnt = 0usize;
                for r in (cr * frows / crows)..((cr + 1) * frows / crows) {
                    for c in (cc * fcols / ccols)..((cc + 1) * fcols / ccols) {
                        if let Some(z) = fine.cells()[r * fcols + c] {
                            sum += z;
                            cnt += 1;
                        }
                    }
                }
                mean_cells[cr * ccols + cc] = Some(sum / cnt as f64);
            }
        }
        let coarse = TerrainGrid::new(
            GridSpec { columns: ccols, rows: crows, dx_m: 1_000.0, dy_m: 1_000.0 },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "v-valley-coarse",
            mean_cells,
        )
        .unwrap();

        let thalweg = aggregate_thalweg_from_fine_dem(&fine, crows, ccols, 0.0).unwrap();
        let cfg_mean = HydraulicGeometryConfig {
            min_drainage_area_km2: 2.0,
            ..HydraulicGeometryConfig::default()
        };
        let cfg_thalweg = HydraulicGeometryConfig {
            min_drainage_area_km2: 2.0,
            thalweg_elevation_m: Some(thalweg),
            ..HydraulicGeometryConfig::default()
        };
        let net_mean = extract_river_network(&coarse, &cfg_mean).unwrap();
        let net_thalweg = extract_river_network(&coarse, &cfg_thalweg).unwrap();

        let head_mean = net_mean.branches[0].cells[0].floodplain_elevation_m;
        let head_thalweg = net_thalweg.branches[0].cells[0].floodplain_elevation_m;
        assert!(head_mean > 120.0, "coarse mean should be inflated by ridges, got {head_mean}");
        assert!(
            (head_thalweg - 79.0).abs() < 3.0,
            "thalweg must preserve true ~80m valley floor, got {head_thalweg}"
        );
    }

    #[test]
    fn catchment_mask_isolates_parallel_valleys_and_prevents_cross_divide_bleed() {
        let cols = 9;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        let mut mask_valley_a = vec![false; cols * rows];
        for r in 0..rows {
            let z_floor = 20.0 - r as f64 * 1.5;
            for c in 0..cols {
                let z = if c <= 4 {
                    z_floor + (c as isize - 1).unsigned_abs() as f64 * 6.0
                } else {
                    z_floor + (c as isize - 7).unsigned_abs() as f64 * 6.0
                };
                cells[r * cols + c] = Some(z);
                if c <= 4 {
                    mask_valley_a[r * cols + c] = true;
                }
            }
        }
        let terrain = TerrainGrid::new(
            GridSpec { columns: cols, rows, dx_m: 1_000.0, dy_m: 1_000.0 },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "parallel-valleys-mask",
            cells,
        )
        .unwrap();

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 3.0,
            include_all_outlets: true,
            catchment_mask: Some(mask_valley_a),
            ..HydraulicGeometryConfig::default()
        };
        let net = extract_river_network(&terrain, &cfg).unwrap();
        assert!(!net.branches.is_empty());
        for b in &net.branches {
            for cell in &b.cells {
                assert!(
                    cell.column <= 4,
                    "masked extraction must not include Valley B cell col={}",
                    cell.column
                );
            }
        }
        for r in 0..rows {
            for c in 5..cols {
                assert!(net.cell_to_branch[r * cols + c].is_none());
            }
        }
    }
}
