//! Canonical physical river corridor data model (`river-atlas.v1`).
//!
//! Defines persistent reach and node identity, cross-sectional geometry,
//! uncertainty metadata, explicit 1D/2D hydraulic ownership partition,
//! 2D depth reconstruction from 1D stage, and topology/geometry validation.

use std::collections::{HashMap, HashSet, VecDeque};

use arus_domain::GridSpec;
use serde::{Deserialize, Serialize};

use crate::basin_flow_graph::GridGeoTransform;
use crate::river_reach::ReachCellSpec;

/// Current schema version string for `RiverAtlas` artifacts.
pub const RIVER_ATLAS_SCHEMA_VERSION: &str = "river-atlas.v1";

/// Tolerance for cell ownership fraction conservation checks.
const OWNERSHIP_FRACTION_TOL: f64 = 1e-9;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reach_id: Option<String>,
}

/// Row-major grid partitioning 1D channel and 2D surface storage across cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelOwnershipGrid {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<ChannelOwnershipCell>,
}

impl ChannelOwnershipGrid {
    /// Creates a grid initialized to pure `Surface2D` ownership.
    pub fn new_surface(rows: usize, cols: usize) -> Self {
        let count = rows.saturating_mul(cols);
        let cells = vec![
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Surface2D,
                channel_fraction: 0.0,
                surface_fraction: 1.0,
                reach_id: None,
            };
            count
        ];
        Self { rows, cols, cells }
    }

    /// Returns a reference to the cell at `(row, col)`.
    pub fn get(&self, row: usize, col: usize) -> Option<&ChannelOwnershipCell> {
        if row >= self.rows || col >= self.cols {
            return None;
        }
        self.cells.get(row * self.cols + col)
    }

    /// Sets the cell at `(row, col)` if in bounds.
    pub fn set(&mut self, row: usize, col: usize, cell: ChannelOwnershipCell) -> Result<(), String> {
        if row >= self.rows || col >= self.cols {
            return Err(format!(
                "cell ({row}, {col}) out of bounds for grid {}x{}",
                self.rows, self.cols
            ));
        }
        self.cells[row * self.cols + col] = cell;
        Ok(())
    }

    /// Checks that no cell double-counts 1D channel and 2D surface storage.
    pub fn check_conservation(&self) -> Result<(), Vec<String>> {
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

        for (idx, cell) in self.cells.iter().enumerate() {
            let row = idx / self.cols;
            let col = idx % self.cols;
            if !cell.channel_fraction.is_finite() || !cell.surface_fraction.is_finite() {
                errors.push(format!(
                    "cell ({row}, {col}) has non-finite ownership fraction"
                ));
                continue;
            }
            if cell.channel_fraction < 0.0 || cell.surface_fraction < 0.0 {
                errors.push(format!(
                    "cell ({row}, {col}) has negative ownership fraction: channel={}, surface={}",
                    cell.channel_fraction, cell.surface_fraction
                ));
                continue;
            }
            let sum = cell.channel_fraction + cell.surface_fraction;
            if sum > 1.0 + OWNERSHIP_FRACTION_TOL {
                errors.push(format!(
                    "cell ({row}, {col}) double-counts storage: channel_fraction ({}) + surface_fraction ({}) = {} > 1.0",
                    cell.channel_fraction, cell.surface_fraction, sum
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

/// Configuration for compiling a [`RiverAtlas`] into solver-ready 1D reach specs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AtlasNetworkCompileConfig {
    pub default_manning_n: f64,
    pub default_conductance_m2_per_s: f64,
    pub default_initial_depth_m: f64,
    pub min_width_m: f64,
    pub min_length_m: f64,
}

impl Default for AtlasNetworkCompileConfig {
    fn default() -> Self {
        Self {
            default_manning_n: 0.035,
            default_conductance_m2_per_s: 1e-3,
            default_initial_depth_m: 0.5,
            min_width_m: 1.0,
            min_length_m: 1.0,
        }
    }
}

/// One compiled 1D channel cell preserving persistent atlas identity and bank crests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledAtlasCell {
    pub reach_id: String,
    pub chainage_m: f64,
    pub width_m: f64,
    pub bed_elev_m: f64,
    pub bank_crest_left_m: f64,
    pub bank_crest_right_m: f64,
    pub manning_n: f64,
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
    pub downstream_branch: Option<usize>,
    pub confluence_cell: Option<usize>,
}

/// Compiles a validated [`RiverAtlas`] into topologically ordered solver-ready branches.
pub fn compile_atlas_to_reach_specs(
    atlas: &RiverAtlas,
    cfg: &AtlasNetworkCompileConfig,
) -> Result<Vec<CompiledAtlasBranch>, Vec<String>> {
    validate_river_atlas(atlas)?;

    let mut reach_by_upstream: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut indegree: HashMap<&str, usize> = HashMap::new();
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

    let mut queue: VecDeque<&str> = indegree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut ordered_reach_indices = Vec::with_capacity(atlas.reaches.len());
    while let Some(node_id) = queue.pop_front() {
        if let Some(indices) = reach_by_upstream.get(node_id) {
            for &ridx in indices {
                ordered_reach_indices.push(ridx);
                let dn = atlas.reaches[ridx].downstream_node_id.as_str();
                if let Some(deg) = indegree.get_mut(dn) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(dn);
                    }
                }
            }
        }
    }

    let mut first_branch_from_node: HashMap<&str, usize> = HashMap::new();
    for (branch_index, &ridx) in ordered_reach_indices.iter().enumerate() {
        let up = atlas.reaches[ridx].upstream_node_id.as_str();
        first_branch_from_node.entry(up).or_insert(branch_index);
    }

    let mut branches = Vec::with_capacity(ordered_reach_indices.len());
    for (branch_index, &ridx) in ordered_reach_indices.iter().enumerate() {
        let reach = &atlas.reaches[ridx];
        let downstream_branch = first_branch_from_node
            .get(reach.downstream_node_id.as_str())
            .copied();
        let confluence_cell = downstream_branch.map(|_| 0usize);

        let mut cells = Vec::new();
        let cell_chainages: Vec<f64>;
        if !reach.cross_sections.is_empty() {
            let n = reach.cross_sections.len();
            let start_c = reach.chainage_m.first().copied().unwrap_or(0.0);
            let end_c = reach
                .chainage_m
                .last()
                .copied()
                .unwrap_or(reach.cross_sections[n - 1].chainage_m);
            cell_chainages = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
            for (i, xs) in reach.cross_sections.iter().enumerate() {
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
                let width_m = xs.width_m.max(cfg.min_width_m);
                let crest_max = xs.bank_crest_left_m.max(xs.bank_crest_right_m);
                let max_depth_m = (crest_max - xs.bed_elev_m).max(0.0);
                cells.push(CompiledAtlasCell {
                    reach_id: reach.reach_id.clone(),
                    chainage_m: xs.chainage_m,
                    width_m,
                    bed_elev_m: xs.bed_elev_m,
                    bank_crest_left_m: xs.bank_crest_left_m,
                    bank_crest_right_m: xs.bank_crest_right_m,
                    manning_n: cfg.default_manning_n,
                    spec: ReachCellSpec {
                        id: format!("{}:{i}", reach.reach_id),
                        length_m,
                        width_m,
                        side_slope_h_per_v: 0.0,
                        bed_elevation_m: xs.bed_elev_m,
                        maximum_depth_m: max_depth_m,
                        manning_n: cfg.default_manning_n,
                        initial_depth_m: cfg.default_initial_depth_m.min(max_depth_m),
                        aquifer_cell: 0,
                        conductance_m2_per_s: cfg.default_conductance_m2_per_s,
                    },
                });
            }
        } else {
            cell_chainages = reach.chainage_m.clone();
            let n = reach.chainage_m.len();
            for (i, &c) in reach.chainage_m.iter().enumerate() {
                let left_bound = if i == 0 {
                    c
                } else {
                    0.5 * (reach.chainage_m[i - 1] + c)
                };
                let right_bound = if i + 1 == n {
                    c
                } else {
                    0.5 * (c + reach.chainage_m[i + 1])
                };
                let length_m = (right_bound - left_bound).abs().max(cfg.min_length_m);
                cells.push(CompiledAtlasCell {
                    reach_id: reach.reach_id.clone(),
                    chainage_m: c,
                    width_m: cfg.min_width_m,
                    bed_elev_m: 0.0,
                    bank_crest_left_m: 0.0,
                    bank_crest_right_m: 0.0,
                    manning_n: cfg.default_manning_n,
                    spec: ReachCellSpec {
                        id: format!("{}:{i}", reach.reach_id),
                        length_m,
                        width_m: cfg.min_width_m,
                        side_slope_h_per_v: 0.0,
                        bed_elevation_m: 0.0,
                        maximum_depth_m: 0.0,
                        manning_n: cfg.default_manning_n,
                        initial_depth_m: 0.0,
                        aquifer_cell: 0,
                        conductance_m2_per_s: cfg.default_conductance_m2_per_s,
                    },
                });
            }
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
            downstream_branch,
            confluence_cell,
        });
    }

    Ok(branches)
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

/// Reconstructs 2D water depths inside a curved river corridor from 1D longitudinal stages.
///
/// Uses `h(s, n) = (eta(s) - z(s, n)).max(0.0)` inside the bank corridor, enforces
/// `ChannelOwnershipGrid` ownership so channel and surface storage never double-count,
/// skips masked permanent ocean cells, and checks independent left/right bank crest
/// overtopping (`eta > bank_crest_left_m` / `bank_crest_right_m`) for adjacent floodplain cells.
pub fn reconstruct_corridor_inundation(
    reach: &AtlasReach,
    stages_m: &[f64],
    grid: &GridSpec,
    geo: &GridGeoTransform,
    ocean_mask: Option<&[bool]>,
) -> (Vec<f32>, ChannelOwnershipGrid) {
    let rows = grid.rows;
    let cols = grid.columns;
    let total = rows.saturating_mul(cols);
    let mut depths = vec![0.0_f32; total];
    let mut ownership = ChannelOwnershipGrid::new_surface(rows, cols);

    if reach.centerline.len() < 2
        || reach.chainage_m.len() != reach.centerline.len()
        || reach.cross_sections.is_empty()
        || stages_m.is_empty()
    {
        return (depths, ownership);
    }

    let ref_lat = reach.centerline[0][1];
    let m_per_deg_lat = 111_320.0_f64;
    let m_per_deg_lon = m_per_deg_lat * ref_lat.to_radians().cos().max(1e-6);

    let xs_chainages: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.chainage_m).collect();
    let xs_widths: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.width_m).collect();
    let xs_beds: Vec<f64> = reach.cross_sections.iter().map(|xs| xs.bed_elev_m).collect();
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
                    let len = len_sq.sqrt().max(1e-12);
                    // Cross product sign: positive = left bank looking downstream.
                    let cross = dx * vy - dy * vx;
                    best_n_m = if cross >= 0.0 {
                        dist_sq.sqrt()
                    } else {
                        -dist_sq.sqrt()
                    };
                    best_s_m = reach.chainage_m[seg]
                        + t * (reach.chainage_m[seg + 1] - reach.chainage_m[seg]);
                    let _ = len;
                }
            }

            let eta_m = if stages_m.len() == 1 {
                stages_m[0]
            } else {
                interp_at_chainage(stage_chainages, stages_m, best_s_m)
            };
            let width_m = interp_at_chainage(&xs_chainages, &xs_widths, best_s_m).max(0.0);
            let half_w_m = 0.5 * width_m;
            let bed_m = interp_at_chainage(&xs_chainages, &xs_beds, best_s_m);
            let crest_left_m = interp_at_chainage(&xs_chainages, &xs_left, best_s_m);
            let crest_right_m = interp_at_chainage(&xs_chainages, &xs_right, best_s_m);

            let abs_n = best_n_m.abs();
            if abs_n <= half_w_m {
                // Nearest cross-section profile for local lateral elevation z(s, n).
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
                    depths[idx] = h_m as f32;
                    let _ = ownership.set(
                        row,
                        col,
                        ChannelOwnershipCell {
                            ownership: HydraulicOwnership::Channel1D,
                            channel_fraction: 1.0,
                            surface_fraction: 0.0,
                            reach_id: Some(reach.reach_id.clone()),
                        },
                    );
                }
            } else if abs_n <= half_w_m + 3.0 * half_w_m.max(10.0) {
                let overtop_h = if best_n_m > 0.0 {
                    (eta_m - crest_left_m).max(0.0)
                } else {
                    (eta_m - crest_right_m).max(0.0)
                };
                if overtop_h > 0.0 {
                    depths[idx] = overtop_h as f32;
                    let _ = ownership.set(
                        row,
                        col,
                        ChannelOwnershipCell {
                            ownership: HydraulicOwnership::CoupledInterface,
                            channel_fraction: 0.0,
                            surface_fraction: 1.0,
                            reach_id: Some(reach.reach_id.clone()),
                        },
                    );
                }
            }
        }
    }

    (depths, ownership)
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
    fn ownership_grid_rejects_double_counting() {
        let mut grid = ChannelOwnershipGrid::new_surface(2, 2);
        assert!(grid.check_conservation().is_ok());

        grid.set(
            0,
            1,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::CoupledInterface,
                channel_fraction: 0.4,
                surface_fraction: 0.6,
                reach_id: Some("r0".into()),
            },
        )
        .unwrap();
        assert!(grid.check_conservation().is_ok());

        grid.set(
            1,
            0,
            ChannelOwnershipCell {
                ownership: HydraulicOwnership::Channel1D,
                channel_fraction: 0.7,
                surface_fraction: 0.5,
                reach_id: Some("r0".into()),
            },
        )
        .unwrap();
        let errs = grid.check_conservation().unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("double-counts"));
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
        assert_eq!(branches[0].cells[0].width_m, 18.0);
        assert_eq!(branches[0].cells[0].bank_crest_left_m, 11.0);
        assert_eq!(branches[0].cells[0].bank_crest_right_m, 12.0);
        assert_eq!(branches[1].reach_id, "r_dn");
        assert_eq!(branches[1].downstream_branch, None);
        assert_eq!(branches[1].cells[0].width_m, 30.0);
        assert_eq!(branches[1].cells[0].bank_crest_right_m, 6.5);
    }

    #[test]
    fn corridor_inundation_respects_banks_asymmetric_crests_and_ocean_mask() {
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
            west_lon: -2.5 * dlon, // centers at -2, -1, 0, +1, +2 * dlon (-40, -20, 0, +20, +40 m)
            north_lat: 0.001 + 0.5 * dlat,
            dlon_deg: dlon,
            dlat_deg: dlat,
        };

        // 1. In-bank stage (eta = 1.5 m <= min(2.0, 5.0)): strictly inside banks.
        let (depths_in, own_in) = reconstruct_corridor_inundation(&reach, &[1.5], &grid, &geo, None);
        assert!(own_in.check_conservation().is_ok());
        assert_eq!(depths_in[0], 0.0); // far left (-40m)
        assert!(depths_in[2] > 0.0); // center (0m)
        assert_eq!(depths_in[4], 0.0); // far right (+40m)

        // 2. Asymmetric overtop (2.0 < eta = 3.5 < 5.0): spills ONLY on lower LEFT bank (col 0).
        let (depths_asym, own_asym) =
            reconstruct_corridor_inundation(&reach, &[3.5], &grid, &geo, None);
        assert!(own_asym.check_conservation().is_ok());
        assert!((depths_asym[0] - 1.5).abs() < 1e-4, "left bank should spill 1.5m");
        assert_eq!(
            own_asym.get(0, 0).unwrap().ownership,
            HydraulicOwnership::CoupledInterface
        );
        assert!(depths_asym[2] > 3.0);
        assert_eq!(
            own_asym.get(0, 2).unwrap().ownership,
            HydraulicOwnership::Channel1D
        );
        assert_eq!(depths_asym[4], 0.0, "higher right bank must remain dry");

        // 3. Ocean mask suppresses masked cells cleanly.
        let mask = [true, false, true, false, false];
        let (depths_masked, own_masked) =
            reconstruct_corridor_inundation(&reach, &[3.5], &grid, &geo, Some(&mask));
        assert!(own_masked.check_conservation().is_ok());
        assert_eq!(depths_masked[0], 0.0);
        assert_eq!(depths_masked[2], 0.0);
    }
}
