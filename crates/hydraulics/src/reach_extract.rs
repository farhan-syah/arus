//! Generic DEM-to-1D mainstem river reach extraction and hydraulic geometry derivation.
//!
//! Computes pit-free D8 drainage using priority-flood depression filling, traces the
//! primary mainstem channel from headwater threshold to basin outlet, maps every 2D
//! watershed cell to its receiving 1D reach cell, and derives bankfull width, depth,
//! and riverbed conductance from upstream drainage area.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use arus_geo::TerrainGrid;
use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

use crate::river_reach::ReachCellSpec;

/// Physical parameters for deriving 1D channel geometry from DEM drainage area.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydraulicGeometryConfig {
    /// Minimum upstream drainage area in km² required to initiate the mainstem reach.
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
    /// Uniform Manning roughness coefficient for the extracted mainstem.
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
        }
    }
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
    let raw = terrain.cells();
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
}
