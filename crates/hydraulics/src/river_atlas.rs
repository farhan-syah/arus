//! Canonical physical river corridor data model (`river-atlas.v1`).
//!
//! Defines persistent reach and node identity, cross-sectional geometry,
//! uncertainty metadata, explicit 1D/2D hydraulic ownership partition,
//! 2D depth reconstruction from 1D stage, and topology/geometry validation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use arus_domain::GridSpec;
use serde::{Deserialize, Serialize};

use crate::basin_flow_graph::GridGeoTransform;
use crate::river_reach::ReachCellSpec;

/// Current schema version string for `RiverAtlas` artifacts.
pub const RIVER_ATLAS_SCHEMA_VERSION: &str = "river-atlas.v1";

/// Tolerance for cell ownership fraction conservation checks.
const OWNERSHIP_FRACTION_TOL: f64 = 1e-4;

/// Hydraulic modeling classification for a river reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReachClass {
    R0Subgrid,
    R1Narrow1D,
    R2Dynamic1D,
    R3Coupled1D2D,
    R4Complex2D,
    R5Braided2D,
    R6Estuary2D,
    R7ClosedDrain,
}

/// Source quality flag for geometry or association records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeometryProvenance {
    Measured,
    Derived,
    Inferred,
    Assumed,
}

/// Positional and width uncertainty bounds for a reach.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GeometryUncertainty {
    pub horizontal_m: f64,
    pub vertical_m: f64,
    pub width_rel: f64,
}

/// Explicit storage ownership class preventing 1D/2D water-volume double-counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydraulicOwnership {
    Channel1D,
    Surface2D,
    SubgridChannel,
    CoupledInterface,
    Structure,
}

/// Per-cell storage ownership partition entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelOwnershipCell {
    pub ownership: HydraulicOwnership,
    pub channel_fraction: f64,
    pub surface_fraction: f64,
    #[serde(default)]
    pub excluded_fraction: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach_id: Option<String>,
}

/// Row-major grid partitioning 1D channel, 2D surface, and excluded (ocean/masked) storage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelOwnershipGrid {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<ChannelOwnershipCell>,
    /// Per-cell excluded (ocean/masked) area fraction in `[0.0, 1.0]`.
    #[serde(default)]
    pub excluded_fraction: Vec<f32>,
}

/// Alias emphasizing the unified hydraulic ownership partition grid.
pub type HydraulicOwnershipGrid = ChannelOwnershipGrid;

impl ChannelOwnershipGrid {
    /// Creates a grid initialized to pure `Surface2D` ownership.
    pub fn new_surface(rows: usize, cols: usize) -> Self {
        let count = rows.saturating_mul(cols);
        let cells = vec![
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Surface2D,
                channel_fraction: 0.0,
                surface_fraction: 1.0,
                excluded_fraction: 0.0,
                reach_id: None,
            };
            count
        ];
        Self {
            rows,
            cols,
            cells,
            excluded_fraction: vec![0.0_f32; count],
        }
    }

    /// Returns a reference to the cell at `(row, col)`.
    pub fn get(&self, row: usize, col: usize) -> Option<&ChannelOwnershipCell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells.get(row * self.cols + col)
    }

    /// Sets the cell at `(row, col)` if in bounds, keeping `excluded_fraction` synchronized.
    pub fn set(&mut self, row: usize, col: usize, cell: ChannelOwnershipCell) -> Result<(), String> {
        if row >= self.rows || col >= self.cols {
            return Err(format!(
                "cell ({row}, {col}) out of bounds for grid {}x{}",
                self.rows, self.cols
            ));
        }
        let idx = row * self.cols + col;
        if self.excluded_fraction.len() != self.cells.len() {
            self.excluded_fraction.resize(self.cells.len(), 0.0);
        }
        self.excluded_fraction[idx] = cell.excluded_fraction as f32;
        self.cells[idx] = cell;
        Ok(())
    }

    /// Validates that every cell's fractions lie in `[0, 1]` and satisfy
    /// `|f_1d + f_2d + f_excl - 1.0| <= 1e-4`.
    pub fn validate_ownership_fractions(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let expected = self.rows.saturating_mul(self.cols);
        if self.cells.len() != expected {
            errors.push(format!(
                "ownership grid length mismatch: got {}, expected {} ({}x{})",
                self.cells.len(),
                expected,
                self.rows,
                self.cols
            ));
            return Err(errors);
        }
        if self.excluded_fraction.len() != expected {
            errors.push(format!(
                "excluded_fraction length mismatch: got {}, expected {} ({}x{})",
                self.excluded_fraction.len(),
                expected,
                self.rows,
                self.cols
            ));
            return Err(errors);
        }

        for (idx, cell) in self.cells.iter().enumerate() {
            let row = idx / self.cols;
            let col = idx % self.cols;
            let f_1d = cell.channel_fraction;
            let f_2d = cell.surface_fraction;
            let f_ex = cell.excluded_fraction;
            if !f_1d.is_finite() || !f_2d.is_finite() || !f_ex.is_finite() {
                errors.push(format!(
                    "cell ({row}, {col}) has non-finite ownership fraction"
                ));
                continue;
            }
            if !(0.0..=1.0).contains(&f_1d)
                || !(0.0..=1.0).contains(&f_2d)
                || !(0.0..=1.0).contains(&f_ex)
            {
                errors.push(format!(
                    "cell ({row}, {col}) has out-of-range ownership fraction: channel={f_1d}, surface={f_2d}, excluded={f_ex}"
                ));
                continue;
            }
            let sum = f_1d + f_2d + f_ex;
            if (sum - 1.0).abs() > OWNERSHIP_FRACTION_TOL {
                errors.push(format!(
                    "cell ({row}, {col}) ownership partition does not sum to 1.0: channel ({f_1d}) + surface ({f_2d}) + excluded ({f_ex}) = {sum}"
                ));
            }
            let vec_ex = self.excluded_fraction[idx] as f64;
            if (vec_ex - f_ex).abs() > OWNERSHIP_FRACTION_TOL {
                errors.push(format!(
                    "cell ({row}, {col}) excluded_fraction vector ({vec_ex}) disagrees with cell ({f_ex})"
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

/// Explicit overlap diagnostic emitted when multiple reaches claim the same 2D cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlapDiagnostic {
    pub row: usize,
    pub col: usize,
    pub raw_claimed_fraction: f64,
    pub union_fraction: f64,
    pub overlap_fraction: f64,
    pub competing_reach_ids: Vec<String>,
    pub resolution_method: String,
    pub unassigned_fraction: f64,
    pub excluded_fraction: f64,
}

/// Full result of reconciling multiple reach ownership grids across a basin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnershipReconciliationReport {
    pub grid: HydraulicOwnershipGrid,
    pub overlaps: Vec<OverlapDiagnostic>,
    pub duplicate_geometry_conflicts: usize,
}

/// Reconciles multiple reach ownership grids with explicit overlap and conflict diagnostics.
pub fn reconcile_basin_ownership_detailed(
    reach_grids: &[HydraulicOwnershipGrid],
) -> Result<OwnershipReconciliationReport, String> {
    let Some(first) = reach_grids.first() else {
        return Err("cannot reconcile empty reach ownership grid slice".to_string());
    };
    let rows = first.rows;
    let cols = first.cols;
    let total = rows.saturating_mul(cols);
    for (i, g) in reach_grids.iter().enumerate() {
        if g.rows != rows || g.cols != cols || g.cells.len() != total {
            return Err(format!(
                "reach grid[{i}] dimensions {}x{} ({}) do not match {}x{} ({total})",
                g.rows,
                g.cols,
                g.cells.len(),
                rows,
                cols
            ));
        }
    }

    let mut out = ChannelOwnershipGrid::new_surface(rows, cols);
    let mut overlaps = Vec::new();
    let mut duplicate_geometry_conflicts = 0usize;

    for idx in 0..total {
        let mut f_ex = 0.0_f64;
        let mut f_1d_raw = 0.0_f64;
        let mut reach_ids: Vec<String> = Vec::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();
        let mut has_duplicate_reach = false;
        let mut ownership = HydraulicOwnership::Surface2D;
        for g in reach_grids {
            let c = &g.cells[idx];
            f_ex = f_ex.max(c.excluded_fraction.clamp(0.0, 1.0));
            if c.channel_fraction > 0.0 {
                f_1d_raw += c.channel_fraction.clamp(0.0, 1.0);
                if let Some(ref rid) = c.reach_id {
                    if !seen_ids.insert(rid.clone()) {
                        has_duplicate_reach = true;
                    }
                    reach_ids.push(rid.clone());
                }
                ownership = if c.ownership == HydraulicOwnership::Structure {
                    HydraulicOwnership::Structure
                } else {
                    HydraulicOwnership::Channel1D
                };
            }
        }
        let remaining = (1.0 - f_ex).max(0.0);
        let union_fraction = f_1d_raw.min(remaining);
        let overlap_fraction = (f_1d_raw - union_fraction).max(0.0);
        let f_2d = (remaining - union_fraction).max(0.0);

        if reach_ids.len() > 1 || has_duplicate_reach {
            let is_conflict = overlap_fraction > OWNERSHIP_FRACTION_TOL || has_duplicate_reach;
            if is_conflict {
                duplicate_geometry_conflicts += 1;
            }
            overlaps.push(OverlapDiagnostic {
                row: idx / cols,
                col: idx % cols,
                raw_claimed_fraction: f_1d_raw,
                union_fraction,
                overlap_fraction,
                competing_reach_ids: reach_ids.clone(),
                resolution_method: if is_conflict {
                    "capped_duplicate_conflict".to_string()
                } else {
                    "junction_union".to_string()
                },
                unassigned_fraction: f_2d,
                excluded_fraction: f_ex,
            });
        }

        if f_ex >= 1.0 - OWNERSHIP_FRACTION_TOL {
            ownership = HydraulicOwnership::Surface2D;
        } else if union_fraction > 0.0 && f_2d > 0.0 {
            ownership = HydraulicOwnership::CoupledInterface;
        }
        out.cells[idx] = ChannelOwnershipCell {
            ownership,
            channel_fraction: union_fraction,
            surface_fraction: f_2d,
            excluded_fraction: f_ex,
            reach_id: reach_ids.into_iter().next(),
        };
        out.excluded_fraction[idx] = f_ex as f32;
    }

    out.validate_ownership_fractions()
        .map_err(|errs| errs.join("; "))?;
    Ok(OwnershipReconciliationReport {
        grid: out,
        overlaps,
        duplicate_geometry_conflicts,
    })
}

/// Reconciles multiple reach ownership grids into one basin-wide partition summing to `1.0`.
///
/// Prevents cross-reach double-counting when two reaches overlap the same 2D cell.
pub fn reconcile_basin_ownership(
    reach_grids: &[HydraulicOwnershipGrid],
) -> Result<HydraulicOwnershipGrid, String> {
    reconcile_basin_ownership_detailed(reach_grids).map(|r| r.grid)
}

/// Checks scalar water-volume conservation residual `(v_next - v_prev) - (v_in - v_out)`.
pub fn check_water_volume_conservation(
    v_prev_m3: f64,
    v_next_m3: f64,
    v_in_m3: f64,
    v_out_m3: f64,
    tol_m3: f64,
) -> Result<f64, String> {
    if !v_prev_m3.is_finite()
        || !v_next_m3.is_finite()
        || !v_in_m3.is_finite()
        || !v_out_m3.is_finite()
        || !tol_m3.is_finite()
        || tol_m3 < 0.0
    {
        return Err("non-finite volume or negative tolerance in conservation check".to_string());
    }
    let residual = (v_next_m3 - v_prev_m3) - (v_in_m3 - v_out_m3);
    if residual.abs() <= tol_m3 {
        Ok(residual)
    } else {
        Err(format!(
            "water volume conservation residual {residual:.6} m3 exceeds tolerance {tol_m3:.6} m3"
        ))
    }
}

/// Cross-section profile sampled along lateral offset `n_m` vs elevation `z_m`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasCrossSection {
    pub chainage_m: f64,
    pub width_m: f64,
    pub bed_elev_m: f64,
    pub bank_crest_left_m: f64,
    pub bank_crest_right_m: f64,
    /// Lateral offset `n_m` and bed/bank elevation `z_m` pairs `[n_m, z_m]`.
    pub profile_sn: Vec<[f64; 2]>,
    pub provenance: GeometryProvenance,
}

/// Topological role of a river network node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AtlasNodeKind {
    Headwater,
    Confluence,
    Bifurcation,
    Outlet,
    Gauge,
    Structure,
    Boundary,
}

/// Persistent network node connecting upstream and downstream reaches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasNode {
    pub node_id: String,
    pub kind: AtlasNodeKind,
    pub lat: f64,
    pub lon: f64,
    pub upstream_reaches: Vec<String>,
    pub downstream_reaches: Vec<String>,
}

/// Persistent physical river reach corridor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasReach {
    pub reach_id: String,
    pub river_id: String,
    pub basin_id: String,
    pub name: String,
    pub reach_class: ReachClass,
    pub upstream_node_id: String,
    pub downstream_node_id: String,
    pub centerline: Vec<[f64; 2]>,
    pub left_bank: Vec<[f64; 2]>,
    pub right_bank: Vec<[f64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub water_polygon: Option<Vec<Vec<[f64; 2]>>>,
    pub chainage_m: Vec<f64>,
    pub cross_sections: Vec<AtlasCrossSection>,
    pub uncertainty: GeometryUncertainty,
}

/// Audited association between a gauge station and a reach chainage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtlasGaugeSnap {
    pub gauge_id: String,
    pub reach_id: String,
    pub chainage_m: f64,
    pub snap_distance_m: f64,
    pub provenance: GeometryProvenance,
}

/// Top-level canonical river corridor atlas container (`river-atlas.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverAtlas {
    pub schema_version: String,
    pub revision: u64,
    pub nodes: Vec<AtlasNode>,
    pub reaches: Vec<AtlasReach>,
    pub gauge_snaps: Vec<AtlasGaugeSnap>,
}

impl RiverAtlas {
    /// Creates an empty atlas stamped with `RIVER_ATLAS_SCHEMA_VERSION`.
    pub fn new(revision: u64) -> Self {
        Self {
            schema_version: RIVER_ATLAS_SCHEMA_VERSION.to_string(),
            revision,
            nodes: Vec::new(),
            reaches: Vec::new(),
            gauge_snaps: Vec::new(),
        }
    }
}

/// Integrated hydraulic properties reconstructed from a 1D stage and cross-section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrossSectionHydraulics {
    /// Per-station `(n_m, h_m)` pairs where `h_m = (eta_m - z_m).max(0.0)`.
    pub depths: Vec<(f64, f64)>,
    pub wetted_width_m: f64,
    pub flow_area_m2: f64,
    pub max_depth_m: f64,
}

/// Computes local water depth `h(s, n) = (eta_m - z(s, n)).max(0.0)` at every station.
pub fn reconstruct_cross_section_depth(eta_m: f64, xs: &AtlasCrossSection) -> Vec<(f64, f64)> {
    xs.profile_sn
        .iter()
        .map(|&[n_m, z_m]| (n_m, (eta_m - z_m).max(0.0)))
        .collect()
}

/// Computes local depths, wetted width, flow area, and max depth from stage `eta_m`.
///
/// Uses linear shoreline interpolation across partially wet segments so the
/// reported wetted width and cross-sectional area match the piecewise-linear profile.
pub fn reconstruct_cross_section_hydraulics(
    eta_m: f64,
    xs: &AtlasCrossSection,
) -> CrossSectionHydraulics {
    let depths = reconstruct_cross_section_depth(eta_m, xs);
    let mut wetted_width_m = 0.0;
    let mut flow_area_m2 = 0.0;
    let mut max_depth_m = 0.0_f64;

    for &(_, h) in &depths {
        max_depth_m = max_depth_m.max(h);
    }

    for pair in xs.profile_sn.windows(2) {
        let [n0, z0] = pair[0];
        let [n1, z1] = pair[1];
        let dn = (n1 - n0).abs();
        if dn == 0.0 {
            continue;
        }
        let d0 = eta_m - z0;
        let d1 = eta_m - z1;
        if d0 > 0.0 && d1 > 0.0 {
            wetted_width_m += dn;
            flow_area_m2 += 0.5 * (d0 + d1) * dn;
        } else if d0 > 0.0 && d1 <= 0.0 {
            let frac = d0 / (d0 - d1);
            let wet_dn = dn * frac;
            wetted_width_m += wet_dn;
            flow_area_m2 += 0.5 * d0 * wet_dn;
        } else if d0 <= 0.0 && d1 > 0.0 {
            let frac = d1 / (d1 - d0);
            let wet_dn = dn * frac;
            wetted_width_m += wet_dn;
            flow_area_m2 += 0.5 * d1 * wet_dn;
        }
    }

    CrossSectionHydraulics {
        depths,
        wetted_width_m,
        flow_area_m2,
        max_depth_m,
    }
}

/// Summary produced when `validate_river_atlas` succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtlasValidationReport {
    pub node_count: usize,
    pub reach_count: usize,
    pub cross_section_count: usize,
    pub gauge_snap_count: usize,
    pub warnings: Vec<String>,
}

/// Validates schema version, geometry invariants, referential integrity, and DAG acyclicity.
pub fn validate_river_atlas(atlas: &RiverAtlas) -> Result<AtlasValidationReport, Vec<String>> {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if atlas.schema_version != RIVER_ATLAS_SCHEMA_VERSION {
        errors.push(format!(
            "unsupported schema_version '{}': expected '{}'",
            atlas.schema_version, RIVER_ATLAS_SCHEMA_VERSION
        ));
    }

    let mut node_ids = HashSet::new();
    for node in &atlas.nodes {
        if node.node_id.is_empty() {
            errors.push("node has empty node_id".to_string());
        } else if !node_ids.insert(node.node_id.as_str()) {
            errors.push(format!("duplicate node_id '{}'", node.node_id));
        }
        if !node.lat.is_finite() || !node.lon.is_finite() {
            errors.push(format!("node '{}' has non-finite lat/lon", node.node_id));
        }
    }

    let mut reach_ids = HashSet::new();
    let mut cross_section_count = 0usize;
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut indegree: HashMap<&str, usize> = HashMap::new();
    for &id in &node_ids {
        indegree.insert(id, 0);
    }

    for reach in &atlas.reaches {
        if reach.reach_id.is_empty() {
            errors.push("reach has empty reach_id".to_string());
        } else if !reach_ids.insert(reach.reach_id.as_str()) {
            errors.push(format!("duplicate reach_id '{}'", reach.reach_id));
        }

        if reach.centerline.is_empty() {
            errors.push(format!("reach '{}' has empty centerline", reach.reach_id));
        }
        if reach.left_bank.is_empty() {
            errors.push(format!("reach '{}' has empty left_bank", reach.reach_id));
        }
        if reach.right_bank.is_empty() {
            errors.push(format!("reach '{}' has empty right_bank", reach.reach_id));
        }

        if reach.chainage_m.is_empty() {
            errors.push(format!("reach '{}' has empty chainage_m", reach.reach_id));
        } else {
            if !reach.centerline.is_empty() && reach.chainage_m.len() != reach.centerline.len() {
                errors.push(format!(
                    "reach '{}' chainage_m length ({}) does not match centerline length ({})",
                    reach.reach_id,
                    reach.chainage_m.len(),
                    reach.centerline.len()
                ));
            }
            for (i, &c) in reach.chainage_m.iter().enumerate() {
                if !c.is_finite() {
                    errors.push(format!(
                        "reach '{}' has non-finite chainage_m at index {i}",
                        reach.reach_id
                    ));
                }
            }
            for pair in reach.chainage_m.windows(2) {
                if pair[0].is_finite() && pair[1].is_finite() && pair[1] <= pair[0] {
                    errors.push(format!(
                        "reach '{}' chainage_m is not strictly increasing: {} -> {}",
                        reach.reach_id, pair[0], pair[1]
                    ));
                }
            }
        }

        let u = reach.uncertainty;
        if !u.horizontal_m.is_finite()
            || !u.vertical_m.is_finite()
            || !u.width_rel.is_finite()
            || u.horizontal_m < 0.0
            || u.vertical_m < 0.0
            || u.width_rel < 0.0
        {
            errors.push(format!(
                "reach '{}' has invalid uncertainty bounds",
                reach.reach_id
            ));
        }

        let mut prev_xs_chainage: Option<f64> = None;
        for (i, xs) in reach.cross_sections.iter().enumerate() {
            cross_section_count += 1;
            if !xs.chainage_m.is_finite()
                || !xs.width_m.is_finite()
                || !xs.bed_elev_m.is_finite()
                || !xs.bank_crest_left_m.is_finite()
                || !xs.bank_crest_right_m.is_finite()
            {
                errors.push(format!(
                    "reach '{}' cross_section[{i}] has non-finite elevation or width",
                    reach.reach_id
                ));
                continue;
            }
            if xs.width_m < 0.0 {
                errors.push(format!(
                    "reach '{}' cross_section[{i}] has negative width_m ({})",
                    reach.reach_id, xs.width_m
                ));
            }
            if xs.bank_crest_left_m < xs.bed_elev_m {
                errors.push(format!(
                    "reach '{}' cross_section[{i}] bank_crest_left_m ({}) < bed_elev_m ({})",
                    reach.reach_id, xs.bank_crest_left_m, xs.bed_elev_m
                ));
            }
            if xs.bank_crest_right_m < xs.bed_elev_m {
                errors.push(format!(
                    "reach '{}' cross_section[{i}] bank_crest_right_m ({}) < bed_elev_m ({})",
                    reach.reach_id, xs.bank_crest_right_m, xs.bed_elev_m
                ));
            }
            if let Some(prev) = prev_xs_chainage
                && xs.chainage_m < prev
            {
                errors.push(format!(
                    "reach '{}' cross_sections chainage_m decreases: {} -> {}",
                    reach.reach_id, prev, xs.chainage_m
                ));
            }
            prev_xs_chainage = Some(xs.chainage_m);
        }

        let up_exists = node_ids.contains(reach.upstream_node_id.as_str());
        let dn_exists = node_ids.contains(reach.downstream_node_id.as_str());
        if !up_exists {
            errors.push(format!(
                "reach '{}' references missing upstream_node_id '{}'",
                reach.reach_id, reach.upstream_node_id
            ));
        }
        if !dn_exists {
            errors.push(format!(
                "reach '{}' references missing downstream_node_id '{}'",
                reach.reach_id, reach.downstream_node_id
            ));
        }
        if up_exists && dn_exists {
            if reach.upstream_node_id == reach.downstream_node_id {
                errors.push(format!(
                    "reach '{}' forms a self-loop on node '{}'",
                    reach.reach_id, reach.upstream_node_id
                ));
            }
            adjacency
                .entry(reach.upstream_node_id.as_str())
                .or_default()
                .push(reach.downstream_node_id.as_str());
            *indegree.entry(reach.downstream_node_id.as_str()).or_insert(0) += 1;
        }
    }

    for node in &atlas.nodes {
        for r in &node.upstream_reaches {
            if !reach_ids.contains(r.as_str()) {
                errors.push(format!(
                    "node '{}' references missing upstream reach '{r}'",
                    node.node_id
                ));
            }
        }
        for r in &node.downstream_reaches {
            if !reach_ids.contains(r.as_str()) {
                errors.push(format!(
                    "node '{}' references missing downstream reach '{r}'",
                    node.node_id
                ));
            }
        }
    }

    for snap in &atlas.gauge_snaps {
        if !reach_ids.contains(snap.reach_id.as_str()) {
            errors.push(format!(
                "gauge_snap '{}' references missing reach_id '{}'",
                snap.gauge_id, snap.reach_id
            ));
        }
        if !snap.chainage_m.is_finite()
            || !snap.snap_distance_m.is_finite()
            || snap.snap_distance_m < 0.0
        {
            errors.push(format!(
                "gauge_snap '{}' has invalid chainage_m or snap_distance_m",
                snap.gauge_id
            ));
        }
    }

    // Kahn's topological sort to detect directed cycles across nodes.
    let mut queue: VecDeque<&str> = indegree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        if let Some(neighbors) = adjacency.get(u) {
            for &v in neighbors {
                if let Some(deg) = indegree.get_mut(v) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(v);
                    }
                }
            }
        }
    }
    if visited < node_ids.len() {
        errors.push(format!(
            "river atlas contains a directed cycle ({visited}/{} nodes reachable in topological order)",
            node_ids.len()
        ));
    }

    if atlas.reaches.is_empty() {
        warnings.push("river atlas has no reaches".to_string());
    }

    if errors.is_empty() {
        Ok(AtlasValidationReport {
            node_count: atlas.nodes.len(),
            reach_count: atlas.reaches.len(),
            cross_section_count,
            gauge_snap_count: atlas.gauge_snaps.len(),
            warnings,
        })
    } else {
        Err(errors)
    }
}

/// Explicit mapping policy linking compiled 1D channel cells to 2D aquifer cells.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum AquiferCellMapping {
    /// Disable aquifer coupling (`CompiledAtlasCell::aquifer_cell = None`, conductance `0.0`).
    #[default]
    Disabled,
    /// Map each cross-section's interpolated `(lat, lon)` onto an explicit row-major grid.
    Grid {
        cols: usize,
        rows: usize,
        geo: GridGeoTransform,
    },
}

/// Default dimensionless broad-crested weir discharge coefficient `C_d`.
///
/// Used in `Q = C_d * L * sqrt(2g) * H^(3/2)` where `0.33 * sqrt(2 * 9.81) = 1.4617 m^(1/2)/s`.
pub const DEFAULT_BANK_WEIR_CD: f64 = 0.33;

/// Independent 2D floodplain surface grid mapping separate from groundwater coupling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceGridMapping {
    #[default]
    Disabled,
    Grid {
        cols: usize,
        rows: usize,
        geo: GridGeoTransform,
    },
}

/// Packed subcell occupancy bitset grid enabling exact geometric union and overlap computation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeometricOwnershipGrid {
    pub rows: usize,
    pub cols: usize,
    pub subgrid_n: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach_id: Option<String>,
    /// Row-major packed subcell occupancy bitsets (`ceil(subgrid_n^2 / 64)` words per cell).
    pub bitsets: Vec<Vec<u64>>,
    /// Per-cell excluded (ocean/masked) flag.
    pub excluded_mask: Vec<bool>,
}

impl GeometricOwnershipGrid {
    /// Returns the number of `u64` words required per cell for `subgrid_n x subgrid_n`.
    pub fn words_per_cell(subgrid_n: usize) -> usize {
        (subgrid_n.saturating_mul(subgrid_n)).div_ceil(64)
    }

    /// Creates an empty bitset grid initialized to zero channel occupancy.
    pub fn new_empty(rows: usize, cols: usize, subgrid_n: usize, reach_id: Option<String>) -> Self {
        let count = rows.saturating_mul(cols);
        let words = Self::words_per_cell(subgrid_n.max(1));
        Self {
            rows,
            cols,
            subgrid_n: subgrid_n.max(1),
            reach_id,
            bitsets: vec![vec![0_u64; words]; count],
            excluded_mask: vec![false; count],
        }
    }

    /// Returns exact geometric channel occupancy fraction for flat cell `idx`.
    pub fn channel_fraction(&self, idx: usize) -> f64 {
        if self.excluded_mask.get(idx).copied().unwrap_or(false) {
            return 0.0;
        }
        let total = (self.subgrid_n.saturating_mul(self.subgrid_n)) as f64;
        if total <= 0.0 {
            return 0.0;
        }
        let set_bits: u32 = self
            .bitsets
            .get(idx)
            .map(|ws| ws.iter().map(|w| w.count_ones()).sum())
            .unwrap_or(0);
        (set_bits as f64 / total).clamp(0.0, 1.0)
    }

    /// Converts this bitset grid into a summary [`HydraulicOwnershipGrid`].
    pub fn to_ownership_grid(&self) -> HydraulicOwnershipGrid {
        let mut out = ChannelOwnershipGrid::new_surface(self.rows, self.cols);
        for row in 0..self.rows {
            for col in 0..self.cols {
                let idx = row * self.cols + col;
                if self.excluded_mask.get(idx).copied().unwrap_or(false) {
                    let _ = out.set(
                        row,
                        col,
                        ChannelOwnershipCell {
                            ownership: HydraulicOwnership::Surface2D,
                            channel_fraction: 0.0,
                            surface_fraction: 0.0,
                            excluded_fraction: 1.0,
                            reach_id: None,
                        },
                    );
                    continue;
                }
                let f_1d = self.channel_fraction(idx);
                if f_1d > 0.0 {
                    let f_2d = (1.0 - f_1d).max(0.0);
                    let ownership = if f_2d <= OWNERSHIP_FRACTION_TOL {
                        HydraulicOwnership::Channel1D
                    } else {
                        HydraulicOwnership::CoupledInterface
                    };
                    let _ = out.set(
                        row,
                        col,
                        ChannelOwnershipCell {
                            ownership,
                            channel_fraction: f_1d,
                            surface_fraction: f_2d,
                            excluded_fraction: 0.0,
                            reach_id: self.reach_id.clone(),
                        },
                    );
                }
            }
        }
        out
    }
}

/// Computes exact bitwise union (`bits_a | bits_b`) and overlap (`bits_a & bits_b`) across
/// multiple [`GeometricOwnershipGrid`]s sharing the same grid and subcell resolution.
pub fn reconcile_geometric_ownership_bitsets(
    grids: &[GeometricOwnershipGrid],
) -> Result<OwnershipReconciliationReport, String> {
    let Some(first) = grids.first() else {
        return Err("cannot reconcile empty geometric ownership grid slice".to_string());
    };
    let rows = first.rows;
    let cols = first.cols;
    let subgrid_n = first.subgrid_n;
    let words = GeometricOwnershipGrid::words_per_cell(subgrid_n);
    let total = rows.saturating_mul(cols);
    let total_sub = (subgrid_n.saturating_mul(subgrid_n)) as f64;

    for (i, g) in grids.iter().enumerate() {
        if g.rows != rows || g.cols != cols || g.subgrid_n != subgrid_n || g.bitsets.len() != total
        {
            return Err(format!(
                "geometric grid[{i}] ({}x{}, subgrid={}) does not match {}x{} (subgrid={subgrid_n})",
                g.rows, g.cols, g.subgrid_n, rows, cols
            ));
        }
    }

    let mut out = ChannelOwnershipGrid::new_surface(rows, cols);
    let mut overlaps = Vec::new();
    let mut duplicate_geometry_conflicts = 0usize;

    for idx in 0..total {
        let mut union_bits = vec![0_u64; words];
        let mut overlap_bits = vec![0_u64; words];
        let mut excluded = false;
        let mut raw_bits_sum = 0_u32;
        let mut competing: Vec<String> = Vec::new();

        for g in grids {
            if g.excluded_mask.get(idx).copied().unwrap_or(false) {
                excluded = true;
            }
            let bs = &g.bitsets[idx];
            let count: u32 = bs.iter().map(|w| w.count_ones()).sum();
            if count > 0 {
                raw_bits_sum += count;
                if let Some(ref rid) = g.reach_id {
                    competing.push(rid.clone());
                }
                for w in 0..words {
                    let word = bs.get(w).copied().unwrap_or(0);
                    overlap_bits[w] |= union_bits[w] & word;
                    union_bits[w] |= word;
                }
            }
        }

        if excluded {
            out.cells[idx] = ChannelOwnershipCell {
                ownership: HydraulicOwnership::Surface2D,
                channel_fraction: 0.0,
                surface_fraction: 0.0,
                excluded_fraction: 1.0,
                reach_id: None,
            };
            out.excluded_fraction[idx] = 1.0;
            continue;
        }

        let union_count: u32 = union_bits.iter().map(|w| w.count_ones()).sum();
        let overlap_count: u32 = overlap_bits.iter().map(|w| w.count_ones()).sum();
        let union_fraction = (union_count as f64 / total_sub).clamp(0.0, 1.0);
        let overlap_fraction = (overlap_count as f64 / total_sub).clamp(0.0, 1.0);
        let raw_claimed_fraction = raw_bits_sum as f64 / total_sub;
        let f_2d = (1.0 - union_fraction).max(0.0);

        if competing.len() > 1 {
            let is_conflict = overlap_count > 0;
            if is_conflict {
                duplicate_geometry_conflicts += 1;
            }
            overlaps.push(OverlapDiagnostic {
                row: idx / cols,
                col: idx % cols,
                raw_claimed_fraction,
                union_fraction,
                overlap_fraction,
                competing_reach_ids: competing.clone(),
                resolution_method: if is_conflict {
                    "exact_bitset_union_conflict".to_string()
                } else {
                    "exact_bitset_disjoint_union".to_string()
                },
                unassigned_fraction: f_2d,
                excluded_fraction: 0.0,
            });
        }

        let ownership = if union_fraction <= 0.0 {
            HydraulicOwnership::Surface2D
        } else if f_2d <= OWNERSHIP_FRACTION_TOL {
            HydraulicOwnership::Channel1D
        } else {
            HydraulicOwnership::CoupledInterface
        };
        out.cells[idx] = ChannelOwnershipCell {
            ownership,
            channel_fraction: union_fraction,
            surface_fraction: f_2d,
            excluded_fraction: 0.0,
            reach_id: competing.into_iter().next(),
        };
        out.excluded_fraction[idx] = 0.0;
    }

    out.validate_ownership_fractions()
        .map_err(|errs| errs.join("; "))?;
    Ok(OwnershipReconciliationReport {
        grid: out,
        overlaps,
        duplicate_geometry_conflicts,
    })
}

/// Computes packed subcell occupancy bitset for a reach corridor (`|n| <= width_m / 2`).
pub fn compute_geometric_ownership_bitset(
    reach: &AtlasReach,
    grid: &GridSpec,
    geo: &GridGeoTransform,
    ocean_mask: Option<&[bool]>,
    subgrid_n: usize,
) -> GeometricOwnershipGrid {
    let n_sub = subgrid_n.max(4);
    let mut out = GeometricOwnershipGrid::new_empty(
        grid.rows,
        grid.columns,
        n_sub,
        Some(reach.reach_id.clone()),
    );
    if reach.centerline.len() < 2
        || reach.chainage_m.len() != reach.centerline.len()
        || reach.cross_sections.is_empty()
    {
        return out;
    }

    let ref_lat = reach.centerline[0][1];
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * ref_lat.to_radians().cos().max(1e-6);

    let xs_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
    let xs_widths: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.width_m).collect();
    let max_half_w_m = xs_widths.iter().copied().fold(0.0_f64, f64::max) * 0.5;
    let pad_lat = (max_half_w_m + grid.dy_m) / m_per_deg_lat;
    let pad_lon = (max_half_w_m + grid.dx_m) / m_per_deg_lon;

    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for &[lon, lat] in &reach.centerline {
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
    }

    for row in 0..grid.rows {
        let cell_north = geo.north_lat - row as f64 * geo.dlat_deg;
        let cell_south = cell_north - geo.dlat_deg;
        for col in 0..grid.columns {
            let idx = row * grid.columns + col;
            if let Some(mask) = ocean_mask
                && mask.get(idx).copied().unwrap_or(false)
            {
                out.excluded_mask[idx] = true;
                continue;
            }
            let cell_west = geo.west_lon + col as f64 * geo.dlon_deg;
            let cell_east = cell_west + geo.dlon_deg;
            if cell_east < min_lon - pad_lon
                || cell_west > max_lon + pad_lon
                || cell_north < min_lat - pad_lat
                || cell_south > max_lat + pad_lat
            {
                continue;
            }
            for sy in 0..n_sub {
                let lat = cell_north - (sy as f64 + 0.5) / n_sub as f64 * geo.dlat_deg;
                for sx in 0..n_sub {
                    let lon = cell_west + (sx as f64 + 0.5) / n_sub as f64 * geo.dlon_deg;
                    let (s_m, n_m) =
                        project_to_centerline(reach, lat, lon, m_per_deg_lat, m_per_deg_lon);
                    let half_w = 0.5 * interp_at_chainage(&xs_chainages, &xs_widths, s_m).max(0.0);
                    if n_m.abs() <= half_w {
                        let bit_idx = sy * n_sub + sx;
                        out.bitsets[idx][bit_idx / 64] |= 1_u64 << (bit_idx % 64);
                    }
                }
            }
        }
    }

    out
}

/// Configuration for compiling a [`RiverAtlas`] into solver-ready 1D reach specs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AtlasNetworkCompileConfig {
    pub default_manning_n: f64,
    pub default_conductance_m2_per_s: f64,
    pub default_initial_depth_m: f64,
    pub min_width_m: f64,
    pub min_length_m: f64,
    /// Headroom added above bank crest when setting `ReachCellSpec::maximum_depth_m`.
    #[serde(default = "default_overbank_headroom_m")]
    pub overbank_headroom_m: f64,
    /// Explicit aquifer cell mapping policy (never silently defaults to cell `0`).
    #[serde(default)]
    pub aquifer_mapping: AquiferCellMapping,
    /// Independent 2D floodplain surface grid mapping separate from groundwater coupling.
    #[serde(default)]
    pub surface_mapping: SurfaceGridMapping,
}

fn default_overbank_headroom_m() -> f64 {
    5.0
}

impl Default for AtlasNetworkCompileConfig {
    fn default() -> Self {
        Self {
            default_manning_n: 0.035,
            default_conductance_m2_per_s: 1e-3,
            default_initial_depth_m: 0.5,
            min_width_m: 1.0,
            min_length_m: 1.0,
            overbank_headroom_m: default_overbank_headroom_m(),
            aquifer_mapping: AquiferCellMapping::Disabled,
            surface_mapping: SurfaceGridMapping::Disabled,
        }
    }
}

/// Derived hydraulic cross-section geometry separating bed bottom width from bankfull top width.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SectionGeometry {
    pub bottom_width_m: f64,
    pub bankfull_width_m: f64,
    pub bankfull_depth_m: f64,
    pub side_slope_h_per_v: f64,
    pub max_trapezoid_area_rel_error: f64,
}

/// Weighted link connecting a 1D channel cell to a 2D floodplain surface cell.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SurfaceCellLink {
    pub surface_cell: usize,
    pub weight: f64,
}

/// Persistent left/right bank exchange link metadata independent of instantaneous stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankLink {
    pub surface_cell: usize,
    pub crest_m: f64,
    pub interface_length_m: f64,
}

/// Independent groundwater and 2D surface cell spatial mapping for a compiled channel cell.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ReachSpatialMapping {
    pub groundwater_cell: Option<usize>,
    pub surface_cells: Vec<SurfaceCellLink>,
    pub left_bank_links: Vec<BankLink>,
    pub right_bank_links: Vec<BankLink>,
}

/// Persistent bidirectional bank exchange interface compiled for each reach cell and bank side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankInterface {
    pub reach_id: String,
    pub side: BankSide,
    pub chainage_start_m: f64,
    pub chainage_end_m: f64,
    pub surface_cell: Option<usize>,
    pub crest_m: f64,
    pub interface_length_m: f64,
    /// Dimensionless broad-crested weir discharge coefficient `C_d` in `Q = C_d L sqrt(2g) H^(3/2)`.
    pub discharge_coeff_cd: f64,
}

/// Signed bidirectional bank exchange flux and conservative volume transfer.
///
/// Positive discharge/volume flows from river to floodplain; negative flows from floodplain
/// back into the river (recession return flow).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BankExchange {
    pub discharge_m3_per_s: f64,
    pub volume_to_floodplain_m3: f64,
    pub river_volume_delta_m3: f64,
    pub floodplain_volume_delta_m3: f64,
    pub submergence_factor: f64,
}

/// Request describing one simultaneous river-floodplain bank exchange interface.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BankExchangeRequest {
    pub river_cell: usize,
    pub surface_cell: usize,
    pub river_stage_m: f64,
    pub floodplain_stage_m: f64,
    pub crest_m: f64,
    pub interface_length_m: f64,
    pub discharge_coeff_cd: f64,
}

/// Computes signed broad-crested weir exchange with Villemonte submergence and donor volume cap.
///
/// Uses dimensionless `discharge_coeff_cd` (`Q = C_d * L * sqrt(2g) * H^(3/2)`).
#[allow(clippy::too_many_arguments)]
pub fn compute_bank_exchange(
    river_stage_m: f64,
    floodplain_stage_m: f64,
    crest_m: f64,
    interface_length_m: f64,
    discharge_coeff_cd: f64,
    dt_s: f64,
    river_available_m3: f64,
    floodplain_available_m3: f64,
) -> BankExchange {
    const G: f64 = 9.81;
    let h_r = (river_stage_m - crest_m).max(0.0);
    let h_f = (floodplain_stage_m - crest_m).max(0.0);
    if dt_s <= 0.0
        || interface_length_m <= 0.0
        || discharge_coeff_cd <= 0.0
        || (h_r <= 0.0 && h_f <= 0.0)
    {
        return BankExchange {
            discharge_m3_per_s: 0.0,
            volume_to_floodplain_m3: 0.0,
            river_volume_delta_m3: 0.0,
            floodplain_volume_delta_m3: 0.0,
            submergence_factor: 1.0,
        };
    }

    let sqrt_2g = (2.0 * G).sqrt();
    let (vol, submergence_factor) = if h_r >= h_f {
        let sub = if h_f > 0.0 {
            (1.0 - (h_f / h_r).powf(1.5)).max(0.0).powf(0.385)
        } else {
            1.0
        };
        let q_raw = discharge_coeff_cd * interface_length_m * sqrt_2g * h_r.powf(1.5) * sub;
        let v = (q_raw * dt_s).min(river_available_m3.max(0.0));
        (v, sub)
    } else {
        let sub = if h_r > 0.0 {
            (1.0 - (h_r / h_f).powf(1.5)).max(0.0).powf(0.385)
        } else {
            1.0
        };
        let q_raw = discharge_coeff_cd * interface_length_m * sqrt_2g * h_f.powf(1.5) * sub;
        let v = -(q_raw * dt_s).min(floodplain_available_m3.max(0.0));
        (v, sub)
    };

    BankExchange {
        discharge_m3_per_s: vol / dt_s,
        volume_to_floodplain_m3: vol,
        river_volume_delta_m3: -vol,
        floodplain_volume_delta_m3: vol,
        submergence_factor,
    }
}

/// Computes simultaneous bank exchanges with shared donor-volume scaling
/// `alpha = min(1.0, V_avail / sum(V_req))` per donor river or surface cell.
pub fn compute_bank_exchange_batch(
    requests: &[BankExchangeRequest],
    dt_s: f64,
    river_available_m3: &[f64],
    floodplain_available_m3: &[f64],
) -> Vec<BankExchange> {
    let mut raw: Vec<BankExchange> = requests
        .iter()
        .map(|req| {
            compute_bank_exchange(
                req.river_stage_m,
                req.floodplain_stage_m,
                req.crest_m,
                req.interface_length_m,
                req.discharge_coeff_cd,
                dt_s,
                f64::INFINITY,
                f64::INFINITY,
            )
        })
        .collect();

    let mut river_req_sum: BTreeMap<usize, f64> = BTreeMap::new();
    let mut fp_req_sum: BTreeMap<usize, f64> = BTreeMap::new();
    for (req, ex) in requests.iter().zip(raw.iter()) {
        if ex.volume_to_floodplain_m3 > 0.0 {
            *river_req_sum.entry(req.river_cell).or_insert(0.0) += ex.volume_to_floodplain_m3;
        } else if ex.volume_to_floodplain_m3 < 0.0 {
            *fp_req_sum.entry(req.surface_cell).or_insert(0.0) += -ex.volume_to_floodplain_m3;
        }
    }

    for (req, ex) in requests.iter().zip(raw.iter_mut()) {
        if ex.volume_to_floodplain_m3 > 0.0 {
            let sum = river_req_sum.get(&req.river_cell).copied().unwrap_or(0.0);
            let avail = river_available_m3
                .get(req.river_cell)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
            let alpha = if sum > 0.0 {
                (avail / sum).min(1.0)
            } else {
                0.0
            };
            let vol = ex.volume_to_floodplain_m3 * alpha;
            ex.volume_to_floodplain_m3 = vol;
            ex.discharge_m3_per_s = if dt_s > 0.0 { vol / dt_s } else { 0.0 };
            ex.river_volume_delta_m3 = -vol;
            ex.floodplain_volume_delta_m3 = vol;
        } else if ex.volume_to_floodplain_m3 < 0.0 {
            let sum = fp_req_sum.get(&req.surface_cell).copied().unwrap_or(0.0);
            let avail = floodplain_available_m3
                .get(req.surface_cell)
                .copied()
                .unwrap_or(0.0)
                .max(0.0);
            let alpha = if sum > 0.0 {
                (avail / sum).min(1.0)
            } else {
                0.0
            };
            let vol = ex.volume_to_floodplain_m3 * alpha;
            ex.volume_to_floodplain_m3 = vol;
            ex.discharge_m3_per_s = if dt_s > 0.0 { vol / dt_s } else { 0.0 };
            ex.river_volume_delta_m3 = -vol;
            ex.floodplain_volume_delta_m3 = vol;
        }
    }

    raw
}

/// Tabulated stage-hydraulics relationship exported per compiled cross-section cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageHydraulicsCurve {
    pub stages_m: Vec<f64>,
    pub area_m2: Vec<f64>,
    pub wetted_perimeter_m: Vec<f64>,
    pub top_width_m: Vec<f64>,
    pub conveyance: Vec<f64>,
}

impl StageHydraulicsCurve {
    /// Exact piecewise-quadratic flow area in m² at stage `stage_m` (integrating linear top width).
    pub fn stage_to_area(&self, stage_m: f64) -> f64 {
        if self.stages_m.is_empty() || self.area_m2.is_empty() {
            return 0.0;
        }
        if stage_m <= self.stages_m[0] {
            return self.area_m2[0];
        }
        let n = self.stages_m.len().min(self.area_m2.len());
        if stage_m >= self.stages_m[n - 1] {
            return self.area_m2[n - 1];
        }
        for i in 0..(n - 1) {
            let s0 = self.stages_m[i];
            let s1 = self.stages_m[i + 1];
            if stage_m >= s0 && stage_m <= s1 {
                let ds = stage_m - s0;
                let span = s1 - s0;
                if span.abs() <= 1e-12 {
                    return self.area_m2[i];
                }
                let t0 = self.top_width_m.get(i).copied().unwrap_or(0.0);
                let t1 = self.top_width_m.get(i + 1).copied().unwrap_or(t0);
                let t_at = t0 + (ds / span) * (t1 - t0);
                return self.area_m2[i] + 0.5 * (t0 + t_at) * ds;
            }
        }
        self.area_m2[n - 1]
    }

    /// Linearly interpolates top width in m at stage `stage_m`.
    pub fn stage_to_top_width(&self, stage_m: f64) -> f64 {
        interp_at_chainage(&self.stages_m, &self.top_width_m, stage_m)
    }

    /// Monotone inverse mapping flow area in m² back to stage in m (exact quadratic inversion).
    pub fn area_to_stage(&self, area_m2: f64) -> f64 {
        if self.stages_m.is_empty() || self.area_m2.is_empty() {
            return 0.0;
        }
        if area_m2 <= self.area_m2[0] {
            return self.stages_m[0];
        }
        let n = self.stages_m.len().min(self.area_m2.len());
        if area_m2 >= self.area_m2[n - 1] {
            return self.stages_m[n - 1];
        }
        for i in 0..(n - 1) {
            let a0 = self.area_m2[i];
            let a1 = self.area_m2[i + 1];
            if area_m2 >= a0 && area_m2 <= a1 {
                let da = area_m2 - a0;
                let s0 = self.stages_m[i];
                let s1 = self.stages_m[i + 1];
                let span = s1 - s0;
                if span.abs() <= 1e-12 || (a1 - a0).abs() <= 1e-12 {
                    return s0;
                }
                let t0 = self.top_width_m.get(i).copied().unwrap_or(0.0);
                let t1 = self.top_width_m.get(i + 1).copied().unwrap_or(t0);
                let slope = (t1 - t0) / span;
                // Solve 0.5 * slope * ds^2 + t0 * ds - da = 0 (cancellation-free Citardauq).
                let disc = (t0 * t0 + 2.0 * slope * da).max(0.0);
                let denom = t0 + disc.sqrt();
                let ds = if denom > 1e-12 {
                    (2.0 * da / denom).clamp(0.0, span)
                } else {
                    span * (da / (a1 - a0))
                };
                return s0 + ds;
            }
        }
        self.stages_m[n - 1]
    }
}

/// One compiled 1D channel cell preserving persistent atlas identity and bank crests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledAtlasCell {
    pub reach_id: String,
    pub chainage_m: f64,
    /// Bankfull top width in metres.
    pub width_m: f64,
    pub bed_elev_m: f64,
    pub bank_crest_left_m: f64,
    pub bank_crest_right_m: f64,
    pub manning_n: f64,
    /// Explicitly mapped 2D aquifer cell index, or `None` when mapping is disabled.
    pub aquifer_cell: Option<usize>,
    pub section_geometry: SectionGeometry,
    pub spatial_mapping: ReachSpatialMapping,
    pub stage_curve: StageHydraulicsCurve,
    pub spec: ReachCellSpec,
}

/// Solver-ready 1D branch compiled from an [`AtlasReach`] with downstream link topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledAtlasBranch {
    pub branch_index: usize,
    pub reach_id: String,
    pub river_id: String,
    pub basin_id: String,
    pub reach_class: ReachClass,
    pub upstream_node_id: String,
    pub downstream_node_id: String,
    pub chainage_m: Vec<f64>,
    pub cells: Vec<CompiledAtlasCell>,
    pub bank_interfaces: Vec<BankInterface>,
    pub downstream_branch: Option<usize>,
    pub confluence_cell: Option<usize>,
}

/// Computes wetted perimeter from a piecewise-linear cross-section profile at stage `eta_m`.
fn compute_wetted_perimeter(eta_m: f64, profile_sn: &[[f64; 2]]) -> f64 {
    let mut p = 0.0_f64;
    for pair in profile_sn.windows(2) {
        let [n0, z0] = pair[0];
        let [n1, z1] = pair[1];
        let d0 = eta_m - z0;
        let d1 = eta_m - z1;
        let seg_len = ((n1 - n0).powi(2) + (z1 - z0).powi(2)).sqrt();
        if seg_len == 0.0 {
            continue;
        }
        if d0 > 0.0 && d1 > 0.0 {
            p += seg_len;
        } else if d0 > 0.0 && d1 <= 0.0 {
            p += seg_len * (d0 / (d0 - d1));
        } else if d0 <= 0.0 && d1 > 0.0 {
            p += seg_len * (d1 / (d1 - d0));
        }
    }
    p
}

/// Derives explicit [`SectionGeometry`] separating bottom width from bankfull top width
/// and reporting the worst relative area error of the symmetric trapezoidal approximation.
pub fn derive_section_geometry(xs: &AtlasCrossSection) -> SectionGeometry {
    let bankfull_stage = xs.bank_crest_left_m.min(xs.bank_crest_right_m);
    let bankfull_depth_m = (bankfull_stage - xs.bed_elev_m).max(0.0);
    if bankfull_depth_m <= 1e-6 || xs.profile_sn.len() < 2 {
        let w = xs.width_m.max(0.0);
        return SectionGeometry {
            bottom_width_m: w,
            bankfull_width_m: w,
            bankfull_depth_m,
            side_slope_h_per_v: 0.0,
            max_trapezoid_area_rel_error: 0.0,
        };
    }

    let bed_tol = xs.bed_elev_m + 0.05 * bankfull_depth_m.max(0.1);
    let mut bed_min_n = f64::INFINITY;
    let mut bed_max_n = f64::NEG_INFINITY;
    for &[n, z] in &xs.profile_sn {
        if z <= bed_tol {
            bed_min_n = bed_min_n.min(n);
            bed_max_n = bed_max_n.max(n);
        }
    }
    let bed_width = if bed_max_n >= bed_min_n {
        (bed_max_n - bed_min_n).max(0.0)
    } else {
        0.0
    };
    let hyd_bf = reconstruct_cross_section_hydraulics(bankfull_stage, xs);
    let bankfull_width_m = if hyd_bf.wetted_width_m > 0.0 {
        hyd_bf.wetted_width_m
    } else {
        xs.width_m.max(bed_width)
    };
    let bottom_width_m = bed_width.max(0.0).min(bankfull_width_m);
    let side_slope_h_per_v =
        ((bankfull_width_m - bottom_width_m) / (2.0 * bankfull_depth_m)).max(0.0);

    let mut max_rel_err = 0.0_f64;
    for step in 1..=8 {
        let d = bankfull_depth_m * (step as f64 / 8.0);
        let eta = xs.bed_elev_m + d;
        let true_area = reconstruct_cross_section_hydraulics(eta, xs).flow_area_m2;
        let trap_area = (bottom_width_m + side_slope_h_per_v * d) * d;
        if true_area > 1e-9 {
            max_rel_err = max_rel_err.max((trap_area - true_area).abs() / true_area);
        }
    }

    SectionGeometry {
        bottom_width_m,
        bankfull_width_m,
        bankfull_depth_m,
        side_slope_h_per_v,
        max_trapezoid_area_rel_error: max_rel_err,
    }
}

/// Derives [`SectionGeometry`] and computes `max_trapezoid_area_rel_error` **after** clamping
/// `bottom_width_m` to at least `min_width_m`.
pub fn derive_section_geometry_clamped(
    xs: &AtlasCrossSection,
    min_width_m: f64,
) -> SectionGeometry {
    let mut g = derive_section_geometry(xs);
    let clamped_bottom = g.bottom_width_m.max(min_width_m.max(0.0));
    if clamped_bottom > g.bottom_width_m && g.bankfull_depth_m > 1e-6 && xs.profile_sn.len() >= 2 {
        g.bottom_width_m = clamped_bottom;
        let mut max_rel_err = 0.0_f64;
        for step in 1..=8 {
            let d = g.bankfull_depth_m * (step as f64 / 8.0);
            let eta = xs.bed_elev_m + d;
            let true_area = reconstruct_cross_section_hydraulics(eta, xs).flow_area_m2;
            let trap_area = (g.bottom_width_m + g.side_slope_h_per_v * d) * d;
            if true_area > 1e-9 {
                max_rel_err = max_rel_err.max((trap_area - true_area).abs() / true_area);
            }
        }
        g.max_trapezoid_area_rel_error = max_rel_err;
    } else {
        g.bottom_width_m = clamped_bottom;
    }
    g
}

/// Returns unit left-bank normal `(lon_per_m, lat_per_m)` along a reach segment at `s_m`.
fn interp_centerline_left_normal_deg_per_m(reach: &AtlasReach, s_m: f64) -> (f64, f64) {
    let n = reach.centerline.len().min(reach.chainage_m.len());
    if n < 2 {
        return (0.0, 0.0);
    }
    let mut seg = n - 2;
    for i in 0..(n - 1) {
        if s_m <= reach.chainage_m[i + 1] {
            seg = i;
            break;
        }
    }
    let lat_ref = 0.5 * (reach.centerline[seg][1] + reach.centerline[seg + 1][1]);
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * lat_ref.to_radians().cos().max(1e-6);
    let dx_m = (reach.centerline[seg + 1][0] - reach.centerline[seg][0]) * m_per_deg_lon;
    let dy_m = (reach.centerline[seg + 1][1] - reach.centerline[seg][1]) * m_per_deg_lat;
    let len_m = (dx_m * dx_m + dy_m * dy_m).sqrt();
    if len_m <= 1e-12 {
        return (0.0, 0.0);
    }
    // Left normal looking downstream: (-dy, dx) / len.
    ((-dy_m / len_m) / m_per_deg_lon, (dx_m / len_m) / m_per_deg_lat)
}

/// Resolves a cell index on an independent [`SurfaceGridMapping`].
fn resolve_surface_cell(
    mapping: SurfaceGridMapping,
    lat: f64,
    lon: f64,
) -> Option<usize> {
    match mapping {
        SurfaceGridMapping::Disabled => None,
        SurfaceGridMapping::Grid { cols, rows, geo } => {
            if cols == 0 || rows == 0 || geo.dlon_deg <= 0.0 || geo.dlat_deg <= 0.0 {
                return None;
            }
            let col_f = ((lon - geo.west_lon) / geo.dlon_deg).floor();
            let row_f = ((geo.north_lat - lat) / geo.dlat_deg).floor();
            if !col_f.is_finite()
                || !row_f.is_finite()
                || col_f < 0.0
                || row_f < 0.0
                || col_f >= cols as f64
                || row_f >= rows as f64
            {
                return None;
            }
            Some(row_f as usize * cols + col_f as usize)
        }
    }
}

/// Builds a [`StageHydraulicsCurve`] sampling bed, both bank crests, every profile vertex
/// elevation in range, and `n_levels` uniform subdivisions up to `crest_max + overbank_headroom_m`.
pub fn build_stage_hydraulics_curve(
    xs: &AtlasCrossSection,
    manning_n: f64,
    overbank_headroom_m: f64,
    n_levels: usize,
) -> StageHydraulicsCurve {
    let count = n_levels.max(2);
    let crest_max = xs.bank_crest_left_m.max(xs.bank_crest_right_m);
    let top_stage = crest_max + overbank_headroom_m.max(0.0);
    let span = (top_stage - xs.bed_elev_m).max(0.0);
    let safe_n = manning_n.max(1e-6);

    let mut raw_stages = Vec::with_capacity(count + xs.profile_sn.len() + 3);
    raw_stages.push(xs.bed_elev_m);
    raw_stages.push(xs.bank_crest_left_m);
    raw_stages.push(xs.bank_crest_right_m);
    raw_stages.push(top_stage);
    for &[_n, z] in &xs.profile_sn {
        if z.is_finite() && z >= xs.bed_elev_m && z <= top_stage {
            raw_stages.push(z);
        }
    }
    for i in 0..count {
        let frac = i as f64 / (count - 1) as f64;
        raw_stages.push(xs.bed_elev_m + frac * span);
    }
    raw_stages.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut unique_stages: Vec<f64> = Vec::with_capacity(raw_stages.len());
    for s in raw_stages {
        if unique_stages
            .last()
            .is_none_or(|prev| (s - *prev).abs() > 1e-9)
        {
            unique_stages.push(s);
        }
    }

    let mut stages_m = Vec::with_capacity(unique_stages.len());
    let mut area_m2 = Vec::with_capacity(unique_stages.len());
    let mut wetted_perimeter_m = Vec::with_capacity(unique_stages.len());
    let mut top_width_m = Vec::with_capacity(unique_stages.len());
    let mut conveyance = Vec::with_capacity(unique_stages.len());

    for eta in unique_stages {
        let hyd = reconstruct_cross_section_hydraulics(eta, xs);
        let wp = compute_wetted_perimeter(eta, &xs.profile_sn);
        let k = if wp > 1e-12 && hyd.flow_area_m2 > 0.0 {
            let rh = hyd.flow_area_m2 / wp;
            hyd.flow_area_m2 * rh.powf(2.0 / 3.0) / safe_n
        } else {
            0.0
        };
        stages_m.push(eta);
        area_m2.push(hyd.flow_area_m2);
        wetted_perimeter_m.push(wp);
        top_width_m.push(hyd.wetted_width_m);
        conveyance.push(k);
    }

    StageHydraulicsCurve {
        stages_m,
        area_m2,
        wetted_perimeter_m,
        top_width_m,
        conveyance,
    }
}

/// Interpolates `(lon, lat)` along a reach centerline at chainage `s_m`.
fn interp_centerline_lon_lat(reach: &AtlasReach, s_m: f64) -> (f64, f64) {
    let n = reach.centerline.len().min(reach.chainage_m.len());
    if n == 0 {
        return (0.0, 0.0);
    }
    if n == 1 || s_m <= reach.chainage_m[0] {
        return (reach.centerline[0][0], reach.centerline[0][1]);
    }
    if s_m >= reach.chainage_m[n - 1] {
        return (reach.centerline[n - 1][0], reach.centerline[n - 1][1]);
    }
    for i in 0..(n - 1) {
        let c0 = reach.chainage_m[i];
        let c1 = reach.chainage_m[i + 1];
        if s_m >= c0 && s_m <= c1 {
            let span = c1 - c0;
            let t = if span.abs() <= 1e-12 {
                0.0
            } else {
                (s_m - c0) / span
            };
            let lon =
                reach.centerline[i][0] + t * (reach.centerline[i + 1][0] - reach.centerline[i][0]);
            let lat =
                reach.centerline[i][1] + t * (reach.centerline[i + 1][1] - reach.centerline[i][1]);
            return (lon, lat);
        }
    }
    (reach.centerline[n - 1][0], reach.centerline[n - 1][1])
}

/// Resolves an aquifer cell index using `AquiferCellMapping`.
fn resolve_aquifer_cell(
    mapping: AquiferCellMapping,
    lat: f64,
    lon: f64,
    reach_id: &str,
    xs_idx: usize,
) -> Result<Option<usize>, String> {
    match mapping {
        AquiferCellMapping::Disabled => Ok(None),
        AquiferCellMapping::Grid { cols, rows, geo } => {
            if cols == 0 || rows == 0 || geo.dlon_deg <= 0.0 || geo.dlat_deg <= 0.0 {
                return Err(format!(
                    "invalid aquifer grid configuration for reach '{reach_id}' cross_section[{xs_idx}]"
                ));
            }
            let col_f = ((lon - geo.west_lon) / geo.dlon_deg).floor();
            let row_f = ((geo.north_lat - lat) / geo.dlat_deg).floor();
            if !col_f.is_finite()
                || !row_f.is_finite()
                || col_f < 0.0
                || row_f < 0.0
                || col_f >= cols as f64
                || row_f >= rows as f64
            {
                return Err(format!(
                    "reach '{reach_id}' cross_section[{xs_idx}] ({lat:.6}, {lon:.6}) falls outside aquifer grid {cols}x{rows}"
                ));
            }
            Ok(Some(row_f as usize * cols + col_f as usize))
        }
    }
}

/// Compiles a validated [`RiverAtlas`] into deterministically ordered solver-ready branches.
///
/// Rejects bifurcations (`out_degree > 1`), missing or zero-depth cross-sections, and
/// unresolvable aquifer mappings when `AquiferCellMapping::Grid` is enabled.
pub fn compile_atlas_to_reach_specs(
    atlas: &RiverAtlas,
    cfg: &AtlasNetworkCompileConfig,
) -> Result<Vec<CompiledAtlasBranch>, Vec<String>> {
    validate_river_atlas(atlas)?;

    let mut errors = Vec::new();
    let mut reach_by_upstream: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    for node in &atlas.nodes {
        indegree.insert(node.node_id.as_str(), 0);
    }
    for (idx, reach) in atlas.reaches.iter().enumerate() {
        reach_by_upstream
            .entry(reach.upstream_node_id.as_str())
            .or_default()
            .push(idx);
        *indegree.entry(reach.downstream_node_id.as_str()).or_insert(0) += 1;
    }
    for (&node_id, indices) in &mut reach_by_upstream {
        indices.sort_by(|&a, &b| atlas.reaches[a].reach_id.cmp(&atlas.reaches[b].reach_id));
        if indices.len() > 1 {
            errors.push(format!(
                "unsupported bifurcation at node '{node_id}' ({} outgoing reaches)",
                indices.len()
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    // Deterministic lexicographic Kahn topological sort.
    let mut ready: BTreeSet<&str> = indegree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut ordered_reach_indices = Vec::with_capacity(atlas.reaches.len());
    while let Some(node_id) = ready.pop_first() {
        if let Some(indices) = reach_by_upstream.get(node_id) {
            for &ridx in indices {
                ordered_reach_indices.push(ridx);
                let dn = atlas.reaches[ridx].downstream_node_id.as_str();
                if let Some(deg) = indegree.get_mut(dn) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(dn);
                    }
                }
            }
        }
    }

    let mut branch_by_upstream: BTreeMap<&str, usize> = BTreeMap::new();
    for (branch_index, &ridx) in ordered_reach_indices.iter().enumerate() {
        let up = atlas.reaches[ridx].upstream_node_id.as_str();
        branch_by_upstream.insert(up, branch_index);
    }

    let mut branches = Vec::with_capacity(ordered_reach_indices.len());
    for (branch_index, &ridx) in ordered_reach_indices.iter().enumerate() {
        let reach = &atlas.reaches[ridx];
        if reach.cross_sections.is_empty() {
            errors.push(format!(
                "reach '{}' has no cross-sections; cannot compile solver geometry",
                reach.reach_id
            ));
            continue;
        }

        let downstream_branch = branch_by_upstream
            .get(reach.downstream_node_id.as_str())
            .copied();
        let confluence_cell = downstream_branch.map(|_| 0usize);

        let n = reach.cross_sections.len();
        let start_c = reach.chainage_m.first().copied().unwrap_or(0.0);
        let end_c = reach
            .chainage_m
            .last()
            .copied()
            .unwrap_or(reach.cross_sections[n - 1].chainage_m);
        let cell_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
        let mut cells = Vec::with_capacity(n);
        let mut bank_interfaces = Vec::with_capacity(n * 2);

        for (i, xs) in reach.cross_sections.iter().enumerate() {
            let crest_max = xs.bank_crest_left_m.max(xs.bank_crest_right_m);
            let bankfull_depth_m = crest_max - xs.bed_elev_m;
            if bankfull_depth_m <= 0.0 {
                errors.push(format!(
                    "reach '{}' cross_section[{i}] has non-positive bankfull depth ({bankfull_depth_m})",
                    reach.reach_id
                ));
                continue;
            }

            let (lon, lat) = interp_centerline_lon_lat(reach, xs.chainage_m);
            let aquifer_cell =
                match resolve_aquifer_cell(cfg.aquifer_mapping, lat, lon, &reach.reach_id, i) {
                    Ok(opt) => opt,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };
            let (spec_aquifer_cell, conductance) = match aquifer_cell {
                Some(idx) => (idx, cfg.default_conductance_m2_per_s),
                None => (0, 0.0),
            };

            let left_bound = if i == 0 {
                start_c.min(xs.chainage_m)
            } else {
                0.5 * (reach.cross_sections[i - 1].chainage_m + xs.chainage_m)
            };
            let right_bound = if i + 1 == n {
                end_c.max(xs.chainage_m)
            } else {
                0.5 * (xs.chainage_m + reach.cross_sections[i + 1].chainage_m)
            };
            let length_m = (right_bound - left_bound).abs().max(cfg.min_length_m);
            let section_geometry = derive_section_geometry_clamped(xs, cfg.min_width_m);
            let bottom_width_m = section_geometry.bottom_width_m;
            let top_width_m = section_geometry.bankfull_width_m.max(bottom_width_m);
            let half_w_m = 0.5 * top_width_m;
            let max_depth_m = bankfull_depth_m + cfg.overbank_headroom_m.max(0.0);
            let stage_curve = build_stage_hydraulics_curve(
                xs,
                cfg.default_manning_n,
                cfg.overbank_headroom_m,
                9,
            );

            // Resolve surface center and independent left/right bank cells via surface_mapping
            // (completely decoupled from aquifer_mapping).
            let (n_lon_per_m, n_lat_per_m) =
                interp_centerline_left_normal_deg_per_m(reach, xs.chainage_m);
            let center_surface_cell = resolve_surface_cell(cfg.surface_mapping, lat, lon);
            let left_surface_cell = resolve_surface_cell(
                cfg.surface_mapping,
                lat + n_lat_per_m * half_w_m,
                lon + n_lon_per_m * half_w_m,
            );
            let right_surface_cell = resolve_surface_cell(
                cfg.surface_mapping,
                lat - n_lat_per_m * half_w_m,
                lon - n_lon_per_m * half_w_m,
            );

            let surface_cells = center_surface_cell
                .map(|sc| {
                    vec![SurfaceCellLink {
                        surface_cell: sc,
                        weight: 1.0,
                    }]
                })
                .unwrap_or_default();
            let left_bank_links = left_surface_cell
                .map(|sc| {
                    vec![BankLink {
                        surface_cell: sc,
                        crest_m: xs.bank_crest_left_m,
                        interface_length_m: length_m,
                    }]
                })
                .unwrap_or_default();
            let right_bank_links = right_surface_cell
                .map(|sc| {
                    vec![BankLink {
                        surface_cell: sc,
                        crest_m: xs.bank_crest_right_m,
                        interface_length_m: length_m,
                    }]
                })
                .unwrap_or_default();

            bank_interfaces.push(BankInterface {
                reach_id: reach.reach_id.clone(),
                side: BankSide::Left,
                chainage_start_m: left_bound,
                chainage_end_m: right_bound,
                surface_cell: left_surface_cell,
                crest_m: xs.bank_crest_left_m,
                interface_length_m: length_m,
                discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
            });
            bank_interfaces.push(BankInterface {
                reach_id: reach.reach_id.clone(),
                side: BankSide::Right,
                chainage_start_m: left_bound,
                chainage_end_m: right_bound,
                surface_cell: right_surface_cell,
                crest_m: xs.bank_crest_right_m,
                interface_length_m: length_m,
                discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
            });

            cells.push(CompiledAtlasCell {
                reach_id: reach.reach_id.clone(),
                chainage_m: xs.chainage_m,
                width_m: top_width_m,
                bed_elev_m: xs.bed_elev_m,
                bank_crest_left_m: xs.bank_crest_left_m,
                bank_crest_right_m: xs.bank_crest_right_m,
                manning_n: cfg.default_manning_n,
                aquifer_cell,
                section_geometry,
                spatial_mapping: ReachSpatialMapping {
                    groundwater_cell: aquifer_cell,
                    surface_cells,
                    left_bank_links,
                    right_bank_links,
                },
                stage_curve,
                spec: ReachCellSpec {
                    id: format!("{}:{i}", reach.reach_id),
                    length_m,
                    width_m: bottom_width_m,
                    side_slope_h_per_v: section_geometry.side_slope_h_per_v,
                    bed_elevation_m: xs.bed_elev_m,
                    maximum_depth_m: max_depth_m,
                    manning_n: cfg.default_manning_n,
                    initial_depth_m: cfg.default_initial_depth_m.min(max_depth_m),
                    aquifer_cell: spec_aquifer_cell,
                    conductance_m2_per_s: conductance,
                },
            });
        }

        branches.push(CompiledAtlasBranch {
            branch_index,
            reach_id: reach.reach_id.clone(),
            river_id: reach.river_id.clone(),
            basin_id: reach.basin_id.clone(),
            reach_class: reach.reach_class,
            upstream_node_id: reach.upstream_node_id.clone(),
            downstream_node_id: reach.downstream_node_id.clone(),
            chainage_m: cell_chainages,
            cells,
            bank_interfaces,
            downstream_branch,
            confluence_cell,
        });
    }

    if errors.is_empty() {
        Ok(branches)
    } else {
        Err(errors)
    }
}

/// Linearly interpolates elevation `z(n)` from a cross-section profile `[[n_m, z_m], ...]`.
fn sample_profile_elevation(profile_sn: &[[f64; 2]], n_m: f64, fallback_bed_m: f64) -> f64 {
    if profile_sn.is_empty() {
        return fallback_bed_m;
    }
    if n_m <= profile_sn[0][0] {
        return profile_sn[0][1];
    }
    let last = profile_sn.len() - 1;
    if n_m >= profile_sn[last][0] {
        return profile_sn[last][1];
    }
    for pair in profile_sn.windows(2) {
        let [n0, z0] = pair[0];
        let [n1, z1] = pair[1];
        if n_m >= n0 && n_m <= n1 {
            let span = n1 - n0;
            if span.abs() <= 1e-12 {
                return 0.5 * (z0 + z1);
            }
            let t = (n_m - n0) / span;
            return z0 + t * (z1 - z0);
        }
    }
    fallback_bed_m
}

/// Linearly interpolates a scalar series at `s_m` along monotonically increasing `chainage_m`.
fn interp_at_chainage(chainage_m: &[f64], values: &[f64], s_m: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    if values.len() == 1 || chainage_m.len() <= 1 {
        return values[0];
    }
    if s_m <= chainage_m[0] {
        return values[0];
    }
    let n = chainage_m.len().min(values.len());
    if s_m >= chainage_m[n - 1] {
        return values[n - 1];
    }
    for i in 0..(n - 1) {
        let c0 = chainage_m[i];
        let c1 = chainage_m[i + 1];
        if s_m >= c0 && s_m <= c1 {
            let span = c1 - c0;
            let t = if span.abs() <= 1e-12 {
                0.0
            } else {
                (s_m - c0) / span
            };
            return values[i] + t * (values[i + 1] - values[i]);
        }
    }
    values[n - 1]
}

/// Bank side relative to downstream flow direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BankSide {
    Left,
    Right,
}

/// Explicit 1D-to-2D bank overtopping exchange interface emitted when `stage_m > bank_crest_m`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BankOvertopInterface {
    pub reach_id: String,
    pub chainage_m: f64,
    pub side: BankSide,
    pub stage_m: f64,
    pub bank_crest_m: f64,
    pub overtop_head_m: f64,
}

/// Output of in-channel 2D depth reconstruction with explicit overtop exchange interfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorridorInundationResult {
    pub depths_m: Vec<f32>,
    pub ownership: HydraulicOwnershipGrid,
    pub overtop_interfaces: Vec<BankOvertopInterface>,
}

/// Projects `(lon, lat)` onto a reach centerline polyline returning `(chainage_m, signed_n_m)`.
fn project_to_centerline(
    reach: &AtlasReach,
    lat: f64,
    lon: f64,
    m_per_deg_lat: f64,
    m_per_deg_lon: f64,
) -> (f64, f64) {
    let px = (lon - reach.centerline[0][0]) * m_per_deg_lon;
    let py = (lat - reach.centerline[0][1]) * m_per_deg_lat;
    let mut best_dist_sq = f64::INFINITY;
    let mut best_n_m = 0.0_f64;
    let mut best_s_m = 0.0_f64;

    for seg in 0..(reach.centerline.len() - 1) {
        let x0 = (reach.centerline[seg][0] - reach.centerline[0][0]) * m_per_deg_lon;
        let y0 = (reach.centerline[seg][1] - reach.centerline[0][1]) * m_per_deg_lat;
        let x1 = (reach.centerline[seg + 1][0] - reach.centerline[0][0]) * m_per_deg_lon;
        let y1 = (reach.centerline[seg + 1][1] - reach.centerline[0][1]) * m_per_deg_lat;
        let dx = x1 - x0;
        let dy = y1 - y0;
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 1e-12 {
            (((px - x0) * dx + (py - y0) * dy) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cx = x0 + t * dx;
        let cy = y0 + t * dy;
        let vx = px - cx;
        let vy = py - cy;
        let dist_sq = vx * vx + vy * vy;
        if dist_sq < best_dist_sq {
            best_dist_sq = dist_sq;
            // Cross product sign: positive = left bank looking downstream.
            let cross = dx * vy - dy * vx;
            best_n_m = if cross >= 0.0 {
                dist_sq.sqrt()
            } else {
                -dist_sq.sqrt()
            };
            best_s_m =
                reach.chainage_m[seg] + t * (reach.chainage_m[seg + 1] - reach.chainage_m[seg]);
        }
    }

    (best_s_m, best_n_m)
}

/// Reconstructs **in-channel** 2D water depths from 1D longitudinal stages.
///
/// Restricts painted depths strictly to the bank corridor (`|n| <= width_m / 2`) using
/// `h(s, n) = (eta(s) - z(s, n)).max(0.0)`. Does **not** paint unphysical flat depths onto
/// external floodplain cells; instead emits explicit [`BankOvertopInterface`] records wherever
/// `eta(s)` exceeds `bank_crest_left_m` or `bank_crest_right_m` for coupled 1D-2D exchange.
/// Masked ocean cells are marked with `excluded_fraction = 1.0`.
pub fn reconstruct_corridor_inundation(
    reach: &AtlasReach,
    stages_m: &[f64],
    grid: &GridSpec,
    geo: &GridGeoTransform,
    ocean_mask: Option<&[bool]>,
) -> CorridorInundationResult {
    let rows = grid.rows;
    let cols = grid.columns;
    let total = rows.saturating_mul(cols);
    let mut depths_m = vec![0.0_f32; total];
    let ownership = compute_geometric_ownership_bitset(reach, grid, geo, ocean_mask, 8)
        .to_ownership_grid();
    let mut overtop_interfaces = Vec::new();

    if reach.centerline.len() < 2
        || reach.chainage_m.len() != reach.centerline.len()
        || reach.cross_sections.is_empty()
        || stages_m.is_empty()
    {
        return CorridorInundationResult {
            depths_m,
            ownership,
            overtop_interfaces,
        };
    }

    let ref_lat = reach.centerline[0][1];
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * ref_lat.to_radians().cos().max(1e-6);

    let xs_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
    let xs_widths: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.width_m).collect();
    let xs_beds: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.bed_elev_m).collect();

    let stage_chainages: &[f64] = if stages_m.len() == reach.chainage_m.len() {
        &reach.chainage_m
    } else if stages_m.len() == xs_chainages.len() {
        &xs_chainages
    } else {
        &reach.chainage_m
    };

    // Emit explicit independent left/right bank overtop exchange interfaces.
    for xs in &reach.cross_sections {
        let eta_m = if stages_m.len() == 1 {
            stages_m[0]
        } else {
            interp_at_chainage(stage_chainages, stages_m, xs.chainage_m)
        };
        if eta_m > xs.bank_crest_left_m {
            overtop_interfaces.push(BankOvertopInterface {
                reach_id: reach.reach_id.clone(),
                chainage_m: xs.chainage_m,
                side: BankSide::Left,
                stage_m: eta_m,
                bank_crest_m: xs.bank_crest_left_m,
                overtop_head_m: eta_m - xs.bank_crest_left_m,
            });
        }
        if eta_m > xs.bank_crest_right_m {
            overtop_interfaces.push(BankOvertopInterface {
                reach_id: reach.reach_id.clone(),
                chainage_m: xs.chainage_m,
                side: BankSide::Right,
                stage_m: eta_m,
                bank_crest_m: xs.bank_crest_right_m,
                overtop_head_m: eta_m - xs.bank_crest_right_m,
            });
        }
    }

    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            if let Some(mask) = ocean_mask
                && mask.get(idx).copied().unwrap_or(false)
            {
                continue;
            }

            let (lat, lon) = geo.cell_center_lat_lon(col, row);
            let (best_s_m, best_n_m) =
                project_to_centerline(reach, lat, lon, m_per_deg_lat, m_per_deg_lon);

            let width_m = interp_at_chainage(&xs_chainages, &xs_widths, best_s_m).max(0.0);
            let half_w_m = 0.5 * width_m;
            if best_n_m.abs() > half_w_m {
                continue;
            }

            let eta_m = if stages_m.len() == 1 {
                stages_m[0]
            } else {
                interp_at_chainage(stage_chainages, stages_m, best_s_m)
            };
            let bed_m = interp_at_chainage(&xs_chainages, &xs_beds, best_s_m);
            let nearest_xs = reach
                .cross_sections
                .iter()
                .min_by(|a, b| {
                    (a.chainage_m - best_s_m)
                        .abs()
                        .partial_cmp(&(b.chainage_m - best_s_m).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap();
            let z_m = sample_profile_elevation(&nearest_xs.profile_sn, best_n_m, bed_m);
            let h_m = (eta_m - z_m).max(0.0);
            if h_m > 0.0 {
                depths_m[idx] = h_m as f32;
            }
        }
    }

    CorridorInundationResult {
        depths_m,
        ownership,
        overtop_interfaces,
    }
}

/// **Screening-only** geometric buffer visualizing potential bank-overtop proximity.
///
/// Never use as physical flood extent or volume accounting; use a coupled 1D-2D floodplain
/// solver driven by [`CorridorInundationResult::overtop_interfaces`] for physical inundation.
pub fn reconstruct_corridor_screening_buffer(
    reach: &AtlasReach,
    stages_m: &[f64],
    grid: &GridSpec,
    geo: &GridGeoTransform,
    ocean_mask: Option<&[bool]>,
    buffer_m: f64,
) -> Vec<bool> {
    let rows = grid.rows;
    let cols = grid.columns;
    let mut flagged = vec![false; rows.saturating_mul(cols)];
    if reach.centerline.len() < 2
        || reach.chainage_m.len() != reach.centerline.len()
        || reach.cross_sections.is_empty()
        || stages_m.is_empty()
        || buffer_m <= 0.0
    {
        return flagged;
    }

    let ref_lat = reach.centerline[0][1];
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * ref_lat.to_radians().cos().max(1e-6);
    let xs_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
    let xs_widths: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.width_m).collect();
    let xs_left: Vec<f64> = reach
        .cross_sections
        .iter()
        .map(|xs| xs.bank_crest_left_m)
        .collect();
    let xs_right: Vec<f64> = reach
        .cross_sections
        .iter()
        .map(|xs| xs.bank_crest_right_m)
        .collect();
    let stage_chainages: &[f64] = if stages_m.len() == reach.chainage_m.len() {
        &reach.chainage_m
    } else if stages_m.len() == xs_chainages.len() {
        &xs_chainages
    } else {
        &reach.chainage_m
    };

    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            if let Some(mask) = ocean_mask
                && mask.get(idx).copied().unwrap_or(false)
            {
                continue;
            }
            let (lat, lon) = geo.cell_center_lat_lon(col, row);
            let (best_s_m, best_n_m) =
                project_to_centerline(reach, lat, lon, m_per_deg_lat, m_per_deg_lon);
            let half_w_m = 0.5 * interp_at_chainage(&xs_chainages, &xs_widths, best_s_m).max(0.0);
            if best_n_m.abs() <= half_w_m || best_n_m.abs() > half_w_m + buffer_m {
                continue;
            }
            let eta_m = if stages_m.len() == 1 {
                stages_m[0]
            } else {
                interp_at_chainage(stage_chainages, stages_m, best_s_m)
            };
            let crest = if best_n_m > 0.0 {
                interp_at_chainage(&xs_chainages, &xs_left, best_s_m)
            } else {
                interp_at_chainage(&xs_chainages, &xs_right, best_s_m)
            };
            if eta_m > crest {
                flagged[idx] = true;
            }
        }
    }

    flagged
}

/// Computes physical geometric channel ownership fraction per cell via stratified subcell
/// quadrature over the curved bank corridor (`|n| <= width_m / 2`).
///
/// Decoupled completely from instantaneous water depth so dry channels still retain their
/// physical channel footprint. Masked ocean cells are assigned `excluded_fraction = 1.0`.
pub fn compute_geometric_channel_ownership(
    reach: &AtlasReach,
    grid: &GridSpec,
    geo: &GridGeoTransform,
    ocean_mask: Option<&[bool]>,
    subcell_n: usize,
) -> HydraulicOwnershipGrid {
    let rows = grid.rows;
    let cols = grid.columns;
    let mut out = ChannelOwnershipGrid::new_surface(rows, cols);
    if reach.centerline.len() < 2
        || reach.chainage_m.len() != reach.centerline.len()
        || reach.cross_sections.is_empty()
    {
        return out;
    }

    let n_sub = subcell_n.max(4);
    let total_sub = (n_sub * n_sub) as f64;
    let ref_lat = reach.centerline[0][1];
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * ref_lat.to_radians().cos().max(1e-6);

    let xs_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
    let xs_widths: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.width_m).collect();
    let max_half_w_m = xs_widths.iter().copied().fold(0.0_f64, f64::max) * 0.5;
    let pad_lat = (max_half_w_m + grid.dy_m) / m_per_deg_lat;
    let pad_lon = (max_half_w_m + grid.dx_m) / m_per_deg_lon;

    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    for &[lon, lat] in &reach.centerline {
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
    }

    for row in 0..rows {
        let cell_north = geo.north_lat - row as f64 * geo.dlat_deg;
        let cell_south = cell_north - geo.dlat_deg;
        for col in 0..cols {
            let idx = row * cols + col;
            if let Some(mask) = ocean_mask
                && mask.get(idx).copied().unwrap_or(false)
            {
                let _ = out.set(
                    row,
                    col,
                    ChannelOwnershipCell {
                        ownership: HydraulicOwnership::Surface2D,
                        channel_fraction: 0.0,
                        surface_fraction: 0.0,
                        excluded_fraction: 1.0,
                        reach_id: None,
                    },
                );
                continue;
            }

            let cell_west = geo.west_lon + col as f64 * geo.dlon_deg;
            let cell_east = cell_west + geo.dlon_deg;
            if cell_east < min_lon - pad_lon
                || cell_west > max_lon + pad_lon
                || cell_north < min_lat - pad_lat
                || cell_south > max_lat + pad_lat
            {
                continue;
            }

            let mut hits = 0usize;
            for sy in 0..n_sub {
                let lat = cell_north - (sy as f64 + 0.5) / n_sub as f64 * geo.dlat_deg;
                for sx in 0..n_sub {
                    let lon = cell_west + (sx as f64 + 0.5) / n_sub as f64 * geo.dlon_deg;
                    let (s_m, n_m) =
                        project_to_centerline(reach, lat, lon, m_per_deg_lat, m_per_deg_lon);
                    let half_w = 0.5 * interp_at_chainage(&xs_chainages, &xs_widths, s_m).max(0.0);
                    if n_m.abs() <= half_w {
                        hits += 1;
                    }
                }
            }

            if hits > 0 {
                let f_1d = (hits as f64 / total_sub).clamp(0.0, 1.0);
                let f_2d = (1.0 - f_1d).max(0.0);
                let ownership = if f_2d <= OWNERSHIP_FRACTION_TOL {
                    HydraulicOwnership::Channel1D
                } else {
                    HydraulicOwnership::CoupledInterface
                };
                let _ = out.set(
                    row,
                    col,
                    ChannelOwnershipCell {
                        ownership,
                        channel_fraction: f_1d,
                        surface_fraction: f_2d,
                        excluded_fraction: 0.0,
                        reach_id: Some(reach.reach_id.clone()),
                    },
                );
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_xs() -> AtlasCrossSection {
        // Trapezoidal channel: bed at 10.0 from n=-2..2, sloping to 12.0 at n=-6 and n=6.
        AtlasCrossSection {
            chainage_m: 100.0,
            width_m: 12.0,
            bed_elev_m: 10.0,
            bank_crest_left_m: 12.0,
            bank_crest_right_m: 12.0,
            profile_sn: vec![[-6.0, 12.0], [-2.0, 10.0], [2.0, 10.0], [6.0, 12.0]],
            provenance: GeometryProvenance::Measured,
        }
    }

    fn sample_atlas() -> RiverAtlas {
        let mut atlas = RiverAtlas::new(1);
        atlas.nodes = vec![
            AtlasNode {
                node_id: "n0".into(),
                kind: AtlasNodeKind::Headwater,
                lat: 1.0,
                lon: 2.0,
                upstream_reaches: vec![],
                downstream_reaches: vec!["r0".into()],
            },
            AtlasNode {
                node_id: "n1".into(),
                kind: AtlasNodeKind::Outlet,
                lat: 1.01,
                lon: 2.01,
                upstream_reaches: vec!["r0".into()],
                downstream_reaches: vec![],
            },
        ];
        atlas.reaches = vec![AtlasReach {
            reach_id: "r0".into(),
            river_id: "riv0".into(),
            basin_id: "b0".into(),
            name: "Main Stem".into(),
            reach_class: ReachClass::R2Dynamic1D,
            upstream_node_id: "n0".into(),
            downstream_node_id: "n1".into(),
            centerline: vec![[2.0, 1.0], [2.01, 1.01]],
            left_bank: vec![[1.999, 1.0], [2.009, 1.01]],
            right_bank: vec![[2.001, 1.0], [2.011, 1.01]],
            water_polygon: Some(vec![vec![
                [1.999, 1.0],
                [2.001, 1.0],
                [2.011, 1.01],
                [2.009, 1.01],
                [1.999, 1.0],
            ]]),
            chainage_m: vec![0.0, 1500.0],
            cross_sections: vec![sample_xs()],
            uncertainty: GeometryUncertainty {
                horizontal_m: 5.0,
                vertical_m: 0.25,
                width_rel: 0.1,
            },
        }];
        atlas.gauge_snaps = vec![AtlasGaugeSnap {
            gauge_id: "g0".into(),
            reach_id: "r0".into(),
            chainage_m: 500.0,
            snap_distance_m: 12.5,
            provenance: GeometryProvenance::Derived,
        }];
        atlas
    }

    #[test]
    fn reconstructs_depth_width_and_area_from_1d_stage() {
        let xs = sample_xs();
        // Stage halfway up the banks: eta = 11.0 m.
        // Shoreline at n = -4 and n = +4 -> wetted width = 8.0 m.
        // Trapezoid area = 0.5 * (4.0 + 8.0) * 1.0 = 6.0 m^2.
        let hyd = reconstruct_cross_section_hydraulics(11.0, &xs);
        assert_eq!(hyd.depths, vec![(-6.0, 0.0), (-2.0, 1.0), (2.0, 1.0), (6.0, 0.0)]);
        assert!((hyd.wetted_width_m - 8.0).abs() < 1e-12);
        assert!((hyd.flow_area_m2 - 6.0).abs() < 1e-12);
        assert!((hyd.max_depth_m - 1.0).abs() < 1e-12);

        // Below bed -> fully dry.
        let dry = reconstruct_cross_section_hydraulics(9.5, &xs);
        assert_eq!(dry.wetted_width_m, 0.0);
        assert_eq!(dry.flow_area_m2, 0.0);
        assert_eq!(dry.max_depth_m, 0.0);
    }

    #[test]
    fn ownership_grid_validates_partition_reconciles_and_checks_volume() {
        let mut grid = ChannelOwnershipGrid::new_surface(2, 2);
        assert!(grid.validate_ownership_fractions().is_ok());

        grid.set(
            0,
            1,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::CoupledInterface,
                channel_fraction: 0.4,
                surface_fraction: 0.5,
                excluded_fraction: 0.1,
                reach_id: Some("r0".into()),
            },
        )
        .unwrap();
        assert!(grid.validate_ownership_fractions().is_ok());

        grid.set(
            1,
            0,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Channel1D,
                channel_fraction: 0.7,
                surface_fraction: 0.5,
                excluded_fraction: 0.0,
                reach_id: Some("r0".into()),
            },
        )
        .unwrap();
        let errs = grid.validate_ownership_fractions().unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("does not sum to 1.0"));

        // Multi-reach basin reconciliation prevents cross-reach double-counting.
        let mut g1 = ChannelOwnershipGrid::new_surface(1, 2);
        g1.set(
            0,
            0,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Channel1D,
                channel_fraction: 0.7,
                surface_fraction: 0.3,
                excluded_fraction: 0.0,
                reach_id: Some("r_a".into()),
            },
        )
        .unwrap();
        let mut g2 = ChannelOwnershipGrid::new_surface(1, 2);
        g2.set(
            0,
            0,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Channel1D,
                channel_fraction: 0.6,
                surface_fraction: 0.4,
                excluded_fraction: 0.0,
                reach_id: Some("r_b".into()),
            },
        )
        .unwrap();
        g2.set(
            0,
            1,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Surface2D,
                channel_fraction: 0.0,
                surface_fraction: 0.0,
                excluded_fraction: 1.0,
                reach_id: None,
            },
        )
        .unwrap();
        let reconciled = reconcile_basin_ownership(&[g1, g2]).unwrap();
        assert!(reconciled.validate_ownership_fractions().is_ok());
        assert!((reconciled.get(0, 0).unwrap().channel_fraction - 1.0).abs() < 1e-6);
        assert!((reconciled.get(0, 0).unwrap().surface_fraction - 0.0).abs() < 1e-6);
        assert!((reconciled.excluded_fraction[1] - 1.0).abs() < 1e-6);

        // Scalar water-volume conservation residual check.
        assert!(check_water_volume_conservation(100.0, 120.0, 30.0, 10.0, 1e-6).is_ok());
        assert!(check_water_volume_conservation(100.0, 125.0, 30.0, 10.0, 1e-3).is_err());
    }

    #[test]
    fn validate_accepts_valid_atlas_and_rejects_defects() {
        let atlas = sample_atlas();
        let report = validate_river_atlas(&atlas).unwrap();
        assert_eq!(report.node_count, 2);
        assert_eq!(report.reach_count, 1);
        assert_eq!(report.cross_section_count, 1);
        assert_eq!(report.gauge_snap_count, 1);

        // Cycle detection.
        let mut cyclic = sample_atlas();
        cyclic.reaches.push(AtlasReach {
            reach_id: "r1".into(),
            river_id: "riv0".into(),
            basin_id: "b0".into(),
            name: "Back Loop".into(),
            reach_class: ReachClass::R1Narrow1D,
            upstream_node_id: "n1".into(),
            downstream_node_id: "n0".into(),
            centerline: vec![[2.01, 1.01], [2.0, 1.0]],
            left_bank: vec![[2.009, 1.01], [1.999, 1.0]],
            right_bank: vec![[2.011, 1.01], [2.001, 1.0]],
            water_polygon: None,
            chainage_m: vec![0.0, 100.0],
            cross_sections: vec![],
            uncertainty: GeometryUncertainty {
                horizontal_m: 1.0,
                vertical_m: 0.1,
                width_rel: 0.05,
            },
        });
        let errs = validate_river_atlas(&cyclic).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("directed cycle")));

        // Dangling refs, non-monotonic chainage, and bank crest below bed.
        let mut broken = sample_atlas();
        broken.reaches[0].chainage_m = vec![100.0, 50.0];
        broken.reaches[0].cross_sections[0].bank_crest_left_m = 9.0;
        broken.nodes[0].downstream_reaches.push("missing_r".into());
        broken.gauge_snaps[0].reach_id = "missing_r".into();
        let errs = validate_river_atlas(&broken).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("not strictly increasing")));
        assert!(errs.iter().any(|e| e.contains("bank_crest_left_m")));
        assert!(errs.iter().any(|e| e.contains("missing downstream reach")));
        assert!(errs.iter().any(|e| e.contains("missing reach_id")));
    }

    #[test]
    fn river_atlas_json_round_trip() {
        let atlas = sample_atlas();
        let json = serde_json::to_string(&atlas).unwrap();
        let decoded: RiverAtlas = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, atlas);
    }

    #[test]
    fn compile_atlas_preserves_chainage_identity_and_topology() {
        let mut atlas = RiverAtlas::new(2);
        atlas.nodes = vec![
            AtlasNode {
                node_id: "n_up".into(),
                kind: AtlasNodeKind::Headwater,
                lat: 1.0,
                lon: 2.0,
                upstream_reaches: vec![],
                downstream_reaches: vec!["r_up".into()],
            },
            AtlasNode {
                node_id: "n_mid".into(),
                kind: AtlasNodeKind::Confluence,
                lat: 1.005,
                lon: 2.0,
                upstream_reaches: vec!["r_up".into()],
                downstream_reaches: vec!["r_dn".into()],
            },
            AtlasNode {
                node_id: "n_out".into(),
                kind: AtlasNodeKind::Outlet,
                lat: 1.01,
                lon: 2.0,
                upstream_reaches: vec!["r_dn".into()],
                downstream_reaches: vec![],
            },
        ];
        atlas.reaches = vec![
            AtlasReach {
                reach_id: "r_dn".into(),
                river_id: "riv0".into(),
                basin_id: "b0".into(),
                name: "Lower".into(),
                reach_class: ReachClass::R2Dynamic1D,
                upstream_node_id: "n_mid".into(),
                downstream_node_id: "n_out".into(),
                centerline: vec![[2.0, 1.005], [2.0, 1.01]],
                left_bank: vec![[1.999, 1.005], [1.999, 1.01]],
                right_bank: vec![[2.001, 1.005], [2.001, 1.01]],
                water_polygon: None,
                chainage_m: vec![0.0, 500.0],
                cross_sections: vec![AtlasCrossSection {
                    chainage_m: 250.0,
                    width_m: 30.0,
                    bed_elev_m: 2.0,
                    bank_crest_left_m: 5.0,
                    bank_crest_right_m: 6.5,
                    profile_sn: vec![[-15.0, 5.0], [0.0, 2.0], [15.0, 6.5]],
                    provenance: GeometryProvenance::Measured,
                }],
                uncertainty: GeometryUncertainty {
                    horizontal_m: 2.0,
                    vertical_m: 0.2,
                    width_rel: 0.05,
                },
            },
            AtlasReach {
                reach_id: "r_up".into(),
                river_id: "riv0".into(),
                basin_id: "b0".into(),
                name: "Upper".into(),
                reach_class: ReachClass::R1Narrow1D,
                upstream_node_id: "n_up".into(),
                downstream_node_id: "n_mid".into(),
                centerline: vec![[2.0, 1.0], [2.0, 1.005]],
                left_bank: vec![[1.999, 1.0], [1.999, 1.005]],
                right_bank: vec![[2.001, 1.0], [2.001, 1.005]],
                water_polygon: None,
                chainage_m: vec![0.0, 500.0],
                cross_sections: vec![
                    AtlasCrossSection {
                        chainage_m: 100.0,
                        width_m: 18.0,
                        bed_elev_m: 8.0,
                        bank_crest_left_m: 11.0,
                        bank_crest_right_m: 12.0,
                        profile_sn: vec![[-9.0, 11.0], [0.0, 8.0], [9.0, 12.0]],
                        provenance: GeometryProvenance::Measured,
                    },
                    AtlasCrossSection {
                        chainage_m: 400.0,
                        width_m: 22.0,
                        bed_elev_m: 5.0,
                        bank_crest_left_m: 8.0,
                        bank_crest_right_m: 9.0,
                        profile_sn: vec![[-11.0, 8.0], [0.0, 5.0], [11.0, 9.0]],
                        provenance: GeometryProvenance::Measured,
                    },
                ],
                uncertainty: GeometryUncertainty {
                    horizontal_m: 2.0,
                    vertical_m: 0.2,
                    width_rel: 0.05,
                },
            },
        ];

        let cfg = AtlasNetworkCompileConfig::default();
        let branches = compile_atlas_to_reach_specs(&atlas, &cfg).unwrap();
        assert_eq!(branches.len(), 2);
        // Topological order puts upstream r_up before downstream r_dn.
        assert_eq!(branches[0].reach_id, "r_up");
        assert_eq!(branches[0].downstream_branch, Some(1));
        assert_eq!(branches[0].confluence_cell, Some(0));
        assert_eq!(branches[0].chainage_m, vec![100.0, 400.0]);
        assert!((branches[0].cells[0].width_m - 15.75).abs() < 1e-9);
        assert_eq!(branches[0].cells[0].bank_crest_left_m, 11.0);
        assert_eq!(branches[0].cells[0].bank_crest_right_m, 12.0);
        assert_eq!(branches[1].reach_id, "r_dn");
        assert_eq!(branches[1].downstream_branch, None);
        assert!((branches[1].cells[0].width_m - 25.0).abs() < 1e-9);
        assert_eq!(branches[1].cells[0].bank_crest_right_m, 6.5);

        // Real side slope derived, stage curve exported, max_depth decoupled from bank crest.
        assert!(branches[0].cells[0].spec.side_slope_h_per_v > 0.0);
        assert!(branches[0].cells[0].stage_curve.stages_m.len() >= 9);
        assert!(branches[0].cells[0].spec.maximum_depth_m > (12.0 - 8.0) + 4.9);
        // Disabled aquifer mapping produces None and zero conductance.
        assert_eq!(branches[0].cells[0].aquifer_cell, None);
        assert_eq!(branches[0].cells[0].spec.conductance_m2_per_s, 0.0);

        // Deterministic output under shuffled input reach and node ordering.
        let mut shuffled = atlas.clone();
        shuffled.nodes.reverse();
        shuffled.reaches.reverse();
        let branches_shuffled = compile_atlas_to_reach_specs(&shuffled, &cfg).unwrap();
        assert_eq!(branches, branches_shuffled);

        // Missing cross-sections rejected explicitly.
        let mut no_xs = atlas.clone();
        no_xs.reaches[0].cross_sections.clear();
        let errs = compile_atlas_to_reach_specs(&no_xs, &cfg).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("no cross-sections")));

        // Out-of-bounds aquifer mapping fails instead of silently defaulting to 0.
        let bad_aq_cfg = AtlasNetworkCompileConfig {
            aquifer_mapping: AquiferCellMapping::Grid {
                cols: 2,
                rows: 2,
                geo: GridGeoTransform {
                    west_lon: 10.0,
                    north_lat: 10.0,
                    dlon_deg: 0.1,
                    dlat_deg: 0.1,
                },
            },
            ..cfg
        };
        let errs = compile_atlas_to_reach_specs(&atlas, &bad_aq_cfg).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("outside aquifer grid")));

        // Bifurcation (out_degree > 1) rejected explicitly.
        let mut bifurcated = atlas.clone();
        bifurcated.nodes.push(AtlasNode {
            node_id: "n_alt".into(),
            kind: AtlasNodeKind::Outlet,
            lat: 1.01,
            lon: 2.02,
            upstream_reaches: vec!["r_alt".into()],
            downstream_reaches: vec![],
        });
        bifurcated.reaches.push(AtlasReach {
            reach_id: "r_alt".into(),
            river_id: "riv0".into(),
            basin_id: "b0".into(),
            name: "Split".into(),
            reach_class: ReachClass::R1Narrow1D,
            upstream_node_id: "n_mid".into(),
            downstream_node_id: "n_alt".into(),
            centerline: vec![[2.0, 1.005], [2.02, 1.01]],
            left_bank: vec![[1.999, 1.005], [2.019, 1.01]],
            right_bank: vec![[2.001, 1.005], [2.021, 1.01]],
            water_polygon: None,
            chainage_m: vec![0.0, 500.0],
            cross_sections: vec![sample_xs()],
            uncertainty: GeometryUncertainty {
                horizontal_m: 2.0,
                vertical_m: 0.2,
                width_rel: 0.05,
            },
        });
        let errs = compile_atlas_to_reach_specs(&bifurcated, &cfg).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("unsupported bifurcation")));
    }

    #[test]
    fn corridor_inundation_is_in_channel_only_emits_overtops_and_masks_ocean() {
        // Northward centerline at lon=0.0 from lat=0.0 to lat=0.002 (~222.6 m).
        // Looking north (downstream): west (lon < 0) is LEFT bank, east (lon > 0) is RIGHT bank.
        let reach = AtlasReach {
            reach_id: "r_asym".into(),
            river_id: "riv_test".into(),
            basin_id: "b_test".into(),
            name: "Asymmetric Bank Test".into(),
            reach_class: ReachClass::R3Coupled1D2D,
            upstream_node_id: "n0".into(),
            downstream_node_id: "n1".into(),
            centerline: vec![[0.0, 0.0], [0.0, 0.002]],
            left_bank: vec![[-0.0002, 0.0], [-0.0002, 0.002]],
            right_bank: vec![[0.0002, 0.0], [0.0002, 0.002]],
            water_polygon: None,
            chainage_m: vec![0.0, 222.64],
            cross_sections: vec![AtlasCrossSection {
                chainage_m: 100.0,
                width_m: 40.0, // half_w = 20 m
                bed_elev_m: 0.0,
                bank_crest_left_m: 2.0,
                bank_crest_right_m: 5.0,
                profile_sn: vec![[-20.0, 2.0], [-10.0, 0.0], [10.0, 0.0], [20.0, 5.0]],
                provenance: GeometryProvenance::Measured,
            }],
            uncertainty: GeometryUncertainty {
                horizontal_m: 1.0,
                vertical_m: 0.1,
                width_rel: 0.05,
            },
        };

        // Grid with 5 columns spanning west (-40m) to east (+40m) at ~20m spacing, 1 row at lat=0.001.
        let dlon = 20.0 / 111_320.0;
        let dlat = 20.0 / 111_320.0;
        let grid = GridSpec {
            columns: 5,
            rows: 1,
            dx_m: 20.0,
            dy_m: 20.0,
        };
        let geo = GridGeoTransform {
            west_lon: -2.5 * dlon, // centers at -40, -20, 0, +20, +40 m
            north_lat: 0.001 + 0.5 * dlat,
            dlon_deg: dlon,
            dlat_deg: dlat,
        };

        // 1. In-bank stage (eta = 1.5 m <= min(2.0, 5.0)): strictly inside banks, no overtop interfaces.
        let res_in = reconstruct_corridor_inundation(&reach, &[1.5], &grid, &geo, None);
        assert!(res_in.ownership.validate_ownership_fractions().is_ok());
        assert_eq!(res_in.depths_m[0], 0.0);
        assert!(res_in.depths_m[2] > 0.0);
        assert_eq!(res_in.depths_m[4], 0.0);
        assert!(res_in.overtop_interfaces.is_empty());

        // 2. Asymmetric overtop (2.0 < eta = 3.5 < 5.0):
        //    External floodplain cells are NOT flat-painted; explicit Left overtop interface emitted.
        let res_asym = reconstruct_corridor_inundation(&reach, &[3.5], &grid, &geo, None);
        assert!(res_asym.ownership.validate_ownership_fractions().is_ok());
        assert_eq!(
            res_asym.depths_m[0], 0.0,
            "external floodplain must not be flat-painted"
        );
        assert!(res_asym.depths_m[2] > 3.0);
        assert!(res_asym.ownership.get(0, 2).unwrap().channel_fraction > 0.9);
        assert_eq!(res_asym.depths_m[4], 0.0);
        assert_eq!(res_asym.overtop_interfaces.len(), 1);
        assert_eq!(res_asym.overtop_interfaces[0].side, BankSide::Left);
        assert!((res_asym.overtop_interfaces[0].overtop_head_m - 1.5).abs() < 1e-6);

        // Dry reach (eta = -1.0 < bed = 0.0) retains identical geometric ownership as wet reach.
        let res_dry = reconstruct_corridor_inundation(&reach, &[-1.0], &grid, &geo, None);
        assert!(res_dry.depths_m.iter().all(|&d| d == 0.0));
        assert_eq!(
            res_dry.ownership, res_asym.ownership,
            "ownership must depend solely on geometry, never instantaneous wetness"
        );

        // Screening-only buffer flags the lower left side only.
        let buf = reconstruct_corridor_screening_buffer(&reach, &[3.5], &grid, &geo, None, 30.0);
        assert!(buf[0]);
        assert!(!buf[4]);

        // 3. Ocean mask marks excluded_fraction=1.0 and zeroes depth.
        let mask = [true, false, true, false, false];
        let res_masked = reconstruct_corridor_inundation(&reach, &[3.5], &grid, &geo, Some(&mask));
        assert!(res_masked.ownership.validate_ownership_fractions().is_ok());
        assert_eq!(res_masked.depths_m[0], 0.0);
        assert_eq!(res_masked.depths_m[2], 0.0);
        assert!((res_masked.ownership.excluded_fraction[0] - 1.0).abs() < 1e-6);
        assert!((res_masked.ownership.excluded_fraction[2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn hydraulic_section_equivalence_across_atlas_curve_and_reach_cell_spec() {
        // Trapezoidal sample_xs: bottom width 4 m, bankfull top width 12 m, depth 2 m, z = 2.0.
        let xs = sample_xs();
        let geom = derive_section_geometry(&xs);
        assert!((geom.bottom_width_m - 4.0).abs() < 1e-9);
        assert!((geom.bankfull_width_m - 12.0).abs() < 1e-9);
        assert!((geom.bankfull_depth_m - 2.0).abs() < 1e-9);
        assert!((geom.side_slope_h_per_v - 2.0).abs() < 1e-9);
        assert!(geom.max_trapezoid_area_rel_error < 1e-9);

        let curve = build_stage_hydraulics_curve(&xs, 0.035, 5.0, 17);
        let atlas = sample_atlas();
        let branches = compile_atlas_to_reach_specs(&atlas, &AtlasNetworkCompileConfig::default())
            .unwrap();
        let cell = &branches[0].cells[0];
        assert!((cell.spec.width_m - 4.0).abs() < 1e-9);
        assert!((cell.spec.side_slope_h_per_v - 2.0).abs() < 1e-9);

        // Exact equivalence across Atlas profile, StageHydraulicsCurve, and ReachCellSpec.
        let expected_areas = [(0.5, 2.5), (1.0, 6.0), (1.5, 10.5), (2.0, 16.0)];
        for (d, expected_a) in expected_areas {
            let eta = xs.bed_elev_m + d;
            let a_atlas = reconstruct_cross_section_hydraulics(eta, &xs).flow_area_m2;
            let a_curve = curve.stage_to_area(eta);
            let a_spec = cell.spec.section_area_m2(d);
            assert!((a_atlas - expected_a).abs() < 1e-9);
            assert!((a_curve - expected_a).abs() < 1e-9);
            assert!((a_spec - expected_a).abs() < 1e-9);
            // Round-trip inverse stage(area(stage)) == stage.
            let eta_inv = curve.area_to_stage(a_curve);
            assert!((eta_inv - eta).abs() < 1e-6);
        }

        // Check dA/deta ~= T(eta) via central finite difference.
        let eps = 1e-4;
        let eta = xs.bed_elev_m + 1.0;
        let da_deta = (curve.stage_to_area(eta + eps) - curve.stage_to_area(eta - eps)) / (2.0 * eps);
        let t_eta = curve.stage_to_top_width(eta);
        assert!((da_deta - t_eta).abs() < 1e-3);

        // Irregular compound section explicitly reports non-zero trapezoid approximation error.
        let compound = AtlasCrossSection {
            chainage_m: 0.0,
            width_m: 20.0,
            bed_elev_m: 0.0,
            bank_crest_left_m: 4.0,
            bank_crest_right_m: 4.0,
            profile_sn: vec![
                [-10.0, 4.0],
                [-9.0, 2.0],
                [-2.0, 2.0],
                [-1.0, 0.0],
                [1.0, 0.0],
                [2.0, 2.0],
                [9.0, 2.0],
                [10.0, 4.0],
            ],
            provenance: GeometryProvenance::Measured,
        };
        let cg = derive_section_geometry(&compound);
        assert!(cg.max_trapezoid_area_rel_error > 0.1);
    }

    #[test]
    fn geometric_ownership_handles_narrow_channel_and_overlap_conflicts() {
        let reach = AtlasReach {
            reach_id: "r_narrow".into(),
            river_id: "riv_n".into(),
            basin_id: "b_n".into(),
            name: "Narrow 20m".into(),
            reach_class: ReachClass::R1Narrow1D,
            upstream_node_id: "n0".into(),
            downstream_node_id: "n1".into(),
            centerline: vec![[0.0, 0.0], [0.0, 0.002]],
            left_bank: vec![[-0.0001, 0.0], [-0.0001, 0.002]],
            right_bank: vec![[0.0001, 0.0], [0.0001, 0.002]],
            water_polygon: None,
            chainage_m: vec![0.0, 222.64],
            cross_sections: vec![AtlasCrossSection {
                chainage_m: 100.0,
                width_m: 20.0,
                bed_elev_m: 0.0,
                bank_crest_left_m: 2.0,
                bank_crest_right_m: 2.0,
                profile_sn: vec![[-10.0, 2.0], [-5.0, 0.0], [5.0, 0.0], [10.0, 2.0]],
                provenance: GeometryProvenance::Measured,
            }],
            uncertainty: GeometryUncertainty {
                horizontal_m: 1.0,
                vertical_m: 0.1,
                width_rel: 0.05,
            },
        };

        // 20 m river crossing 30 m cell -> fractional ownership ~= 20/30 = 0.667.
        let d30 = 30.0 / 111_320.0;
        let g30 = GridSpec {
            columns: 1,
            rows: 1,
            dx_m: 30.0,
            dy_m: 30.0,
        };
        let geo30 = GridGeoTransform {
            west_lon: -0.5 * d30,
            north_lat: 0.001 + 0.5 * d30,
            dlon_deg: d30,
            dlat_deg: d30,
        };
        let own30 = compute_geometric_channel_ownership(&reach, &g30, &geo30, None, 16);
        assert!(own30.validate_ownership_fractions().is_ok());
        let f30 = own30.get(0, 0).unwrap().channel_fraction;
        assert!((f30 - (20.0 / 30.0)).abs() < 0.08, "got {f30}");

        // 20 m river crossing 117 m cell -> fractional ownership ~= 20/117 = 0.171.
        let d117 = 117.0 / 111_320.0;
        let g117 = GridSpec {
            columns: 1,
            rows: 1,
            dx_m: 117.0,
            dy_m: 117.0,
        };
        let geo117 = GridGeoTransform {
            west_lon: -0.5 * d117,
            north_lat: 0.001 + 0.5 * d117,
            dlon_deg: d117,
            dlat_deg: d117,
        };
        let own117 = compute_geometric_channel_ownership(&reach, &g117, &geo117, None, 20);
        assert!(own117.validate_ownership_fractions().is_ok());
        let f117 = own117.get(0, 0).unwrap().channel_fraction;
        assert!((f117 - (20.0 / 117.0)).abs() < 0.08, "got {f117}");

        // Duplicate geometry conflict is explicitly flagged in OwnershipReconciliationReport.
        let report = reconcile_basin_ownership_detailed(&[own30.clone(), own30]).unwrap();
        assert_eq!(report.duplicate_geometry_conflicts, 1);
        assert_eq!(report.overlaps.len(), 1);
        assert_eq!(
            report.overlaps[0].resolution_method,
            "capped_duplicate_conflict"
        );
        assert!(report.overlaps[0].overlap_fraction > 0.2);
    }

    #[test]
    fn bidirectional_bank_exchange_conserves_volume_and_handles_return_flow() {
        // Forward spill: river stage 4.0 > crest 3.0 > floodplain stage 2.5.
        let fwd = compute_bank_exchange(4.0, 2.5, 3.0, 100.0, 1.45, 10.0, 50_000.0, 1_000.0);
        assert!(fwd.discharge_m3_per_s > 0.0);
        assert!((fwd.river_volume_delta_m3 + fwd.floodplain_volume_delta_m3).abs() < 1e-12);
        assert!((fwd.submergence_factor - 1.0).abs() < 1e-12);

        // Recession return flow: river stage 2.0 < crest 3.0 < floodplain stage 3.8.
        let rev = compute_bank_exchange(2.0, 3.8, 3.0, 100.0, 1.45, 10.0, 10_000.0, 50_000.0);
        assert!(rev.discharge_m3_per_s < 0.0);
        assert!(rev.river_volume_delta_m3 > 0.0);
        assert!(rev.floodplain_volume_delta_m3 < 0.0);
        assert!((rev.river_volume_delta_m3 + rev.floodplain_volume_delta_m3).abs() < 1e-12);

        // Donor cap limits volume transfer when floodplain lacks water.
        let capped = compute_bank_exchange(
            2.0,
            4.0,
            3.0,
            100.0,
            DEFAULT_BANK_WEIR_CD,
            60.0,
            10_000.0,
            250.0,
        );
        assert!((capped.volume_to_floodplain_m3 + 250.0).abs() < 1e-12);
        assert!((capped.river_volume_delta_m3 + capped.floodplain_volume_delta_m3).abs() < 1e-12);
    }

    #[test]
    fn independent_surface_mapping_separates_left_right_banks_without_groundwater() {
        // Northward 80 m wide river at lon=0.0 across a 30 m surface grid.
        // Center is col=2, left bank (-40 m west) is col=0 or 1, right bank (+40 m east) is col=3 or 4.
        let mut atlas = RiverAtlas::new(1);
        atlas.nodes = vec![
            AtlasNode {
                node_id: "n0".into(),
                kind: AtlasNodeKind::Headwater,
                lat: 0.0,
                lon: 0.0,
                upstream_reaches: vec![],
                downstream_reaches: vec!["r80".into()],
            },
            AtlasNode {
                node_id: "n1".into(),
                kind: AtlasNodeKind::Outlet,
                lat: 0.002,
                lon: 0.0,
                upstream_reaches: vec!["r80".into()],
                downstream_reaches: vec![],
            },
        ];
        atlas.reaches = vec![AtlasReach {
            reach_id: "r80".into(),
            river_id: "riv80".into(),
            basin_id: "b0".into(),
            name: "Wide River".into(),
            reach_class: ReachClass::R3Coupled1D2D,
            upstream_node_id: "n0".into(),
            downstream_node_id: "n1".into(),
            centerline: vec![[0.0, 0.0], [0.0, 0.002]],
            left_bank: vec![[-0.00036, 0.0], [-0.00036, 0.002]],
            right_bank: vec![[0.00036, 0.0], [0.00036, 0.002]],
            water_polygon: None,
            chainage_m: vec![0.0, 222.64],
            cross_sections: vec![AtlasCrossSection {
                chainage_m: 100.0,
                width_m: 80.0,
                bed_elev_m: 0.0,
                bank_crest_left_m: 3.0,
                bank_crest_right_m: 3.5,
                profile_sn: vec![[-40.0, 3.0], [-20.0, 0.0], [20.0, 0.0], [40.0, 3.5]],
                provenance: GeometryProvenance::Measured,
            }],
            uncertainty: GeometryUncertainty {
                horizontal_m: 1.0,
                vertical_m: 0.1,
                width_rel: 0.05,
            },
        }];

        let d30 = 30.0 / 111_320.0;
        let cfg = AtlasNetworkCompileConfig {
            aquifer_mapping: AquiferCellMapping::Disabled,
            surface_mapping: SurfaceGridMapping::Grid {
                cols: 5,
                rows: 1,
                geo: GridGeoTransform {
                    west_lon: -2.5 * d30,
                    north_lat: 0.001 + 0.5 * d30,
                    dlon_deg: d30,
                    dlat_deg: d30,
                },
            },
            ..AtlasNetworkCompileConfig::default()
        };
        let branches = compile_atlas_to_reach_specs(&atlas, &cfg).unwrap();
        let cell = &branches[0].cells[0];
        assert_eq!(cell.spatial_mapping.groundwater_cell, None);
        assert_eq!(cell.spatial_mapping.surface_cells.len(), 1);
        let left_sc = cell.spatial_mapping.left_bank_links[0].surface_cell;
        let right_sc = cell.spatial_mapping.right_bank_links[0].surface_cell;
        assert_ne!(left_sc, right_sc);
        assert_eq!(left_sc, 1);
        assert_eq!(right_sc, 3);
    }

    #[test]
    fn analytical_weir_cd_and_shared_donor_scaling_conservation() {
        // Analytical fixture: L=100 m, H=1.0 m, C_d=0.33 -> Q = 0.33 * 100 * sqrt(2*9.81) * 1.0^1.5 = 146.17 m^3/s.
        let ref_ex = compute_bank_exchange(
            2.0,
            0.0,
            1.0,
            100.0,
            DEFAULT_BANK_WEIR_CD,
            1.0,
            1_000_000.0,
            0.0,
        );
        assert!(
            (ref_ex.discharge_m3_per_s - 146.17).abs() < 0.1,
            "got {}",
            ref_ex.discharge_m3_per_s
        );

        // Zero flow at equal head.
        let eq_ex = compute_bank_exchange(
            2.5,
            2.5,
            1.0,
            100.0,
            DEFAULT_BANK_WEIR_CD,
            10.0,
            10_000.0,
            10_000.0,
        );
        assert_eq!(eq_ex.discharge_m3_per_s, 0.0);

        // Shared donor scaling counterexample: V_avail = 100 m^3, left requests 80 m^3, right requests 70 m^3.
        let q_for_vol = |vol: f64| -> f64 {
            // Invert Q = C_d * L * sqrt(2g) * H^(3/2) for H with dt=1s, L=100m, C_d=0.33.
            (vol / (DEFAULT_BANK_WEIR_CD * 100.0 * (2.0 * 9.81_f64).sqrt())).powf(2.0 / 3.0)
        };
        let reqs = vec![
            BankExchangeRequest {
                river_cell: 0,
                surface_cell: 1,
                river_stage_m: 1.0 + q_for_vol(80.0),
                floodplain_stage_m: 0.0,
                crest_m: 1.0,
                interface_length_m: 100.0,
                discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
            },
            BankExchangeRequest {
                river_cell: 0,
                surface_cell: 2,
                river_stage_m: 1.0 + q_for_vol(70.0),
                floodplain_stage_m: 0.0,
                crest_m: 1.0,
                interface_length_m: 100.0,
                discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
            },
        ];
        let out = compute_bank_exchange_batch(&reqs, 1.0, &[100.0], &[0.0, 0.0, 0.0]);
        let v_left = out[0].volume_to_floodplain_m3;
        let v_right = out[1].volume_to_floodplain_m3;
        assert!((v_left - (100.0 * 80.0 / 150.0)).abs() < 1e-9);
        assert!((v_right - (100.0 * 70.0 / 150.0)).abs() < 1e-9);
        assert!((v_left + v_right - 100.0).abs() < 1e-12);
        let net_delta: f64 = out
            .iter()
            .map(|e| e.river_volume_delta_m3 + e.floodplain_volume_delta_m3)
            .sum();
        assert!(net_delta.abs() < 1e-12);
    }

    #[test]
    fn exact_bitset_ownership_union_for_coincident_reaches() {
        // Two coincident reaches each occupying 30% (30/100 subcells) of the exact same cell.
        let mut g_a = GeometricOwnershipGrid::new_empty(1, 1, 10, Some("r_a".into()));
        let mut g_b = GeometricOwnershipGrid::new_empty(1, 1, 10, Some("r_b".into()));
        for bit in 0..30 {
            g_a.bitsets[0][bit / 64] |= 1_u64 << (bit % 64);
            g_b.bitsets[0][bit / 64] |= 1_u64 << (bit % 64);
        }
        assert!((g_a.channel_fraction(0) - 0.30).abs() < 1e-12);
        let report = reconcile_geometric_ownership_bitsets(&[g_a, g_b]).unwrap();
        assert_eq!(report.duplicate_geometry_conflicts, 1);
        assert_eq!(report.overlaps.len(), 1);
        let ov = &report.overlaps[0];
        assert!((ov.raw_claimed_fraction - 0.60).abs() < 1e-12);
        assert!((ov.union_fraction - 0.30).abs() < 1e-12);
        assert!((ov.overlap_fraction - 0.30).abs() < 1e-12);
        assert!((ov.unassigned_fraction - 0.70).abs() < 1e-12);
        assert!((report.grid.get(0, 0).unwrap().surface_fraction - 0.70).abs() < 1e-12);
    }

    #[test]
    fn triangular_section_post_clamp_error_and_solver_volume_equivalence() {
        // Triangular section: true bottom_width = 0.0, clamped to min_width_m = 1.0.
        let tri = AtlasCrossSection {
            chainage_m: 100.0,
            width_m: 8.0,
            bed_elev_m: 0.0,
            bank_crest_left_m: 2.0,
            bank_crest_right_m: 2.0,
            profile_sn: vec![[-4.0, 2.0], [0.0, 0.0], [4.0, 2.0]],
            provenance: GeometryProvenance::Measured,
        };
        let unclamped = derive_section_geometry(&tri);
        assert!((unclamped.bottom_width_m - 0.0).abs() < 1e-9);
        assert!(unclamped.max_trapezoid_area_rel_error < 1e-9);
        let clamped = derive_section_geometry_clamped(&tri, 1.0);
        assert!((clamped.bottom_width_m - 1.0).abs() < 1e-9);
        assert!(
            clamped.max_trapezoid_area_rel_error > 0.1,
            "post-clamp error must be reported"
        );

        // Compile sample_xs and initialize actual hydr::channel::ChannelReach verifying storage == A * L.
        let atlas = sample_atlas();
        let cfg = AtlasNetworkCompileConfig {
            default_initial_depth_m: 1.0,
            ..AtlasNetworkCompileConfig::default()
        };
        let branches = compile_atlas_to_reach_specs(&atlas, &cfg).unwrap();
        let c = &branches[0].cells[0].spec;
        let expected_area = reconstruct_cross_section_hydraulics(11.0, &sample_xs()).flow_area_m2;
        assert!((expected_area - 6.0).abs() < 1e-9);
        let expected_vol = expected_area * c.length_m;

        let def = hydr::channel::ChannelReachDefinition {
            vertical_datum: "MSL".into(),
            provenance: "atlas-test".into(),
            geometry: hydr::channel::ChannelGeometry::Trapezoidal {
                cells: vec![hydr::channel::TrapezoidalChannelCell {
                    id: c.id.clone(),
                    length_m: c.length_m,
                    bottom_width_m: c.width_m,
                    side_slope_h_per_v: c.side_slope_h_per_v,
                    bed_elevation_m: c.bed_elevation_m,
                    maximum_depth_m: c.maximum_depth_m,
                    manning_n: c.manning_n,
                }],
            },
            lateral_bindings: vec![],
            config: hydr::channel::ChannelConfig::default(),
        };
        let init = hydr::channel::ChannelInitialState {
            time_s: 0.0,
            volume_m3: vec![expected_vol],
            longitudinal_momentum_m4_per_s: vec![0.0],
        };
        let reach = hydr::channel::ChannelReach::<crate::runtime::ReferenceRuntime>::new(
            crate::runtime::reference_cpu_client(),
            def,
            init,
        )
        .unwrap();
        let state0 = reach.state().unwrap();
        let vol0 = state0.iter().map(|s| s.volume_m3).sum::<f64>();
        assert!((vol0 - expected_vol).abs() < 1e-6, "vol0={vol0}, expected={expected_vol}");
        // Zero-inflow closed hydrostatic step conserves storage and recovers stage.
        let interval = hydr::channel::ChannelForcingInterval {
            start_s: 0.0,
            end_s: 60.0,
            left: hydr::channel::ChannelBoundary::Wall,
            right: hydr::channel::ChannelBoundary::Wall,
            lateral_inputs: vec![],
        };
        let _ = reach.step(60.0, &interval).unwrap();
        let state1 = reach.state().unwrap();
        let vol1 = state1.iter().map(|s| s.volume_m3).sum::<f64>();
        assert!((vol1 - expected_vol).abs() < 1e-3, "vol1={vol1}, expected={expected_vol}");
        let d1 = state1[0].depth_m;
        assert!((d1 - 1.0).abs() < 1e-4, "d1={d1}");
    }
}
