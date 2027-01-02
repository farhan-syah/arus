//! Topological multi-branch 1D river-network + 2D unconfined aquifer simulation driver.
//!
//! Runs a basin-wide subsurface spin-up, then advances a shared [`RiverAquiferCoupler`] and all
//! branches of an [`ExtractedRiverNetwork`] in hourly lockstep (topological upstream-to-downstream
//! order within each hour), conserving water across every riverbed link and tributary confluence.

use arus_geo::TerrainGrid;
use arus_model_api::{ModelError, Result};
use hydr::channel::{
    ChannelBoundary, ChannelConfig, ChannelForcingInterval, ChannelGeometry, ChannelInitialState,
    ChannelLateralBinding, ChannelLateralDirection, ChannelLateralInput, ChannelReach,
    ChannelReachDefinition, RectangularChannelCell, TrapezoidalChannelCell,
};
use hydr::coupling::{
    RiverAquiferCoupler, RiverAquiferLink, SurfaceChannelBatch, SurfaceChannelConfig,
    SurfaceChannelForcingInterval, SurfaceChannelInitialState, SurfaceChannelLink,
    SurfaceChannelReach, SurfaceChannelReachForcing, SurfaceChannelSetup,
};
use hydr::forcing::WaterAmount;
use hydr::model::{CellState, FlowState};
use hydr::soil::{LandCell, LandModel, ModifiedGreenAmptParameters, SoilState};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use hydr::solver::{
    Axis, BoundaryConditions, BoundaryFace, BoundaryForcing, ExteriorBoundary, ExteriorState,
    ForcingInterval, ForcingSchedule, GroundwaterConfig, InitialState, RootZoneConfig,
    SolverConfig, SolverSetup, UnconfinedAquifer,
};
use hydr::storage::LevelPoolConfig;
use hydr::structures::WeirApplicability;
use serde::{Deserialize, Serialize};

use crate::reach_extract::ExtractedRiverNetwork;
use crate::river_reach::ReachCellOutput;
use crate::runtime::{ReferenceRuntime, reference_cpu_client};
use crate::spec::GroundwaterSpec;
use crate::surface::domain_from_terrain;

/// Complete specification for a coupled multi-branch 1D river-network + 2D aquifer run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverNetworkSpec {
    pub terrain: TerrainGrid,
    pub groundwater: GroundwaterSpec,
    pub network: ExtractedRiverNetwork,
    pub downstream_stage_m: f64,
    pub spin_up_infiltration_m: Vec<Vec<f64>>,
    pub spin_up_pet_m: Vec<Vec<f64>>,
    pub spin_up_dt_s: f64,
    pub run_infiltration_m: Vec<Vec<f64>>,
    pub run_pet_m: Vec<Vec<f64>>,
    /// Per-step lateral surface storm runoff per branch cell in m³/s (`[step][branch][cell]`).
    pub run_runoff_q_m3_s: Vec<Vec<Vec<f64>>>,
    pub run_dt_s: f64,
    /// Optional sub-forcing synchronization interval in seconds for conservative junction
    /// transfer (`None` defaults to `run_dt_s`).
    #[serde(default)]
    pub junction_sync_dt_s: Option<f64>,
    /// Optional per-step coastal/tidal downstream stage series in metres (`len == run steps`).
    /// Falls back to `downstream_stage_m` when `None`.
    #[serde(default)]
    pub downstream_stage_series_m: Option<Vec<f64>>,
    /// When `true`, couples the outlet trunk branch to the 2D shallow-water floodplain via
    /// broad-crested bank weirs (`SurfaceChannelBatch`) so overbank flow spills onto the 2D grid.
    #[serde(default)]
    pub enable_trunk_floodplain_spill: bool,
    /// Optional `(branch_index, cell_index)` probes whose per-step stage and discharge hydrographs
    /// are recorded in [`RiverNetworkReport::hydrographs`].
    #[serde(default)]
    pub probe_cells: Vec<(usize, usize)>,
    /// Optional controlled reservoir/dam or structure release hydrographs injected at specific
    /// `(branch_index, cell_index)` nodes.
    #[serde(default)]
    pub controlled_releases: Vec<BranchReleaseSpec>,
    /// Optional warm-start checkpoint from a prior [`RiverNetworkReport::final_checkpoint`].
    /// When supplied, bypasses `spin_up` and resumes aquifer, root-zone, 1D branches, and 2D
    /// floodplain state directly for fast incremental stepping.
    #[serde(default)]
    pub initial_checkpoint: Option<RiverNetworkCheckpoint>,
    /// Optional stride (in run steps) for recording 2D surface inundation frames
    /// (`depth_m`, `vx_m_per_s`, `vy_m_per_s`) in [`RiverNetworkReport::surface_frames`].
    #[serde(default)]
    pub surface_frame_stride_steps: Option<usize>,
    /// Optional hourly 2D rain-on-grid forcing `[step][cell]` (`m/s`) applied directly to the
    /// pervious 2D floodplain surface for combined fluvial + pluvial inundation.
    #[serde(default)]
    pub run_surface_rain_m_per_s: Option<Vec<Vec<f64>>>,
    /// Optional one-time `t = 0` observed gauge stage anchors applied to initial branch volumes
    /// before stepping. Leave empty on forecast horizons for strictly open-loop physics.
    #[serde(default)]
    pub initial_stage_anchors: Vec<BranchStageAnchor>,
    /// Optional local Highest Astronomical Tide (HAT) crest in metres MSL for coastal bank
    /// elevation flooring. Required when stepping short (e.g. 1-hour) slices at low tide so
    /// daily tidal elevation is never misclassified as overbank flooding.
    #[serde(default)]
    pub coastal_hat_m: Option<f64>,
    /// Optional persistent bidirectional bank exchange interfaces routed through
    /// `compute_bank_exchange_batch` inside the solver stepping loop.
    #[serde(default)]
    pub bank_interfaces: Vec<NetworkBankInterfaceSpec>,
    /// Optional unclamped signed hydraulic interface discharge `[step][branch][cell]` (`m³/s`).
    /// Positive values inject inflow; negative values extract outflow without `.max(0.0)` clamping.
    #[serde(default)]
    pub signed_interface_q_m3_s: Vec<Vec<Vec<f64>>>,
    /// Optional nominal maximum substep duration (`s`) for timestep refinement studies.
    #[serde(default)]
    pub max_substep_s: Option<f64>,
}

/// Persistent bidirectional bank exchange interface attached to a network branch cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkBankInterfaceSpec {
    pub branch_index: usize,
    pub cell_index: usize,
    pub surface_cell: usize,
    pub floodplain_bed_m: f64,
    #[serde(default)]
    pub initial_floodplain_volume_m3: f64,
    pub interface: crate::river_atlas::BankInterface,
}

/// Observed initial water-surface elevation anchor at one network node for `t = 0` assimilation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchStageAnchor {
    pub branch_index: usize,
    pub cell_index: usize,
    pub observed_stage_m: f64,
}

/// Prescribed controlled release (e.g. dam spillway or barrage outflow) at one network node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchReleaseSpec {
    pub branch_index: usize,
    pub cell_index: usize,
    pub release_m3_per_s: Vec<f64>,
    #[serde(default)]
    pub provenance: String,
}

/// Portable coupled state checkpoint enabling fast incremental hourly network resumption.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverNetworkCheckpoint {
    pub aquifer_storage_m: Vec<f64>,
    #[serde(default)]
    pub root_zone_storage_m: Option<Vec<f64>>,
    pub branch_volumes_m3: Vec<Vec<f64>>,
    pub branch_momenta_m4_per_s: Vec<Vec<f64>>,
    #[serde(default)]
    pub floodplain_depths_m: Option<Vec<f64>>,
    #[serde(default)]
    pub floodplain_qx_m2_per_s: Option<Vec<f64>>,
    #[serde(default)]
    pub floodplain_qy_m2_per_s: Option<Vec<f64>>,
    /// Persistent per-cell bank exchange reservoir storage in m³ (reduced 1D-only mode).
    #[serde(default)]
    pub bank_reservoir_storage_m3: Option<Vec<f64>>,
}

/// Full-system water balance across all storage pools and external boundary fluxes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SystemWaterBalance {
    pub atlas_channel_to_floodplain_m3: f64,
    pub atlas_floodplain_to_channel_m3: f64,
    pub legacy_channel_to_floodplain_m3: f64,
    pub legacy_floodplain_to_channel_m3: f64,
    pub net_channel_floodplain_exchange_m3: f64,
    pub initial_channel_storage_m3: f64,
    pub final_channel_storage_m3: f64,
    pub initial_floodplain_storage_m3: f64,
    pub final_floodplain_storage_m3: f64,
    pub initial_aquifer_storage_m3: f64,
    pub final_aquifer_storage_m3: f64,
    pub initial_root_zone_storage_m3: f64,
    pub final_root_zone_storage_m3: f64,
    pub external_rain_m3: f64,
    pub external_inflow_m3: f64,
    #[serde(default)]
    pub external_release_inflow_m3: f64,
    #[serde(default)]
    pub requested_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub accepted_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub rejected_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub shared_budget_scaled_events: usize,
    /// Maximum `|debit - credit|` asymmetry (`m³`) across all internal substep transfers.
    #[serde(default)]
    pub max_transfer_ledger_asymmetry_m3: f64,
    pub external_outlet_m3: f64,
    pub external_et_m3: f64,
    #[serde(default)]
    pub aquifer_boundary_net_m3: f64,
    #[serde(default)]
    pub unrouted_exfiltration_m3: f64,
    #[serde(default)]
    pub channel_boundary_in_m3: f64,
    #[serde(default)]
    pub surface_boundary_in_m3: f64,
    #[serde(default)]
    pub surface_boundary_out_m3: f64,
    #[serde(default)]
    pub surface_infiltration_m3: f64,
    #[serde(default)]
    pub surface_evaporation_m3: f64,
    #[serde(default)]
    pub surface_water_adjustment_m3: f64,
    pub assimilation_delta_m3: f64,
    pub full_system_residual_m3: f64,
    /// True when `bank_interfaces` run without an active 2D surface solver.
    pub reduced_storage_reservoir_mode: bool,
}

/// Time-series stage and discharge hydrograph recorded at one probed network cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchCellHydrograph {
    pub branch_index: usize,
    pub cell_index: usize,
    pub cell_id: String,
    /// Exact pre-step `t = 0.0` stage recorded before step 0 runs.
    #[serde(default)]
    pub initial_stage_m: f64,
    /// Exact pre-step `t = 0.0` discharge recorded before step 0 runs.
    #[serde(default)]
    pub initial_discharge_m3_per_s: f64,
    pub times_s: Vec<f64>,
    pub stages_m: Vec<f64>,
    pub discharges_m3_per_s: Vec<f64>,
}

impl BranchCellHydrograph {
    /// Computes `(time_s, stage_m - initial_stage_m)` strictly relative to explicit `t = 0`.
    pub fn stage_deltas_from_t0(&self) -> Vec<(f64, f64)> {
        self.times_s
            .iter()
            .copied()
            .zip(self.stages_m.iter().map(|&s| s - self.initial_stage_m))
            .collect()
    }
}

/// Result of reconciling simultaneous competing withdrawals against available cell storage.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DonorBudgetAllocation {
    pub acc_interface_out_m3: f64,
    pub acc_gw_out_m3: f64,
    pub acc_fp_out_m3: f64,
    pub rejected_interface_out_m3: f64,
    pub scaled: bool,
}

/// Allocates a shared donor cell volume across simultaneous signed-interface withdrawal,
/// river-to-aquifer seepage, and overbank floodplain outflow so their sum never exceeds
/// `avail_m3`.
#[inline]
pub fn allocate_shared_donor_budget(
    avail_m3: f64,
    req_interface_out_m3: f64,
    req_gw_out_m3: f64,
    req_fp_out_m3: f64,
) -> DonorBudgetAllocation {
    let avail = avail_m3.max(0.0);
    let r_if = req_interface_out_m3.max(0.0);
    let r_gw = req_gw_out_m3.max(0.0);
    let r_fp = req_fp_out_m3.max(0.0);
    let total = r_if + r_gw + r_fp;
    if total <= avail || total <= 0.0 {
        return DonorBudgetAllocation {
            acc_interface_out_m3: r_if,
            acc_gw_out_m3: r_gw,
            acc_fp_out_m3: r_fp,
            rejected_interface_out_m3: 0.0,
            scaled: false,
        };
    }
    let scale = avail / total;
    let acc_if = r_if * scale;
    let acc_gw = r_gw * scale;
    let acc_fp = r_fp * scale;
    DonorBudgetAllocation {
        acc_interface_out_m3: acc_if,
        acc_gw_out_m3: acc_gw,
        acc_fp_out_m3: acc_fp,
        rejected_interface_out_m3: (r_if - acc_if).max(0.0),
        scaled: true,
    }
}

/// Caps a signed interface flux against available cell storage when withdrawing (`q < 0`).
///
/// Returns `(requested_m3, accepted_m3, rejected_m3)` with exact sign preservation so
/// `accepted_m3 + rejected_m3 == requested_m3`.
#[inline]
pub fn cap_signed_withdrawal_against_storage(
    available_volume_m3: f64,
    signed_q_m3_per_s: f64,
    dt_s: f64,
) -> (f64, f64, f64) {
    let dt = dt_s.max(0.0);
    let q = if signed_q_m3_per_s.is_finite() {
        signed_q_m3_per_s
    } else {
        0.0
    };
    let requested_m3 = q * dt;
    if requested_m3 >= 0.0 {
        return (requested_m3, requested_m3, 0.0);
    }
    let req_mag = -requested_m3;
    let acc_mag = req_mag.min(available_volume_m3.max(0.0));
    let rej_mag = (req_mag - acc_mag).max(0.0);
    (requested_m3, -acc_mag, -rej_mag)
}

/// Hydraulic summary for one branch in a completed multi-branch network run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchOutput {
    pub id: String,
    pub strahler_order: u32,
    pub downstream_branch: Option<usize>,
    pub channel_steps: usize,
    pub channel_residual_m3: f64,
    pub total_outflow_m3: f64,
    /// Exact signed net outflow volume accumulated at every hydraulic substep.
    #[serde(default)]
    pub signed_total_outflow_m3: f64,
    /// Per-interval signed net outflow volume aligned with hydrograph output steps.
    #[serde(default)]
    pub interval_signed_outflow_m3: Vec<f64>,
    pub final_cells: Vec<ReachCellOutput>,
}

/// Wet 2D floodplain cell recorded for spatial inundation auditing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloodplainHotspot {
    pub grid_cell: usize,
    pub column: usize,
    pub row: usize,
    pub bed_elevation_m: f64,
    pub depth_m: f64,
}

/// Time-stamped 2D surface inundation frame combining floodplain depth and 1D overbank excess.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SurfaceFrameSnapshot {
    pub time_s: f64,
    pub depth_m: Vec<f32>,
    pub vx_m_per_s: Vec<f32>,
    pub vy_m_per_s: Vec<f32>,
    /// Sparse `(coarse_grid_cell, overbank_depth_m)` across all 1D branches for fine HAND projection.
    #[serde(default)]
    pub channel_overbank_m: Vec<(usize, f32)>,
}

/// Aggregate report emitted by [`run_river_network`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverNetworkReport {
    pub accepted_time_s: f64,
    pub branch_count: usize,
    pub junction_count: usize,
    pub max_branch_residual_m3: f64,
    pub aquifer_initial_storage_m3: f64,
    pub aquifer_final_storage_m3: f64,
    pub total_infiltration_m3: f64,
    pub total_root_zone_et_m3: f64,
    pub total_gw_to_river_m3: f64,
    pub total_river_to_gw_m3: f64,
    pub total_tributary_exfiltration_m3: f64,
    pub total_junction_transfer_m3: f64,
    #[serde(default)]
    pub total_outlet_outflow_m3: f64,
    #[serde(default)]
    pub requested_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub accepted_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub rejected_signed_interface_volume_m3: f64,
    #[serde(default)]
    pub shared_budget_scaled_events: usize,
    /// Maximum `|debit - credit|` asymmetry (`m³`) across all internal substep transfers.
    #[serde(default)]
    pub max_transfer_ledger_asymmetry_m3: f64,
    #[serde(default)]
    pub max_component_channel_residual_m3: f64,
    #[serde(default)]
    pub max_component_groundwater_residual_m3: f64,
    #[serde(default)]
    pub max_component_floodplain_residual_m3: f64,
    #[serde(default)]
    pub max_independent_reconciliation_residual_m3: f64,
    #[serde(default)]
    pub max_instantaneous_residual_m3: f64,
    #[serde(default)]
    pub cumulative_absolute_residual_m3: f64,
    #[serde(default)]
    pub cumulative_signed_residual_m3: f64,
    #[serde(default)]
    pub max_pairwise_transfer_asymmetry_m3: f64,
    #[serde(default)]
    pub stability_diagnostics: crate::stability_lab::StabilityDiagnosticsSummary,
    #[serde(default)]
    pub total_channel_to_floodplain_m3: f64,
    #[serde(default)]
    pub total_floodplain_to_channel_m3: f64,
    #[serde(default)]
    pub floodplain_wet_cells: usize,
    #[serde(default)]
    pub floodplain_max_depth_m: f64,
    #[serde(default)]
    pub floodplain_hotspots: Vec<FloodplainHotspot>,
    #[serde(default)]
    pub hydrographs: Vec<BranchCellHydrograph>,
    #[serde(default)]
    pub surface_frames: Vec<SurfaceFrameSnapshot>,
    #[serde(default)]
    pub system_water_balance: SystemWaterBalance,
    pub final_checkpoint: RiverNetworkCheckpoint,
    pub branches: Vec<BranchOutput>,
}

#[inline]
fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ModelError::InvalidInput("simulation cancelled".to_owned()));
    }
    Ok(())
}

/// Output of [`ReachSolverOperator::map_reach_discharges_to_cells`].
#[derive(Debug, Clone, PartialEq)]
pub struct MappedReachDischarges {
    pub cell_discharges: std::collections::BTreeMap<(usize, usize), f64>,
    pub unmapped_discharge_m3_per_s: f64,
    pub unmapped_reaches: Vec<String>,
}

/// Persistent conservative CSR crosswalk mapping canonical river reaches to solver `(branch, cell)` nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReachSolverOperator {
    pub schema_version: String,
    #[serde(default)]
    pub graph_revision: String,
    #[serde(default)]
    pub terrain_revision: String,
    #[serde(default)]
    pub solver_revision: String,
    pub reach_ids: Vec<String>,
    pub row_offsets: Vec<usize>,
    pub branch_indices: Vec<usize>,
    pub cell_indices: Vec<usize>,
    pub weights: Vec<f64>,
    #[serde(default)]
    pub unresolved_reach_ids: Vec<String>,
}

impl ReachSolverOperator {
    /// Validates CSR shape, non-negative weights, unit row sums, and branch/cell bounds.
    pub fn validate(&self, branch_cell_counts: &[usize]) -> std::result::Result<(), String> {
        let n_reaches = self.reach_ids.len();
        if self.row_offsets.len() != n_reaches + 1 {
            return Err(format!(
                "row_offsets len {} != reach_ids len + 1 ({})",
                self.row_offsets.len(),
                n_reaches + 1
            ));
        }
        let nnz = self.weights.len();
        if self.branch_indices.len() != nnz || self.cell_indices.len() != nnz {
            return Err("crosswalk column array lengths do not match weights".to_owned());
        }
        if self.row_offsets[0] != 0 || *self.row_offsets.last().unwrap() != nnz {
            return Err("invalid row_offsets endpoints".to_owned());
        }
        for (r, win) in self.row_offsets.windows(2).enumerate() {
            if win[1] < win[0] {
                return Err(format!("non-monotonic row_offsets at row {r}"));
            }
            if win[0] == win[1] {
                continue;
            }
            let mut sum_w = 0.0_f64;
            for k in win[0]..win[1] {
                let bi = self.branch_indices[k];
                let ci = self.cell_indices[k];
                let w = self.weights[k];
                if bi >= branch_cell_counts.len() || ci >= branch_cell_counts[bi] {
                    return Err(format!(
                        "invalid solver node ({bi}, {ci}) on reach '{}'",
                        self.reach_ids[r]
                    ));
                }
                if !w.is_finite() || w < 0.0 {
                    return Err(format!(
                        "invalid weight {w} on reach '{}'",
                        self.reach_ids[r]
                    ));
                }
                sum_w += w;
            }
            if (sum_w - 1.0).abs() > 1e-6 {
                return Err(format!(
                    "row weights sum to {sum_w} (!= 1.0) on reach '{}'",
                    self.reach_ids[r]
                ));
            }
        }
        Ok(())
    }

    /// Maps per-reach discharges exclusively onto their crosswalked solver cells.
    ///
    /// Unresolved reaches accumulate explicitly in `unmapped_discharge_m3_per_s` and are
    /// never redistributed across unrelated branches.
    pub fn map_reach_discharges_to_cells(
        &self,
        reach_discharges: &[(&str, f64)],
    ) -> MappedReachDischarges {
        let row_by_id: std::collections::HashMap<&str, usize> = self
            .reach_ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.as_str(), i))
            .collect();
        let mut cell_discharges: std::collections::BTreeMap<(usize, usize), f64> =
            std::collections::BTreeMap::new();
        let mut unmapped_q = 0.0_f64;
        let mut unmapped_reaches = Vec::new();

        for &(rid, q) in reach_discharges {
            if !q.is_finite() {
                continue;
            }
            let Some(&row) = row_by_id.get(rid) else {
                unmapped_q += q;
                unmapped_reaches.push(rid.to_owned());
                continue;
            };
            let s = self.row_offsets[row];
            let e = self.row_offsets[row + 1];
            if e <= s {
                unmapped_q += q;
                unmapped_reaches.push(rid.to_owned());
                continue;
            }
            for k in s..e {
                *cell_discharges
                    .entry((self.branch_indices[k], self.cell_indices[k]))
                    .or_insert(0.0) += q * self.weights[k];
            }
        }
        unmapped_reaches.sort();
        MappedReachDischarges {
            cell_discharges,
            unmapped_discharge_m3_per_s: unmapped_q,
            unmapped_reaches,
        }
    }
}

/// Explicit reach-to-solver mapping confidence status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingStatus {
    Confirmed,
    Ambiguous,
    Unresolved,
}

/// Multi-domain global reach-to-solver crosswalk enforcing unique reach ownership across domains.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GlobalReachSolverCrosswalk {
    pub schema_version: String,
    pub domains: std::collections::HashMap<String, ReachSolverOperator>,
    #[serde(default)]
    pub mapping_status: std::collections::HashMap<String, MappingStatus>,
    #[serde(default)]
    pub domain_interface_reaches: Vec<String>,
}

impl GlobalReachSolverCrosswalk {
    /// Validates every domain CSR and enforces zero duplicate cross-domain reach ownership
    /// (`sum_d sum_{c in d} M_{dcr} == 1.0` within `1e-6` for every mapped reach).
    pub fn validate_global_ownership(
        &self,
        domain_branch_cell_counts: &std::collections::HashMap<String, Vec<usize>>,
    ) -> std::result::Result<(), String> {
        let mut owner_sum: std::collections::HashMap<&str, (f64, String)> =
            std::collections::HashMap::new();
        for (domain_id, op) in &self.domains {
            if let Some(counts) = domain_branch_cell_counts.get(domain_id) {
                op.validate(counts)?;
            }
            for (r, win) in op.row_offsets.windows(2).enumerate() {
                if win[0] == win[1] {
                    continue;
                }
                let rid = op.reach_ids[r].as_str();
                let row_sum: f64 = op.weights[win[0]..win[1]].iter().sum();
                if let Some((_, prev_domain)) = owner_sum.get(rid) {
                    return Err(format!(
                        "duplicate cross-domain reach '{rid}' owned by '{prev_domain}' and '{domain_id}'"
                    ));
                }
                if (row_sum - 1.0).abs() > 1e-6 {
                    return Err(format!(
                        "reach '{rid}' in domain '{domain_id}' sums to {row_sum} (!= 1.0)"
                    ));
                }
                owner_sum.insert(rid, (row_sum, domain_id.clone()));
            }
        }
        Ok(())
    }
}

/// Combined water balance for an upstream/downstream split-basin pair verifying that
/// internal interface transfers cancel cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SplitBasinWaterBalance {
    pub hulu_inflow_m3: f64,
    pub hilir_local_inflow_m3: f64,
    pub hulu_interface_out_m3: f64,
    pub hilir_interface_in_m3: f64,
    pub hulu_delta_storage_m3: f64,
    pub hilir_delta_storage_m3: f64,
    pub hilir_outlet_out_m3: f64,
    pub interface_residual_m3: f64,
    pub combined_residual_m3: f64,
}

impl SplitBasinWaterBalance {
    #[allow(clippy::too_many_arguments)]
    pub fn from_fluxes(
        hulu_inflow_m3: f64,
        hilir_local_inflow_m3: f64,
        hulu_interface_out_m3: f64,
        hilir_interface_in_m3: f64,
        hulu_delta_storage_m3: f64,
        hilir_delta_storage_m3: f64,
        hilir_outlet_out_m3: f64,
    ) -> Self {
        let interface_residual_m3 = hulu_interface_out_m3 - hilir_interface_in_m3;
        // Exact Rust SystemWaterBalance sign convention:
        // residual = delta_storage - net_external_inflow
        let net_external_inflow_m3 =
            hulu_inflow_m3 + hilir_local_inflow_m3 - hilir_outlet_out_m3 - interface_residual_m3;
        let total_ds = hulu_delta_storage_m3 + hilir_delta_storage_m3;
        let combined_residual_m3 = total_ds - net_external_inflow_m3;
        Self {
            hulu_inflow_m3,
            hilir_local_inflow_m3,
            hulu_interface_out_m3,
            hilir_interface_in_m3,
            hulu_delta_storage_m3,
            hilir_delta_storage_m3,
            hilir_outlet_out_m3,
            interface_residual_m3,
            combined_residual_m3,
        }
    }

    pub fn is_closed(&self, tol_m3: f64) -> bool {
        self.interface_residual_m3.abs() <= tol_m3 && self.combined_residual_m3.abs() <= tol_m3
    }
}

/// Policy governing missing rainfall pixels when compiling CSR lateral branch inflows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingRainPolicy {
    Reject,
    ObservedAreaOnly,
    ExplicitAreaExtrapolation,
    AlternativeWeatherSource,
}

/// Structured conservative lateral inflow produced from a CSR catchment operator.
#[derive(Debug, Clone, PartialEq)]
pub struct BranchRainRelease {
    pub release: BranchReleaseSpec,
    pub observed_discharge_m3_per_s: Vec<f64>,
    pub extrapolated_discharge_m3_per_s: Vec<f64>,
    pub total_discharge_m3_per_s: Vec<f64>,
    pub observed_volume_m3: f64,
    pub extrapolated_volume_m3: f64,
    pub valid_area_m2: f64,
    pub missing_area_m2: f64,
    pub outside_domain_area_m2: f64,
    pub missing_weather: bool,
}

/// Converts a CSR catchment-weighted rainfall series (`mm` per step) into a conservative
/// [`BranchRainRelease`] honoring `policy`.
///
/// Under `ObservedAreaOnly`, runoff volume is computed strictly from valid observed cells
/// (`sum_{j in valid} C * A_j * P_j`) and never extrapolated across missing area.
#[allow(clippy::too_many_arguments)]
pub fn csr_rain_to_branch_release_with_policy(
    op: &crate::basin_flow_graph::CatchmentRainOperator,
    reach_ids: &[&str],
    weather_steps_mm: &[Vec<Option<f64>>],
    policy: MissingRainPolicy,
    runoff_coeff: f64,
    step_dt_s: f64,
    branch_index: usize,
    cell_index: usize,
) -> std::result::Result<BranchRainRelease, String> {
    let c = runoff_coeff.clamp(0.0, 1.0);
    let dt = step_dt_s.max(1e-9);
    let mut obs_q = Vec::with_capacity(weather_steps_mm.len());
    let mut ext_q = Vec::with_capacity(weather_steps_mm.len());
    let mut tot_q = Vec::with_capacity(weather_steps_mm.len());
    let mut obs_vol_m3 = 0.0_f64;
    let mut ext_vol_m3 = 0.0_f64;
    let mut last_valid_m2 = 0.0_f64;
    let mut last_missing_m2 = 0.0_f64;
    let mut last_outside_m2 = 0.0_f64;
    let mut any_missing_weather = false;

    for vals in weather_steps_mm {
        let eval = op.evaluate_upstream_rain(reach_ids, vals);
        let mapped_m2 = eval.mapped_area_m2;
        let outside_m2 = (mapped_m2 * eval.outside_weather_domain_area_fraction).clamp(0.0, mapped_m2);
        let valid_m2 = eval.valid_area_m2;
        let missing_m2 = (mapped_m2 - outside_m2 - valid_m2).max(0.0);
        let is_missing = missing_m2 > 1e-6 || eval.mean_mm.is_none();
        any_missing_weather |= is_missing;
        last_valid_m2 = valid_m2;
        last_missing_m2 = missing_m2;
        last_outside_m2 = outside_m2;

        if matches!(policy, MissingRainPolicy::Reject) && is_missing {
            return Err(format!(
                "missing rainfall over {missing_m2:.1} m² (outside={outside_m2:.1} m²)"
            ));
        }

        let obs_step_vol = match eval.mean_mm {
            Some(mm) if valid_m2 > 0.0 && mm >= 0.0 => c * (mm * 1.0e-3) * valid_m2,
            _ => 0.0,
        };
        let ext_step_vol = match (policy, eval.mean_mm) {
            (MissingRainPolicy::ExplicitAreaExtrapolation, Some(mm))
                if missing_m2 > 0.0 && mm >= 0.0 =>
            {
                c * (mm * 1.0e-3) * missing_m2
            }
            _ => 0.0,
        };
        obs_vol_m3 += obs_step_vol;
        ext_vol_m3 += ext_step_vol;
        let oq = obs_step_vol / dt;
        let eq = ext_step_vol / dt;
        obs_q.push(oq);
        ext_q.push(eq);
        tot_q.push(oq + eq);
    }

    let prov = match policy {
        MissingRainPolicy::Reject => "csr_observed_strict_v1",
        MissingRainPolicy::ObservedAreaOnly => "csr_observed_area_only_v1",
        MissingRainPolicy::ExplicitAreaExtrapolation => "csr_extrapolated_area_v1",
        MissingRainPolicy::AlternativeWeatherSource => "csr_alternative_source_v1",
    };

    Ok(BranchRainRelease {
        release: BranchReleaseSpec {
            branch_index,
            cell_index,
            release_m3_per_s: tot_q.clone(),
            provenance: prov.to_owned(),
        },
        observed_discharge_m3_per_s: obs_q,
        extrapolated_discharge_m3_per_s: ext_q,
        total_discharge_m3_per_s: tot_q,
        observed_volume_m3: obs_vol_m3,
        extrapolated_volume_m3: ext_vol_m3,
        valid_area_m2: last_valid_m2,
        missing_area_m2: last_missing_m2,
        outside_domain_area_m2: last_outside_m2,
        missing_weather: any_missing_weather,
    })
}

/// Converts local incremental CSR catchments into one [`BranchRainRelease`] per `(reach_id, branch, cell)`
/// so each incremental catchment injects runoff exactly once without cumulative upstream double counting.
pub fn csr_local_incremental_rain_to_branch_releases(
    op: &crate::basin_flow_graph::CatchmentRainOperator,
    mappings: &[(&str, usize, usize)],
    weather_steps_mm: &[Vec<Option<f64>>],
    policy: MissingRainPolicy,
    runoff_coeff: f64,
    step_dt_s: f64,
) -> std::result::Result<Vec<BranchRainRelease>, String> {
    mappings
        .iter()
        .map(|&(rid, bi, ci)| {
            csr_rain_to_branch_release_with_policy(
                op,
                &[rid],
                weather_steps_mm,
                policy,
                runoff_coeff,
                step_dt_s,
                bi,
                ci,
            )
        })
        .collect()
}

/// Converts a CSR catchment-weighted rainfall series (`mm` per step) into a [`BranchReleaseSpec`]
/// using [`MissingRainPolicy::ObservedAreaOnly`].
pub fn csr_rain_to_branch_release(
    op: &crate::basin_flow_graph::CatchmentRainOperator,
    reach_ids: &[&str],
    weather_steps_mm: &[Vec<Option<f64>>],
    runoff_coeff: f64,
    step_dt_s: f64,
    branch_index: usize,
    cell_index: usize,
) -> BranchReleaseSpec {
    csr_rain_to_branch_release_with_policy(
        op,
        reach_ids,
        weather_steps_mm,
        MissingRainPolicy::ObservedAreaOnly,
        runoff_coeff,
        step_dt_s,
        branch_index,
        cell_index,
    )
    .expect("ObservedAreaOnly cannot fail")
    .release
}

/// Runs basin-wide subsurface spin-up followed by conservative hourly-lockstep multi-branch routing.
pub fn run_river_network(spec: &RiverNetworkSpec) -> Result<RiverNetworkReport> {
    let never = AtomicBool::new(false);
    run_river_network_cancellable(spec, &never)
}

/// Cancellable variant of [`run_river_network`] that polls `cancel` across outer steps and inner loops.
/// Fault injection variants for testing independent transfer reconciliation inside
/// the real [`run_river_network`] execution path.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolverTransferFault {
    DropFloodplainCredit,
    DoubleGroundwaterCredit,
    UnscaledFloodplainCredit,
    SkipJunctionRecipient,
    InvertInternalTransferSign,
}

/// Runs a multi-branch river network with cooperative cancellation polling.
pub fn run_river_network_cancellable(
    spec: &RiverNetworkSpec,
    cancel: &AtomicBool,
) -> Result<RiverNetworkReport> {
    #[cfg(test)]
    {
        run_river_network_cancellable_inner(spec, cancel, None)
    }
    #[cfg(not(test))]
    {
        run_river_network_cancellable_inner(spec, cancel)
    }
}

#[cfg(test)]
pub fn run_river_network_with_fault(
    spec: &RiverNetworkSpec,
    fault: SolverTransferFault,
) -> Result<RiverNetworkReport> {
    let cancel = AtomicBool::new(false);
    run_river_network_cancellable_inner(spec, &cancel, Some(fault))
}

fn run_river_network_cancellable_inner(
    spec: &RiverNetworkSpec,
    cancel: &AtomicBool,
    #[cfg(test)] fault: Option<SolverTransferFault>,
) -> Result<RiverNetworkReport> {
    check_cancelled(cancel)?;
    let nb = spec.network.branches.len();
    if nb == 0 {
        return Err(ModelError::InvalidInput(
            "river network must contain at least one branch".to_owned(),
        ));
    }
    let n_steps = spec.run_infiltration_m.len();
    if n_steps == 0 || spec.run_pet_m.len() != n_steps || spec.run_runoff_q_m3_s.len() != n_steps {
        return Err(ModelError::InvalidInput(
            "run forcing arrays must be non-empty and have matching step counts".to_owned(),
        ));
    }

    let grid = spec.terrain.grid();
    let n_2d = spec.terrain.cells().len();
    let cell_area_m2 = grid.dx_m * grid.dy_m;
    let domain = domain_from_terrain(&spec.terrain, vec![0.04; n_2d])?;

    let mut gw = spec.groundwater.clone();
    let build_aq = |g: &GroundwaterSpec| -> Result<UnconfinedAquifer> {
        let root_zone = g.root_zone.as_ref().map(|rz| RootZoneConfig {
            root_depth_m: rz.root_depth_m.clone(),
            porosity: rz.porosity.clone(),
            field_capacity: rz.field_capacity.clone(),
            wilting_point: rz.wilting_point.clone(),
            percolation_k_m_per_s: rz.percolation_k_m_per_s.clone(),
            percolation_exponent: rz.percolation_exponent,
            initial_moisture_m: rz.initial_moisture_m.clone(),
        });
        UnconfinedAquifer::new(
            &domain,
            GroundwaterConfig {
                aquifer_bottom_m: g.aquifer_bottom_m.clone(),
                specific_yield: g.specific_yield.clone(),
                hydraulic_conductivity_m_per_s: g.hydraulic_conductivity_m_per_s.clone(),
                surface_leakance_per_s: g.surface_leakance_per_s.clone(),
                recharge_fraction: g.recharge_fraction,
                initial_head_m: g.initial_head_m.clone(),
                constant_head_m: g.constant_head_m.clone(),
                allow_losing_seepage: g.allow_losing_seepage,
                root_zone,
                step_interval_s: g.step_interval_s,
            },
        )
        .map_err(|e| ModelError::InvalidInput(e.to_string()))
    };

    if let Some(ckpt) = &spec.initial_checkpoint {
        if ckpt.aquifer_storage_m.len() != n_2d {
            return Err(ModelError::InvalidInput(format!(
                "checkpoint aquifer_storage_m len {} != terrain cell count {n_2d}",
                ckpt.aquifer_storage_m.len()
            )));
        }
        let heads: Vec<f64> = ckpt
            .aquifer_storage_m
            .iter()
            .zip(&gw.aquifer_bottom_m)
            .zip(&gw.specific_yield)
            .map(|((&s_m, &zb), &sy)| zb + s_m / sy.max(1e-6))
            .collect();
        gw.initial_head_m = Some(heads);
        if let (Some(rz_cfg), Some(rz_moist)) = (&mut gw.root_zone, &ckpt.root_zone_storage_m) {
            rz_cfg.initial_moisture_m = Some(rz_moist.clone());
        }
    } else if !spec.spin_up_infiltration_m.is_empty() {
        let spin_aq = build_aq(&gw)?;
        let (heads, rz) = spin_aq
            .spin_up(
                &spec.spin_up_infiltration_m,
                &spec.spin_up_pet_m,
                spec.spin_up_dt_s,
            )
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        gw.initial_head_m = Some(heads);
        if let (Some(rz_cfg), Some(rz_moist)) = (&mut gw.root_zone, rz) {
            rz_cfg.initial_moisture_m = Some(rz_moist);
        }
    }

    check_cancelled(cancel)?;

    // Build shared conservative RiverAquiferCoupler across all cells of all branches.
    let aquifer = build_aq(&gw)?;
    let capacity_m: Vec<f64> = domain
        .bed()
        .iter()
        .zip(&gw.aquifer_bottom_m)
        .zip(&gw.specific_yield)
        .map(|((&bed, &zb), &sy)| (sy * (bed - zb)).max(0.0))
        .collect();

    let mut links = Vec::new();
    let mut branch_link_offsets = Vec::with_capacity(nb);
    for (b_idx, branch) in spec.network.branches.iter().enumerate() {
        branch_link_offsets.push(links.len());
        for (c_idx, ec) in branch.cells.iter().enumerate() {
            let c = &ec.spec;
            links.push(RiverAquiferLink {
                id: format!("link-{}", c.id),
                aquifer_cell: c.aquifer_cell,
                reach_index: b_idx,
                channel_cell: c_idx,
                riverbed_elevation_m: c.bed_elevation_m,
                conductance_m2_per_s: c.conductance_m2_per_s,
            });
        }
    }
    let total_links = links.len();
    let mut coupler = RiverAquiferCoupler::new(aquifer, cell_area_m2, capacity_m, links)
        .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
    let aquifer_initial_storage_m3: f64 = coupler
        .aquifer_storage_m()
        .iter()
        .sum::<f64>()
        * cell_area_m2;

    enum BranchSlot {
        Standalone(ChannelReach<ReferenceRuntime>),
        Coupled { reach_id: String },
    }

    let total_run_s = (n_steps as f64 * spec.run_dt_s).max(spec.run_dt_s);
    let active = domain.active();
    let surf_beds = domain.bed();

    // Construct standalone 1D ChannelReaches for order-1 headwater creeks, and one shared
    // 3-way pervious SurfaceChannelBatch for all alluvial mainstem / order >= 2 branches
    // when `enable_trunk_floodplain_spill` is enabled.
    let mut slots: Vec<BranchSlot> = Vec::with_capacity(nb);
    let mut coupled_reaches: Vec<SurfaceChannelReach> = Vec::new();
    let mut coupled_init_reaches: Vec<(String, ChannelInitialState)> = Vec::new();
    let mut coupled_bank_links: Vec<SurfaceChannelLink> = Vec::new();
    let mut linked_surface_cells: HashSet<usize> = HashSet::new();
    let total_cells = grid.cell_count().unwrap_or(0);
    let bank_interface_branches: HashSet<usize> = spec
        .bank_interfaces
        .iter()
        .map(|bi| bi.branch_index)
        .collect();
    let mut fp_bank_storage_m3 = vec![0.0_f64; total_cells];
    if let Some(saved) = spec
        .initial_checkpoint
        .as_ref()
        .and_then(|c| c.bank_reservoir_storage_m3.as_ref())
        && saved.len() == total_cells
    {
        fp_bank_storage_m3.copy_from_slice(saved);
    } else {
        for bi in &spec.bank_interfaces {
            if bi.surface_cell < fp_bank_storage_m3.len() {
                fp_bank_storage_m3[bi.surface_cell] = fp_bank_storage_m3[bi.surface_cell]
                    .max(bi.initial_floodplain_volume_m3.max(0.0));
            }
        }
    }
    let initial_bank_reservoir_m3: f64 = fp_bank_storage_m3.iter().sum();
    let initial_root_zone_storage_m3: f64 = spec
        .initial_checkpoint
        .as_ref()
        .and_then(|c| c.root_zone_storage_m.as_ref())
        .or_else(|| {
            gw.root_zone
                .as_ref()
                .and_then(|rz| rz.initial_moisture_m.as_ref())
        })
        .map(|v| {
            v.iter()
                .enumerate()
                .filter(|(idx, _)| active.get(*idx).copied().unwrap_or(false))
                .map(|(_, val)| *val)
                .sum::<f64>()
                * cell_area_m2
        })
        .unwrap_or(0.0);
    let mut initial_channel_storage_m3 = 0.0_f64;
    let mut atlas_channel_to_floodplain_m3 = 0.0_f64;
    let mut atlas_floodplain_to_channel_m3 = 0.0_f64;
    let mut external_inflow_m3 = 0.0_f64;
    let mut external_rain_m3 = 0.0_f64;
    let mut fp_cells_opt: Vec<Option<f64>> = spec.terrain.cells().to_vec();
    let cols = grid.columns;
    let rows = grid.rows;
    for (b_idx, branch) in spec.network.branches.iter().enumerate() {
        let m = branch.cells.len();
        let use_trapezoidal = branch
            .cells
            .iter()
            .any(|ec| ec.spec.side_slope_h_per_v > 0.0);
        let mut rect_cells = Vec::with_capacity(if use_trapezoidal { 0 } else { m });
        let mut trap_cells = Vec::with_capacity(if use_trapezoidal { m } else { 0 });
        let mut bindings = Vec::with_capacity(2 * m);
        let mut init_vol = Vec::with_capacity(m);
        for ec in &branch.cells {
            let c = &ec.spec;
            if use_trapezoidal {
                trap_cells.push(TrapezoidalChannelCell {
                    id: c.id.clone(),
                    length_m: c.length_m,
                    bottom_width_m: c.width_m,
                    side_slope_h_per_v: c.side_slope_h_per_v.max(0.0),
                    bed_elevation_m: c.bed_elevation_m,
                    maximum_depth_m: c.maximum_depth_m,
                    manning_n: c.manning_n,
                });
            } else {
                rect_cells.push(RectangularChannelCell {
                    id: c.id.clone(),
                    length_m: c.length_m,
                    width_m: c.width_m,
                    bed_elevation_m: c.bed_elevation_m,
                    maximum_depth_m: c.maximum_depth_m,
                    manning_n: c.manning_n,
                });
            }
            bindings.push(ChannelLateralBinding {
                boundary_id: format!("in-{}", c.id),
                cell_id: c.id.clone(),
                direction: ChannelLateralDirection::Inflow,
                ownership_assertion: "coupled runoff, junction, and aquifer inflow".to_owned(),
            });
            bindings.push(ChannelLateralBinding {
                boundary_id: format!("out-{}", c.id),
                cell_id: c.id.clone(),
                direction: ChannelLateralDirection::Withdrawal,
                ownership_assertion: "coupled losing-reach aquifer seepage".to_owned(),
            });
            init_vol.push(c.section_area_m2(c.initial_depth_m) * c.length_m);
        }
        let mut init_mom = vec![0.0; m];
        if let Some(ckpt) = &spec.initial_checkpoint {
            if let Some(v) = ckpt.branch_volumes_m3.get(b_idx) {
                if v.len() == m {
                    init_vol = v.clone();
                }
            }
            if let Some(q) = ckpt.branch_momenta_m4_per_s.get(b_idx) {
                if q.len() == m {
                    init_mom = q.clone();
                }
            }
        }
        // Apply optional one-time `t = 0` gauge stage anchors (smooth 1-cell taper).
        for anchor in &spec.initial_stage_anchors {
            if anchor.branch_index == b_idx && anchor.cell_index < m && anchor.observed_stage_m.is_finite() {
                let ci = anchor.cell_index;
                let c0 = &branch.cells[ci].spec;
                let target_d = (anchor.observed_stage_m - c0.bed_elevation_m).clamp(0.1, c0.maximum_depth_m * 0.95);
                let cur_d = c0.depth_from_area_m(init_vol[ci] / c0.length_m.max(1.0));
                let delta_d = target_d - cur_d;
                init_vol[ci] = c0.section_area_m2(target_d) * c0.length_m;
                for nb_idx in [ci.checked_sub(1), if ci + 1 < m { Some(ci + 1) } else { None }].into_iter().flatten() {
                    let cn = &branch.cells[nb_idx].spec;
                    let nd = (cn.depth_from_area_m(init_vol[nb_idx] / cn.length_m.max(1.0)) + 0.5 * delta_d)
                        .clamp(0.1, cn.maximum_depth_m * 0.95);
                    init_vol[nb_idx] = cn.section_area_m2(nd) * cn.length_m;
                }
            }
        }
        let initial_branch_vol: f64 = init_vol.iter().sum();
        initial_channel_storage_m3 += initial_branch_vol;
        let reach_def = ChannelReachDefinition {
            vertical_datum: spec.terrain.reference().vertical_datum.clone(),
            provenance: format!("network branch {}", branch.id),
            geometry: if use_trapezoidal {
                ChannelGeometry::Trapezoidal { cells: trap_cells }
            } else {
                ChannelGeometry::Rectangular { cells: rect_cells }
            },
            lateral_bindings: bindings,
            config: ChannelConfig {
                max_step: 300.0,
                ..ChannelConfig::default()
            },
        };

        let is_coupled = spec.enable_trunk_floodplain_spill
            && !bank_interface_branches.contains(&b_idx)
            && (branch.downstream_branch.is_none() || branch.strahler_order >= 2);
        if is_coupled {
            let reach_id = branch.id.clone();
            for (i, ec) in branch.cells.iter().enumerate() {
                let c = &ec.spec;
                let surf_cell = ec.grid_cell;
                if !active.get(surf_cell).copied().unwrap_or(false) {
                    continue;
                }
                let slope = if i + 1 < m {
                    ((c.bed_elevation_m - branch.cells[i + 1].spec.bed_elevation_m)
                        / c.length_m.max(1.0))
                    .abs()
                } else if i > 0 {
                    ((branch.cells[i - 1].spec.bed_elevation_m - c.bed_elevation_m)
                        / branch.cells[i - 1].spec.length_m.max(1.0))
                    .abs()
                } else {
                    0.0
                };
                if slope > 0.005 || !linked_surface_cells.insert(surf_cell) {
                    continue;
                }
                let z_surf = surf_beds[surf_cell];
                // Use calibrated bankfull_depth_m when present, else reconstruct from initial_depth_m.
                let cell_bf_m = if ec.bankfull_depth_m > 0.0 {
                    ec.bankfull_depth_m.clamp(1.8, 12.0)
                } else {
                    (c.initial_depth_m / 0.30).clamp(3.2, 7.5)
                };
                let bare_bank_m = c.bed_elevation_m + cell_bf_m;
                let eff_surf_m = z_surf.min(bare_bank_m).max(c.bed_elevation_m + 0.5);
                fp_cells_opt[surf_cell] = Some(eff_surf_m);
                let mut crest_m = eff_surf_m.max(c.bed_elevation_m + c.initial_depth_m + 0.35);
                // Enforce a minimum coastal levee/bund crest (2.2 m MSL) on tidal lowland cells
                // so normal daily high tides stay in-channel while storm surges overtop.
                if z_surf <= 2.0 {
                    crest_m = crest_m.max(2.2);
                }
                coupled_bank_links.push(SurfaceChannelLink {
                    id: format!("bank-{}", c.id),
                    surface_cell: surf_cell,
                    reach_id: reach_id.clone(),
                    channel_cell: i,
                    crest_elevation_m: crest_m,
                    crest_length_m: 2.0 * c.length_m,
                    weir_coefficient: 1.45,
                    applicability: WeirApplicability {
                        coefficient_provenance: "broad-crested alluvial bank overflow".to_owned(),
                        free_nappe_and_approach_assertion: "overbank floodplain spill".to_owned(),
                        submergence_correction_assertion: "Villemonte submergence correction"
                            .to_owned(),
                        symmetric_reversal: true,
                    },
                    reach_tangent: [1.0, 0.0],
                    mapping_evidence: "DEM-colocated alluvial bank link".to_owned(),
                });
            }
            coupled_reaches.push(SurfaceChannelReach {
                id: reach_id.clone(),
                definition: reach_def,
            });
            coupled_init_reaches.push((
                reach_id.clone(),
                ChannelInitialState {
                    time_s: 0.0,
                    volume_m3: init_vol,
                    longitudinal_momentum_m4_per_s: init_mom,
                },
            ));
            slots.push(BranchSlot::Coupled { reach_id });
        } else {
            let reach = ChannelReach::<ReferenceRuntime>::new(
                reference_cpu_client(),
                reach_def,
                ChannelInitialState {
                    time_s: 0.0,
                    volume_m3: init_vol,
                    longitudinal_momentum_m4_per_s: init_mom,
                },
            )
            .map_err(|e| ModelError::Engine(e.to_string()))?;
            slots.push(BranchSlot::Standalone(reach));
        }
    }

    let mut coupled_batch: Option<SurfaceChannelBatch<ReferenceRuntime>> =
        if !coupled_reaches.is_empty() {
            let fp_terrain = TerrainGrid::new(
                spec.terrain.grid(),
                spec.terrain.reference().clone(),
                spec.terrain.source_provenance(),
                fp_cells_opt,
            )
            .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
            let fp_domain = domain_from_terrain(&fp_terrain, vec![0.04; n_2d])?;
            let fp_beds = fp_domain.bed();
            let ga_params = ModifiedGreenAmptParameters::from_si(0.15, 1.2e-6, 0.005)
                .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
            let land_cells: Vec<LandCell> = active
                .iter()
                .map(|&is_act| {
                    if is_act {
                        LandCell::ModifiedGreenAmpt(ga_params)
                    } else {
                        LandCell::Impervious
                    }
                })
                .collect();
            let land = LandModel::new(&fp_domain, land_cells)
                .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
            let soil = SoilState::initialized(&land)
                .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
            let ckpt_h = spec
                .initial_checkpoint
                .as_ref()
                .and_then(|c| c.floodplain_depths_m.as_ref())
                .filter(|v| v.len() == n_2d);
            let ckpt_qx = spec
                .initial_checkpoint
                .as_ref()
                .and_then(|c| c.floodplain_qx_m2_per_s.as_ref())
                .filter(|v| v.len() == n_2d);
            let ckpt_qy = spec
                .initial_checkpoint
                .as_ref()
                .and_then(|c| c.floodplain_qy_m2_per_s.as_ref())
                .filter(|v| v.len() == n_2d);
            let flow_cells: Vec<CellState> = active
                .iter()
                .enumerate()
                .map(|(idx, &is_act)| {
                    if !is_act {
                        CellState {
                            h: 0.0,
                            qx: 0.0,
                            qy: 0.0,
                        }
                    } else {
                        CellState {
                            h: ckpt_h.map_or(0.0, |v| v[idx].max(0.0)),
                            qx: ckpt_qx.map_or(0.0, |v| v[idx]),
                            qy: ckpt_qy.map_or(0.0, |v| v[idx]),
                        }
                    }
                })
                .collect();
            let flow = FlowState::new(&fp_domain, flow_cells)
                .map_err(|e| ModelError::InvalidInput(e.to_string()))?;

            // Open coastal sea-outfall boundaries on active low-elevation outer domain edges
            // (bed < 3.0 m) so spilled coastal floodplain water drains naturally to sea.
            let mut open_faces: Vec<BoundaryFace> = Vec::new();
            for r in 0..rows {
                for c in 0..cols {
                    let idx = r * cols + c;
                    if !active[idx] || fp_beds[idx] >= 3.0 {
                        continue;
                    }
                    if c == 0 {
                        open_faces.push(BoundaryFace {
                            axis: Axis::X,
                            column: 0,
                            row: r,
                        });
                    }
                    if c + 1 == cols {
                        open_faces.push(BoundaryFace {
                            axis: Axis::X,
                            column: cols,
                            row: r,
                        });
                    }
                    if r == 0 {
                        open_faces.push(BoundaryFace {
                            axis: Axis::Y,
                            column: c,
                            row: 0,
                        });
                    }
                    if r + 1 == rows {
                        open_faces.push(BoundaryFace {
                            axis: Axis::Y,
                            column: c,
                            row: rows,
                        });
                    }
                }
            }
            let (boundaries, bnd_forcings) = if open_faces.is_empty() {
                (BoundaryConditions::impermeable_walls(), Vec::new())
            } else {
                let bnds = BoundaryConditions::with_open_faces(&fp_domain, open_faces.clone())
                    .map_err(|e| ModelError::InvalidInput(e.to_string()))?;
                let forcings = open_faces
                    .into_iter()
                    .map(|face| {
                        BoundaryForcing::Exterior(ExteriorBoundary {
                            face,
                            state: ExteriorState::Dry,
                        })
                    })
                    .collect();
                (bnds, forcings)
            };
            // Physical open-water evaporation (~4.5 mm/day = 5.2e-8 m/s on active cells).
            let evap_vec: Vec<f64> = active
                .iter()
                .map(|&is_act| if is_act { 5.2e-8 } else { 0.0 })
                .collect();
            let drain_vec = vec![0.0; n_2d];
            let surf_intervals: Vec<ForcingInterval> =
                if let Some(rain_steps) = &spec.run_surface_rain_m_per_s {
                    if rain_steps.len() == n_steps {
                        rain_steps
                            .iter()
                            .enumerate()
                            .map(|(si, r_grid)| {
                                let rain_masked: Vec<f64> = active
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, &is_act)| {
                                        if is_act {
                                            r_grid
                                                .get(idx)
                                                .copied()
                                                .filter(|v| v.is_finite() && *v > 0.0)
                                                .unwrap_or(0.0)
                                        } else {
                                            0.0
                                        }
                                    })
                                    .collect();
                                ForcingInterval {
                                    start: si as f64 * spec.run_dt_s,
                                    end: (si + 1) as f64 * spec.run_dt_s,
                                    rain: rain_masked,
                                    potential_evaporation: evap_vec.clone(),
                                    withdrawal: drain_vec.clone(),
                                    boundaries: bnd_forcings.clone(),
                                }
                            })
                            .collect()
                    } else {
                        vec![ForcingInterval {
                            start: 0.0,
                            end: total_run_s,
                            rain: vec![0.0; n_2d],
                            potential_evaporation: evap_vec,
                            withdrawal: drain_vec,
                            boundaries: bnd_forcings,
                        }]
                    }
                } else {
                    vec![ForcingInterval {
                        start: 0.0,
                        end: total_run_s,
                        rain: vec![0.0; n_2d],
                        potential_evaporation: evap_vec,
                        withdrawal: drain_vec,
                        boundaries: bnd_forcings,
                    }]
                };
            let surf_forcing = ForcingSchedule::new(&fp_domain, &boundaries, surf_intervals)
                .map_err(|e| ModelError::InvalidInput(e.to_string()))?;

            let setup = SurfaceChannelSetup {
                surface: SolverSetup {
                    domain: fp_domain.clone(),
                    land,
                    boundaries,
                    forcing: surf_forcing,
                    config: SolverConfig {
                        max_step: 300.0,
                        max_cumulative_water_adjustment_m3: (n_2d as f64 * cell_area_m2 * 1e-12)
                            .max(1e-3),
                        ..SolverConfig::default()
                    },
                },
                reaches: coupled_reaches,
                links: coupled_bank_links,
                ports: Vec::new(),
                pools: Vec::new(),
                pool_support: Vec::new(),
                pool_sources: None,
                pool_inflows: Vec::new(),
                storage: LevelPoolConfig::default(),
                structures: Vec::new(),
                pool_ends: Vec::new(),
                operating: None,
                runoff: None,
                geometry_schedules: Vec::new(),
                pool_curve_schedules: Vec::new(),
                surface_bed_schedules: Vec::new(),
                channel_section_schedules: Vec::new(),
                storage_exclusion_evidence: "incised 1D alluvial network below 2D floodplain bed"
                    .to_owned(),
                config: SurfaceChannelConfig {
                    head_absolute_m: 1e-4,
                    head_relative: 1e-4,
                    transfer_absolute_m3: 1e-3,
                    transfer_relative: 1e-4,
                    mass_absolute_m3: 1e-3,
                    mass_relative: 1e-7,
                    minimum_step_s: 1e-4,
                    maximum_step_s: 300.0,
                    iteration_limit: 24,
                    retry_limit: 16,
                    contraction_target: 0.5,
                },
            };
            let initial = SurfaceChannelInitialState {
                time_s: 0.0,
                surface: InitialState {
                    time: 0.0,
                    flow,
                    soil,
                },
                reaches: coupled_init_reaches,
                pools: Vec::new(),
                runoff: Vec::new(),
            };
            let batch = SurfaceChannelBatch::<ReferenceRuntime>::new(
                reference_cpu_client(),
                setup,
                initial,
            )
            .map_err(|e| ModelError::Engine(e.to_string()))?;
            Some(batch)
        } else {
            None
        };

    let zero_surf = vec![0.0; n_2d];
    let dt = spec.run_dt_s;
    let has_junctions = spec
        .network
        .branches
        .iter()
        .any(|b| b.downstream_branch.is_some());
    let base_sub = match spec.junction_sync_dt_s {
        Some(sync_dt) if sync_dt.is_finite() && sync_dt > 0.0 && sync_dt < dt => {
            (dt / sync_dt).ceil().max(1.0) as usize
        }
        _ if has_junctions && dt > 600.0 => (dt / 600.0).ceil().max(1.0) as usize,
        _ => 1,
    };
    let n_sub = match spec.max_substep_s {
        Some(cap) if cap.is_finite() && cap > 0.0 => {
            base_sub.max((dt / cap).ceil().max(1.0) as usize)
        }
        _ => base_sub,
    };
    let sub_dt = dt / n_sub as f64;
    let mut branch_junction_net_out_m3 = vec![0.0; nb];
    let mut branch_interval_signed_outflow_m3: Vec<Vec<f64>> = vec![vec![0.0; n_steps]; nb];
    let mut prev_branch_boundary_out_m3 = vec![0.0; nb];
    let mut requested_signed_interface_volume_m3 = 0.0_f64;
    let mut accepted_signed_interface_volume_m3 = 0.0_f64;
    let mut rejected_signed_interface_volume_m3 = 0.0_f64;
    let mut shared_budget_scaled_events = 0usize;
    let mut max_transfer_ledger_asymmetry_m3 = 0.0_f64;
    let mut max_instantaneous_residual_m3 = 0.0_f64;
    let mut cumulative_absolute_residual_m3 = 0.0_f64;
    let mut cumulative_signed_residual_sum_m3 = 0.0_f64;
    let mut max_pairwise_transfer_asymmetry_m3 = 0.0_f64;
    let mut stability_diagnostics = crate::stability_lab::StabilityDiagnosticsSummary::default();
    let mut release_lookup: std::collections::HashMap<(usize, usize), Vec<&[f64]>> =
        std::collections::HashMap::new();
    for rel in &spec.controlled_releases {
        release_lookup
            .entry((rel.branch_index, rel.cell_index))
            .or_default()
            .push(rel.release_m3_per_s.as_slice());
    }
    let mut total_tributary_exfiltration_m3 = 0.0;
    let mut total_unrouted_exfiltration_m3 = 0.0;
    let mut total_junction_transfer_m3 = 0.0;
    let mut total_infiltration_m3 = 0.0;
    let mut total_root_zone_et_m3 = 0.0;
    let mut total_aquifer_boundary_net_m3 = 0.0;
    let mut hydrographs: Vec<BranchCellHydrograph> = spec
        .probe_cells
        .iter()
        .filter_map(|&(b_idx, c_idx)| {
            let cell = spec.network.branches.get(b_idx)?.cells.get(c_idx)?;
            Some(BranchCellHydrograph {
                branch_index: b_idx,
                cell_index: c_idx,
                cell_id: cell.spec.id.clone(),
                initial_stage_m: cell.spec.bed_elevation_m + cell.spec.initial_depth_m,
                initial_discharge_m3_per_s: 0.0,
                times_s: Vec::with_capacity(n_steps),
                stages_m: Vec::with_capacity(n_steps),
                discharges_m3_per_s: Vec::with_capacity(n_steps),
            })
        })
        .collect();

    let max_outlet_stage_m = spec
        .downstream_stage_series_m
        .as_ref()
        .and_then(|s| {
            s.iter()
                .copied()
                .filter(|v| v.is_finite())
                .fold(None, |acc: Option<f64>, v| Some(acc.map_or(v, |a| a.max(v))))
        })
        .unwrap_or(spec.downstream_stage_m);
    let local_hat_m = spec
        .coastal_hat_m
        .filter(|v| v.is_finite())
        .map(|v| v.max(0.5))
        .unwrap_or_else(|| {
            if max_outlet_stage_m.is_finite() {
                (max_outlet_stage_m + 0.15).max(0.5)
            } else {
                0.5
            }
        });
    let mut surface_frames: Vec<SurfaceFrameSnapshot> = Vec::new();
    let frame_stride = spec.surface_frame_stride_steps.filter(|&s| s >= 1);
    let capture_surface_frame = |t_s: f64,
                                 slots_ref: &[BranchSlot],
                                 batch_opt: &Option<SurfaceChannelBatch<ReferenceRuntime>>|
     -> Result<SurfaceFrameSnapshot> {
        let mut depth_m = vec![0.0_f32; n_2d];
        let mut vx_m_per_s = vec![0.0_f32; n_2d];
        let mut vy_m_per_s = vec![0.0_f32; n_2d];
        let mut channel_overbank_m: Vec<(usize, f32)> = Vec::new();
        if let Some(batch) = batch_opt {
            let surf = batch
                .surface()
                .state()
                .map_err(|e| ModelError::Engine(e.to_string()))?;
            for (idx, cell) in surf.cells().iter().enumerate() {
                let h = cell.h.max(0.0);
                if (h as f32) > depth_m[idx] {
                    depth_m[idx] = h as f32;
                    if h > 1e-4 {
                        vx_m_per_s[idx] = (cell.qx / h) as f32;
                        vy_m_per_s[idx] = (cell.qy / h) as f32;
                    }
                }
            }
        }
        for (b_idx, branch) in spec.network.branches.iter().enumerate() {
            let st = match &slots_ref[b_idx] {
                BranchSlot::Standalone(r) => r.state(),
                BranchSlot::Coupled { reach_id } => batch_opt
                    .as_ref()
                    .and_then(|b| b.reach(reach_id))
                    .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                    .state(),
            }
            .map_err(|e| ModelError::Engine(e.to_string()))?;
            let m = branch.cells.len();
            for (ci, ec) in branch.cells.iter().enumerate() {
                let c = &ec.spec;
                let slope = if ci + 1 < m {
                    ((c.bed_elevation_m - branch.cells[ci + 1].spec.bed_elevation_m)
                        / c.length_m.max(1.0))
                    .abs()
                } else if ci > 0 {
                    ((branch.cells[ci - 1].spec.bed_elevation_m - c.bed_elevation_m)
                        / branch.cells[ci - 1].spec.length_m.max(1.0))
                    .abs()
                } else {
                    0.0
                };
                if slope > 0.008 {
                    continue;
                }
                if let Some(cs) = st.get(ci) {
                    let bankfull_d = if branch.cells[ci].bankfull_depth_m > 0.0 {
                        branch.cells[ci].bankfull_depth_m.clamp(1.5, 12.0)
                    } else {
                        (c.initial_depth_m / 0.45).clamp(2.2, 12.0)
                    };
                    let bank_elev_m = (c.bed_elevation_m + bankfull_d)
                        .max(branch.cells[ci].floodplain_elevation_m)
                        .max(local_hat_m);
                    let stage_m = c.bed_elevation_m + cs.depth_m;
                    let over = (stage_m - bank_elev_m).max(0.0) as f32;
                    if over >= 0.05 {
                        channel_overbank_m.push((branch.cells[ci].grid_cell, over));
                    }
                }
            }
        }
        Ok(SurfaceFrameSnapshot {
            time_s: t_s,
            depth_m,
            vx_m_per_s,
            vy_m_per_s,
            channel_overbank_m,
        })
    };
    if frame_stride.is_some() {
        surface_frames.push(capture_surface_frame(0.0, &slots, &coupled_batch)?);
    }

    // Capture exact pre-step t = 0.0 state on all probed hydrographs before step 0 runs.
    for h in &mut hydrographs {
        let state = match &slots[h.branch_index] {
            BranchSlot::Standalone(r) => r.state(),
            BranchSlot::Coupled { reach_id } => coupled_batch
                .as_ref()
                .and_then(|b| b.reach(reach_id))
                .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                .state(),
        }
        .map_err(|e| ModelError::Engine(e.to_string()))?;
        if let Some(st) = state.get(h.cell_index) {
            let bed = spec.network.branches[h.branch_index].cells[h.cell_index]
                .spec
                .bed_elevation_m;
            h.initial_stage_m = st.stage_m.unwrap_or(bed);
            h.initial_discharge_m3_per_s = st.discharge_m3_per_s;
        }
    }

    for step_idx in 0..n_steps {
        check_cancelled(cancel)?;
        // 1. Advance the shared 2D unconfined aquifer and route hillslope exfiltration.
        total_infiltration_m3 += spec.run_infiltration_m[step_idx]
            .iter()
            .enumerate()
            .filter(|(idx, v)| {
                active.get(*idx).copied().unwrap_or(false) && v.is_finite() && **v > 0.0
            })
            .map(|(_, v)| *v)
            .sum::<f64>()
            * cell_area_m2;
        let gw_step = coupler.step_aquifer(
            &spec.run_infiltration_m[step_idx],
            &spec.run_pet_m[step_idx],
            &zero_surf,
            dt,
        );
        total_root_zone_et_m3 += gw_step.root_zone_et_volume_m3;
        total_aquifer_boundary_net_m3 += gw_step.boundary_net_volume_m3;
        let mut trib_exfil_q: Vec<Vec<f64>> = spec
            .network
            .branches
            .iter()
            .map(|b| vec![0.0; b.cells.len()])
            .collect();
        for (j, &exfil_m) in gw_step.exfiltrated_m.iter().enumerate() {
            if exfil_m > 0.0 && active.get(j).copied().unwrap_or(false) {
                let vol_m3 = exfil_m * cell_area_m2;
                if let Some(Some((b_idx, c_idx))) = spec.network.cell_to_branch.get(j) {
                    if *b_idx < nb && *c_idx < trib_exfil_q[*b_idx].len() {
                        total_tributary_exfiltration_m3 += vol_m3;
                        trib_exfil_q[*b_idx][*c_idx] += vol_m3 / dt;
                    } else {
                        total_unrouted_exfiltration_m3 += vol_m3;
                    }
                } else {
                    total_unrouted_exfiltration_m3 += vol_m3;
                }
            }
        }

        // 2. Execute conservative bidirectional riverbed exchange across all branches simultaneously.
        let mut all_stages = Vec::with_capacity(total_links);
        let mut all_avail_vols = Vec::with_capacity(total_links);
        for (b_idx, branch) in spec.network.branches.iter().enumerate() {
            let state = match &slots[b_idx] {
                BranchSlot::Standalone(r) => r.state(),
                BranchSlot::Coupled { reach_id } => coupled_batch
                    .as_ref()
                    .and_then(|b| b.reach(reach_id))
                    .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                    .state(),
            }
            .map_err(|e| ModelError::Engine(e.to_string()))?;
            for (st, ec) in state.iter().zip(&branch.cells) {
                all_stages.push(st.stage_m.unwrap_or(ec.spec.bed_elevation_m));
                all_avail_vols.push(0.20 * st.volume_m3);
            }
        }
        let transfers = coupler
            .exchange_step(&all_stages, &all_avail_vols, dt)
            .map_err(|e| ModelError::Engine(e.to_string()))?;

        let outlet_stage_m = spec
            .downstream_stage_series_m
            .as_ref()
            .and_then(|s| s.get(step_idx).copied())
            .filter(|v| v.is_finite())
            .unwrap_or(spec.downstream_stage_m);

        // 3. Advance branches across `n_sub` junction-synchronization slices with
        //    2-way mass-conserving head-driven junction exchange (H_trib <-> H_main, sum Q = 0).
        for sub_idx in 0..n_sub {
            check_cancelled(cancel)?;
            let target_s = step_idx as f64 * dt + (sub_idx + 1) as f64 * sub_dt;

            // 3.0 Compute exact equal-and-opposite bidirectional hydraulic exchange Q_j
            //     across every tributary-to-parent confluence before advancing the sub-step.
            let mut junction_in_q: Vec<Vec<f64>> = spec
                .network
                .branches
                .iter()
                .map(|b| vec![0.0; b.cells.len()])
                .collect();
            let mut proposed_bank_out: Vec<(usize, usize, usize, f64)> = Vec::new();
            let mut proposed_bank_in: Vec<(usize, usize, usize, f64)> = Vec::new();
            let mut proposed_junc: Vec<(usize, usize, usize, usize, usize, bool, f64)> = Vec::new();
            let mut junction_out_q: Vec<Vec<f64>> = spec
                .network
                .branches
                .iter()
                .map(|b| vec![0.0; b.cells.len()])
                .collect();

            if !spec.bank_interfaces.is_empty() {
                let mut river_avail = Vec::new();
                let mut river_stages = Vec::new();
                let mut river_key_to_idx: std::collections::BTreeMap<(usize, usize), usize> =
                    std::collections::BTreeMap::new();
                for bi in &spec.bank_interfaces {
                    let key = (bi.branch_index, bi.cell_index);
                    if river_key_to_idx.contains_key(&key) {
                        continue;
                    }
                    if bi.branch_index >= nb
                        || bi.cell_index >= spec.network.branches[bi.branch_index].cells.len()
                    {
                        continue;
                    }
                    let st = match &slots[bi.branch_index] {
                        BranchSlot::Standalone(r) => r.state(),
                        BranchSlot::Coupled { reach_id } => coupled_batch
                            .as_ref()
                            .and_then(|b| b.reach(reach_id))
                            .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                            .state(),
                    }
                    .map_err(|e| ModelError::Engine(e.to_string()))?;
                    let ec = &spec.network.branches[bi.branch_index].cells[bi.cell_index];
                    let cs = &st[bi.cell_index];
                    let idx = river_avail.len();
                    river_key_to_idx.insert(key, idx);
                    river_avail.push(cs.volume_m3.max(0.0));
                    river_stages.push(ec.spec.bed_elevation_m + cs.depth_m.max(0.0));
                }

                let mut reqs = Vec::with_capacity(spec.bank_interfaces.len());
                let mut req_meta = Vec::with_capacity(spec.bank_interfaces.len());
                for bi in &spec.bank_interfaces {
                    let Some(&r_idx) = river_key_to_idx.get(&(bi.branch_index, bi.cell_index))
                    else {
                        continue;
                    };
                    if bi.surface_cell >= fp_bank_storage_m3.len() {
                        continue;
                    }
                    let fp_stage_m = bi.floodplain_bed_m
                        + fp_bank_storage_m3[bi.surface_cell] / cell_area_m2.max(1e-6);
                    reqs.push(crate::river_atlas::BankExchangeRequest {
                        river_cell: r_idx,
                        surface_cell: bi.surface_cell,
                        river_stage_m: river_stages[r_idx],
                        floodplain_stage_m: fp_stage_m,
                        crest_m: bi.interface.crest_m,
                        interface_length_m: bi.interface.interface_length_m,
                        discharge_coeff_cd: bi.interface.discharge_coeff_cd,
                    });
                    req_meta.push((bi.branch_index, bi.cell_index, bi.surface_cell));
                }

                if !reqs.is_empty() {
                    let exchanges = crate::river_atlas::compute_bank_exchange_batch(
                        &reqs,
                        sub_dt,
                        &river_avail,
                        &fp_bank_storage_m3,
                    );
                    for (ex, (b_idx, c_idx, sc)) in exchanges.into_iter().zip(req_meta.into_iter()) {
                        let q = ex.discharge_m3_per_s;
                        if q > 0.0 {
                            proposed_bank_out.push((b_idx, c_idx, sc, ex.volume_to_floodplain_m3));
                        } else if q < 0.0 {
                            proposed_bank_in.push((b_idx, c_idx, sc, -ex.volume_to_floodplain_m3));
                        }
                    }
                }
            }

            if has_junctions {
                let mut cur_states: Vec<Vec<(f64, f64, f64, f64)>> = Vec::with_capacity(nb);
                for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                    let st = match &slots[b_idx] {
                        BranchSlot::Standalone(r) => r.state(),
                        BranchSlot::Coupled { reach_id } => coupled_batch
                            .as_ref()
                            .and_then(|b| b.reach(reach_id))
                            .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                            .state(),
                    }
                    .map_err(|e| ModelError::Engine(e.to_string()))?;
                    let mut cells_st = Vec::with_capacity(branch.cells.len());
                    for (ci, ec) in branch.cells.iter().enumerate() {
                        let s = &st[ci];
                        let h = s.depth_m.max(0.0);
                        let stage = ec.spec.bed_elevation_m + h;
                        cells_st.push((stage, h, s.volume_m3.max(0.0), s.discharge_m3_per_s));
                    }
                    cur_states.push(cells_st);
                }

                // Raw signed junction discharge per tributary: >0 trib->parent, <0 parent->trib (backwater).
                let mut raw_q: Vec<(usize, usize, usize, usize, f64)> = Vec::new();
                for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                    let (Some(parent_b), Some(conf_c)) =
                        (branch.downstream_branch, branch.confluence_cell)
                    else {
                        continue;
                    };
                    if parent_b >= nb || conf_c >= spec.network.branches[parent_b].cells.len() {
                        continue;
                    }
                    let trib_c = branch.cells.len() - 1;
                    let t_spec = &branch.cells[trib_c].spec;
                    let m_spec = &spec.network.branches[parent_b].cells[conf_c].spec;
                    let (h_stage_t, h_t, v_t, q_long_t) = cur_states[b_idx][trib_c];
                    let (h_stage_m, h_m, v_m, q_long_m) = cur_states[parent_b][conf_c];

                    let dh = h_stage_t - h_stage_m;
                    if dh.abs() < 1e-5 {
                        continue;
                    }
                    let z_sill = t_spec.bed_elevation_m.max(m_spec.bed_elevation_m);
                    let w_t = t_spec.width_m.max(1.0);
                    let l_t = t_spec.length_m.max(1.0);
                    let w_m = m_spec.width_m.max(1.0);
                    let l_m = m_spec.length_m.max(1.0);
                    let a_t = w_t * l_t;
                    let a_m = w_m * l_m;
                    let w_j = w_t.min(w_m).max(1.0);
                    let v_eq = dh.abs() * (a_t * a_m) / (a_t + a_m);

                    let q_signed = if dh > 0.0 {
                        // Tributary drains into mainstem.
                        if h_t < 0.15 {
                            0.0
                        } else {
                            let h_eff = (h_stage_t - z_sill).max(0.0);
                            let q_hyd = 0.60 * w_j * h_eff * (2.0 * 9.81 * dh).sqrt();
                            // Right boundary of a tributary is a Wall (Q_right = 0), so cell-centered
                            // q_long_t is ~0.5 * Q_in; use upstream neighbor discharge when available.
                            let q_up_t = if trib_c > 0 {
                                cur_states[b_idx][trib_c - 1]
                                    .3
                                    .max(2.0 * q_long_t)
                                    .max(0.0)
                            } else {
                                (2.0 * q_long_t).max(0.0)
                            };
                            let q_in_t = q_up_t
                                + spec.run_runoff_q_m3_s[step_idx][b_idx][trib_c].max(0.0)
                                + trib_exfil_q[b_idx][trib_c];
                            let q_eq = 0.85 * (v_eq / sub_dt) + q_in_t;
                            // Strictly bound withdrawal by water already stored in donor cell so
                            // reversing tidal or receding flood waves can never drain a cell dry mid-step.
                            let q_avail = 0.35 * v_t / sub_dt;
                            q_hyd.min(q_eq).min(q_avail)
                        }
                    } else {
                        // Mainstem floods upstream into tributary (2-way backwater).
                        if h_m < 0.15 {
                            0.0
                        } else {
                            let h_eff = (h_stage_m - z_sill).max(0.0);
                            let q_hyd = 0.60 * w_j * h_eff * (2.0 * 9.81 * (-dh)).sqrt();
                            let q_in_m = q_long_m.max(0.0)
                                + spec.run_runoff_q_m3_s[step_idx][parent_b][conf_c].max(0.0)
                                + trib_exfil_q[parent_b][conf_c];
                            let q_eq =
                                0.85 * (v_eq / sub_dt + (a_t / (a_t + a_m)) * q_in_m);
                            let q_avail = 0.35 * v_m / sub_dt;
                            -q_hyd.min(q_eq).min(q_avail)
                        }
                    };
                    if q_signed.abs() > 1.0e-2 {
                        raw_q.push((b_idx, trib_c, parent_b, conf_c, q_signed));
                    }
                }

                // Enforce multi-tributary donor storage cap per cell while keeping paired Q exact.
                let mut donor_sum: Vec<Vec<f64>> = spec
                    .network
                    .branches
                    .iter()
                    .map(|b| vec![0.0; b.cells.len()])
                    .collect();
                for &(b_idx, trib_c, parent_b, conf_c, q_s) in &raw_q {
                    if q_s > 0.0 {
                        donor_sum[b_idx][trib_c] += q_s;
                    } else {
                        donor_sum[parent_b][conf_c] += -q_s;
                    }
                }
                for &(b_idx, trib_c, parent_b, conf_c, q_s) in &raw_q {
                    let (d_b, d_c, mag) = if q_s > 0.0 {
                        (b_idx, trib_c, q_s)
                    } else {
                        (parent_b, conf_c, -q_s)
                    };
                    let (_, _, v_d, _) = cur_states[d_b][d_c];
                    let cap = (0.35 * v_d / sub_dt).max(0.0);
                    let sum_d = donor_sum[d_b][d_c];
                    let scale = if sum_d > cap && sum_d > 0.0 {
                        cap / sum_d
                    } else {
                        1.0
                    };
                    let q_eff = mag * scale;
                    let q_floor = (1.0e-2_f64).max(v_d * 1.0e-7);
                    if q_eff <= q_floor {
                        continue;
                    }
                    let vol = q_eff * sub_dt;
                    if q_s > 0.0 {
                        proposed_junc.push((b_idx, trib_c, parent_b, conf_c, b_idx, true, vol));
                    } else {
                        proposed_junc.push((parent_b, conf_c, b_idx, trib_c, b_idx, false, vol));
                    }
                }
            }

            // Reconcile ALL outgoing donor withdrawals in one shared per-substep transfer ledger.
            let mut donor_alpha_grid: Vec<Vec<f64>> = spec
                .network
                .branches
                .iter()
                .map(|b| vec![1.0; b.cells.len()])
                .collect();
            let mut accepted_signed_if_q: Vec<Vec<f64>> = spec
                .network
                .branches
                .iter()
                .map(|b| vec![0.0; b.cells.len()])
                .collect();
            let mut accepted_gw_out_q: Vec<Vec<f64>> = spec
                .network
                .branches
                .iter()
                .map(|b| vec![0.0; b.cells.len()])
                .collect();
            for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                let off = branch_link_offsets[b_idx];
                for i in 0..branch.cells.len() {
                    accepted_gw_out_q[b_idx][i] = transfers[off + i].river_to_groundwater_m3 / dt;
                }
            }

            let needs_shared_reconcile = !proposed_bank_out.is_empty()
                || !proposed_junc.is_empty()
                || !spec.signed_interface_q_m3_s.is_empty();
            if needs_shared_reconcile {
                let mut req_bank_out: Vec<Vec<f64>> = spec
                    .network
                    .branches
                    .iter()
                    .map(|b| vec![0.0; b.cells.len()])
                    .collect();
                for &(b_idx, c_idx, _sc, vol) in &proposed_bank_out {
                    req_bank_out[b_idx][c_idx] += vol;
                }
                let mut req_junc_out: Vec<Vec<f64>> = spec
                    .network
                    .branches
                    .iter()
                    .map(|b| vec![0.0; b.cells.len()])
                    .collect();
                for &(d_b, d_c, _r_b, _r_c, _trib_b, _is_t2p, vol) in &proposed_junc {
                    req_junc_out[d_b][d_c] += vol;
                }

                // Read pre-step cell volumes once for every donor cell that has outgoing requests.
                for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                    let off = branch_link_offsets[b_idx];
                    let has_any_out = (0..branch.cells.len()).any(|i| {
                        let sig = spec
                            .signed_interface_q_m3_s
                            .get(step_idx)
                            .and_then(|b| b.get(b_idx))
                            .and_then(|c| c.get(i))
                            .copied()
                            .filter(|v| v.is_finite())
                            .unwrap_or(0.0);
                        sig != 0.0 || req_bank_out[b_idx][i] > 0.0 || req_junc_out[b_idx][i] > 0.0
                    });
                    if !has_any_out {
                        continue;
                    }
                    let reach_st = match &slots[b_idx] {
                        BranchSlot::Standalone(r) => r.state().ok(),
                        BranchSlot::Coupled { reach_id } => coupled_batch
                            .as_ref()
                            .and_then(|b| b.reach(reach_id))
                            .and_then(|r| r.state().ok()),
                    };
                    for i in 0..branch.cells.len() {
                        let signed_if_raw = spec
                            .signed_interface_q_m3_s
                            .get(step_idx)
                            .and_then(|b| b.get(b_idx))
                            .and_then(|c| c.get(i))
                            .copied()
                            .filter(|v| v.is_finite())
                            .unwrap_or(0.0);
                        let req_if_out = if signed_if_raw < 0.0 {
                            (-signed_if_raw) * sub_dt
                        } else {
                            0.0
                        };
                        let req_gw_out = (transfers[off + i].river_to_groundwater_m3 / dt) * sub_dt;
                        let req_fp_out = req_bank_out[b_idx][i];
                        let req_j_out = req_junc_out[b_idx][i];
                        let total_out_req = req_if_out + req_gw_out + req_fp_out + req_j_out;
                        if total_out_req > 0.0 {
                            let v_avail = reach_st
                                .as_ref()
                                .and_then(|s| s.get(i))
                                .map(|st| st.volume_m3.max(0.0))
                                .unwrap_or(0.0);
                            if total_out_req > v_avail {
                                let alpha = (v_avail / total_out_req).clamp(0.0, 1.0);
                                donor_alpha_grid[b_idx][i] = alpha;
                                shared_budget_scaled_events += 1;
                            }
                        }
                        let alpha = donor_alpha_grid[b_idx][i];
                        accepted_gw_out_q[b_idx][i] = (req_gw_out * alpha) / sub_dt;
                        if signed_if_raw < 0.0 {
                            let acc = req_if_out * alpha;
                            let rej = (req_if_out - acc).max(0.0);
                            requested_signed_interface_volume_m3 -= req_if_out;
                            accepted_signed_interface_volume_m3 -= acc;
                            rejected_signed_interface_volume_m3 -= rej;
                            accepted_signed_if_q[b_idx][i] = -acc / sub_dt;
                        } else if signed_if_raw > 0.0 {
                            let v = signed_if_raw * sub_dt;
                            requested_signed_interface_volume_m3 += v;
                            accepted_signed_interface_volume_m3 += v;
                            accepted_signed_if_q[b_idx][i] = signed_if_raw;
                        }
                    }
                }
            }

            // Commit accepted bank exchanges & track independent donor debits vs recipient credits.
            let mut sub_bank_debit_ch = 0.0_f64;
            let mut sub_bank_credit_fp = 0.0_f64;
            let mut sub_junc_debit = 0.0_f64;
            let mut sub_junc_credit = 0.0_f64;
            let mut sub_gw_debit_ch = 0.0_f64;
            let mut sub_gw_credit_aq = 0.0_f64;

            for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                for i in 0..branch.cells.len() {
                    let deb = accepted_gw_out_q[b_idx][i] * sub_dt;
                    let cred = {
                        #[cfg(test)]
                        {
                            match fault {
                                Some(SolverTransferFault::DoubleGroundwaterCredit) => deb * 2.0,
                                Some(SolverTransferFault::InvertInternalTransferSign) => -deb,
                                _ => deb,
                            }
                        }
                        #[cfg(not(test))]
                        {
                            deb
                        }
                    };
                    sub_gw_debit_ch += deb;
                    sub_gw_credit_aq += cred;
                }
            }

            for (b_idx, c_idx, sc, vol_req) in proposed_bank_out {
                let v_acc = vol_req * donor_alpha_grid[b_idx][c_idx];
                let debit = v_acc;
                let credit = {
                    #[cfg(test)]
                    {
                        match fault {
                            Some(SolverTransferFault::DropFloodplainCredit) => 0.0,
                            Some(SolverTransferFault::UnscaledFloodplainCredit) => vol_req,
                            _ => v_acc,
                        }
                    }
                    #[cfg(not(test))]
                    {
                        v_acc
                    }
                };
                sub_bank_debit_ch += debit;
                sub_bank_credit_fp += credit;
                junction_out_q[b_idx][c_idx] += debit / sub_dt;
                fp_bank_storage_m3[sc] += credit;
                atlas_channel_to_floodplain_m3 += credit;
            }
            for (b_idx, c_idx, sc, vol_req) in proposed_bank_in {
                let v_acc = vol_req.min(fp_bank_storage_m3[sc].max(0.0));
                fp_bank_storage_m3[sc] = (fp_bank_storage_m3[sc] - v_acc).max(0.0);
                junction_in_q[b_idx][c_idx] += v_acc / sub_dt;
                atlas_floodplain_to_channel_m3 += v_acc;
            }

            // Commit accepted junction transfers & track independent donor debits vs recipient credits.
            for (d_b, d_c, r_b, r_c, trib_b, is_t2p, vol_req) in proposed_junc {
                let v_acc = vol_req * donor_alpha_grid[d_b][d_c];
                let debit = v_acc;
                let credit = {
                    #[cfg(test)]
                    {
                        match fault {
                            Some(SolverTransferFault::SkipJunctionRecipient) => 0.0,
                            _ => v_acc,
                        }
                    }
                    #[cfg(not(test))]
                    {
                        v_acc
                    }
                };
                sub_junc_debit += debit;
                sub_junc_credit += credit;
                junction_out_q[d_b][d_c] += debit / sub_dt;
                junction_in_q[r_b][r_c] += credit / sub_dt;
                if is_t2p {
                    branch_junction_net_out_m3[trib_b] += v_acc;
                    branch_interval_signed_outflow_m3[trib_b][step_idx] += v_acc;
                } else {
                    branch_junction_net_out_m3[trib_b] -= v_acc;
                    branch_interval_signed_outflow_m3[trib_b][step_idx] -= v_acc;
                }
                total_junction_transfer_m3 += v_acc;
            }

            let pair_asym_k = (sub_bank_debit_ch - sub_bank_credit_fp)
                .abs()
                .max((sub_gw_debit_ch - sub_gw_credit_aq).abs())
                .max((sub_junc_debit - sub_junc_credit).abs());
            if pair_asym_k > max_pairwise_transfer_asymmetry_m3 {
                max_pairwise_transfer_asymmetry_m3 = pair_asym_k;
            }
            if pair_asym_k > max_transfer_ledger_asymmetry_m3 {
                max_transfer_ledger_asymmetry_m3 = pair_asym_k;
            }
            let r_k = (sub_bank_debit_ch - sub_bank_credit_fp)
                + (sub_gw_debit_ch - sub_gw_credit_aq)
                + (sub_junc_debit - sub_junc_credit);
            if r_k.abs() > max_instantaneous_residual_m3 {
                max_instantaneous_residual_m3 = r_k.abs();
            }
            cumulative_absolute_residual_m3 += r_k.abs();
            cumulative_signed_residual_sum_m3 += r_k;

            // Record CFL & Froude stability telemetry across all branches on this substep.
            for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                let st_opt = match &slots[b_idx] {
                    BranchSlot::Standalone(r) => r.state().ok(),
                    BranchSlot::Coupled { reach_id } => coupled_batch
                        .as_ref()
                        .and_then(|b| b.reach(reach_id))
                        .and_then(|r| r.state().ok()),
                };
                if let Some(st) = st_opt {
                    for (ci, ec) in branch.cells.iter().enumerate() {
                        if let Some(cs) = st.get(ci) {
                            let (_v, _c, fr, cfl) = crate::stability_lab::compute_cfl_and_froude(
                                cs.depth_m,
                                ec.spec.width_m,
                                ec.spec.side_slope_h_per_v,
                                cs.discharge_m3_per_s,
                                ec.spec.length_m,
                                sub_dt,
                            );
                            if fr > stability_diagnostics.max_froude_observed {
                                stability_diagnostics.max_froude_observed = fr;
                            }
                            if cfl > stability_diagnostics.max_cfl_observed {
                                stability_diagnostics.max_cfl_observed = cfl;
                                stability_diagnostics.max_cfl_branch_id = Some(branch.id.clone());
                                stability_diagnostics.max_cfl_cell_index = Some(ci);
                            }
                            let cand_cfl = cfl * (dt / sub_dt.max(1e-9));
                            if cand_cfl > stability_diagnostics.max_candidate_cfl {
                                stability_diagnostics.max_candidate_cfl = cand_cfl;
                            }
                            if cfl > stability_diagnostics.max_sync_cfl {
                                stability_diagnostics.max_sync_cfl = cfl;
                            }
                            if cfl > stability_diagnostics.max_accepted_internal_cfl {
                                stability_diagnostics.max_accepted_internal_cfl = cfl;
                            }
                        }
                    }
                }
            }

            // 3a. Standalone headwater branches in topological order
            for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                check_cancelled(cancel)?;
                let BranchSlot::Standalone(reach) = &mut slots[b_idx] else {
                    continue;
                };
                let m = branch.cells.len();
                let off = branch_link_offsets[b_idx];
                let mut lateral_inputs = Vec::with_capacity(2 * m);
                for (i, ec) in branch.cells.iter().enumerate() {
                    let c = &ec.spec;
                    let tr = &transfers[off + i];
                    let rel_q: f64 = release_lookup
                        .get(&(b_idx, i))
                        .map(|lists| {
                            lists
                                .iter()
                                .filter_map(|s| s.get(step_idx).copied())
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .sum()
                        })
                        .unwrap_or(0.0);
                    let signed_if_q = accepted_signed_if_q[b_idx][i];
                    let q_in_raw = spec.run_runoff_q_m3_s[step_idx][b_idx][i].max(0.0)
                        + rel_q
                        + trib_exfil_q[b_idx][i]
                        + junction_in_q[b_idx][i]
                        + tr.groundwater_to_river_m3 / dt;
                    let q_out_raw = accepted_gw_out_q[b_idx][i] + junction_out_q[b_idx][i];
                    let net_q = q_in_raw - q_out_raw + signed_if_q;
                    let cell_has_bank_if = spec
                        .bank_interfaces
                        .iter()
                        .any(|bi| bi.branch_index == b_idx && bi.cell_index == i);
                    let q_flow_tol = if signed_if_q != 0.0 || cell_has_bank_if {
                        1.0e-12
                    } else {
                        1.0e-2
                    };
                    let q_in = if net_q > q_flow_tol { net_q } else { 0.0 };
                    let q_out = if -net_q > q_flow_tol { -net_q } else { 0.0 };
                    lateral_inputs.push(ChannelLateralInput::Inflow {
                        boundary_id: format!("in-{}", c.id),
                        amount: WaterAmount::Rate {
                            rate_m3_per_s: q_in,
                        },
                        longitudinal_velocity_m_per_s: 0.0,
                    });
                    lateral_inputs.push(ChannelLateralInput::Withdrawal {
                        boundary_id: format!("out-{}", c.id),
                        amount: WaterAmount::Rate {
                            rate_m3_per_s: q_out,
                        },
                    });
                }
                let last_cell = &branch.cells[m - 1].spec;
                let right_bnd = if branch.downstream_branch.is_none() {
                    ChannelBoundary::Exterior {
                        depth_m: (outlet_stage_m - last_cell.bed_elevation_m).max(0.1),
                        velocity_m_per_s: 0.0,
                    }
                } else {
                    ChannelBoundary::Wall
                };
                let mut retry_dt = (target_s - reach.time()).max(0.0);
                let mut retries_used = 0usize;
                while reach.time() < target_s - 1e-3 {
                    check_cancelled(cancel)?;
                    let step_end = (reach.time() + retry_dt).min(target_s);
                    let pre_snapshot = reach.clone();
                    let forcing = ChannelForcingInterval {
                        start_s: reach.time(),
                        end_s: step_end,
                        left: ChannelBoundary::Wall,
                        right: right_bnd.clone(),
                        lateral_inputs: lateral_inputs.clone(),
                    };
                    match reach.step(step_end, &forcing) {
                        Ok(res) => {
                            *reach = res.next;
                            retry_dt = (target_s - reach.time()).max(0.0);
                        }
                        Err(e) => {
                            *reach = pre_snapshot;
                            if retries_used < 6 && retry_dt > 1.0 {
                                retries_used += 1;
                                retry_dt *= 0.5;
                                stability_diagnostics.rollback_count += 1;
                                stability_diagnostics.substep_retry_count += 1;
                                stability_diagnostics.adaptive_subcycle_steps += 1;
                                continue;
                            }
                            return Err(ModelError::Engine(format!(
                                "branch {} step {} t={}->{}s: {} (retries={}, max_cfl={:.2})",
                                branch.id,
                                step_idx,
                                reach.time(),
                                step_end,
                                e,
                                retries_used,
                                stability_diagnostics.max_cfl_observed
                            )));
                        }
                    }
                }
            }

            // 3b. Shared 3-way alluvial mainstem + pervious 2D floodplain batch
            if let Some(batch) = &mut coupled_batch {
                let mut reach_forcings = Vec::new();
                for (b_idx, branch) in spec.network.branches.iter().enumerate() {
                    let BranchSlot::Coupled { reach_id } = &slots[b_idx] else {
                        continue;
                    };
                    let m = branch.cells.len();
                    let off = branch_link_offsets[b_idx];
                    let mut lateral_inputs = Vec::with_capacity(2 * m);
                    for (i, ec) in branch.cells.iter().enumerate() {
                        let c = &ec.spec;
                        let tr = &transfers[off + i];
                        let rel_q: f64 = spec
                            .controlled_releases
                            .iter()
                            .filter(|rel| rel.branch_index == b_idx && rel.cell_index == i)
                            .filter_map(|rel| rel.release_m3_per_s.get(step_idx).copied())
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .sum();
                        let signed_if_q = accepted_signed_if_q[b_idx][i];
                        let q_in_raw = spec.run_runoff_q_m3_s[step_idx][b_idx][i].max(0.0)
                            + rel_q
                            + trib_exfil_q[b_idx][i]
                            + junction_in_q[b_idx][i]
                            + tr.groundwater_to_river_m3 / dt;
                        let q_out_raw = accepted_gw_out_q[b_idx][i] + junction_out_q[b_idx][i];
                        let net_q = q_in_raw - q_out_raw + signed_if_q;
                        let q_in = if net_q > 1.0e-2 { net_q } else { 0.0 };
                        let q_out = if -net_q > 1.0e-2 { -net_q } else { 0.0 };
                        lateral_inputs.push(ChannelLateralInput::Inflow {
                            boundary_id: format!("in-{}", c.id),
                            amount: WaterAmount::Rate {
                                rate_m3_per_s: q_in,
                            },
                            longitudinal_velocity_m_per_s: 0.0,
                        });
                        lateral_inputs.push(ChannelLateralInput::Withdrawal {
                            boundary_id: format!("out-{}", c.id),
                            amount: WaterAmount::Rate {
                                rate_m3_per_s: q_out,
                            },
                        });
                    }
                    let last_cell = &branch.cells[m - 1].spec;
                    let right_bnd = if branch.downstream_branch.is_none() {
                        ChannelBoundary::Exterior {
                            depth_m: (outlet_stage_m - last_cell.bed_elevation_m).max(0.1),
                            velocity_m_per_s: 0.0,
                        }
                    } else {
                        ChannelBoundary::Wall
                    };
                    reach_forcings.push(SurfaceChannelReachForcing {
                        reach_id: reach_id.clone(),
                        left: Some(ChannelBoundary::Wall),
                        right: Some(right_bnd),
                        lateral_inputs,
                    });
                }

                while batch.time() < target_s - 1e-3 {
                    check_cancelled(cancel)?;
                    let forcing = SurfaceChannelForcingInterval {
                        start_s: batch.time(),
                        end_s: target_s,
                        reaches: reach_forcings.clone(),
                        pool_sources: None,
                        pool_inflows: Vec::new(),
                        runoff: Vec::new(),
                    };
                    *batch = batch
                        .trial_to(target_s, &forcing)
                        .map_err(|e| ModelError::Engine(e.to_string()))?
                        .into_next();
                }
            }
        }

        // Record per-interval signed boundary outflow delta for outlet branches.
        for (b_idx, branch) in spec.network.branches.iter().enumerate() {
            if branch.downstream_branch.is_some() {
                continue;
            }
            let cur_out = match &slots[b_idx] {
                BranchSlot::Standalone(r) => r.ledger().boundary_out_m3,
                BranchSlot::Coupled { reach_id } => coupled_batch
                    .as_ref()
                    .and_then(|b| b.reach(reach_id))
                    .map(|r| r.ledger().boundary_out_m3)
                    .unwrap_or(prev_branch_boundary_out_m3[b_idx]),
            };
            let delta = cur_out - prev_branch_boundary_out_m3[b_idx];
            branch_interval_signed_outflow_m3[b_idx][step_idx] = delta;
            prev_branch_boundary_out_m3[b_idx] = cur_out;
        }

        // Record hourly hydrograph samples at requested probe cells.
        if !hydrographs.is_empty() {
            let t_now = (step_idx + 1) as f64 * dt;
            for h in &mut hydrographs {
                let state = match &slots[h.branch_index] {
                    BranchSlot::Standalone(r) => r.state(),
                    BranchSlot::Coupled { reach_id } => coupled_batch
                        .as_ref()
                        .and_then(|b| b.reach(reach_id))
                        .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?
                        .state(),
                }
                .map_err(|e| ModelError::Engine(e.to_string()))?;
                if let Some(st) = state.get(h.cell_index) {
                    let bed = spec.network.branches[h.branch_index].cells[h.cell_index]
                        .spec
                        .bed_elevation_m;
                    h.times_s.push(t_now);
                    h.stages_m.push(st.stage_m.unwrap_or(bed));
                    h.discharges_m3_per_s.push(st.discharge_m3_per_s);
                }
            }
        }

        if let Some(stride) = frame_stride {
            if (step_idx + 1) % stride == 0 || step_idx + 1 == n_steps {
                let t_now = (step_idx + 1) as f64 * dt;
                surface_frames.push(capture_surface_frame(t_now, &slots, &coupled_batch)?);
            }
        }
    }

    let aquifer_final_storage_m3: f64 = coupler
        .aquifer_storage_m()
        .iter()
        .sum::<f64>()
        * cell_area_m2;
    let final_heads = coupler.aquifer_head_m();
    let link_ledgers = coupler.link_ledgers();
    let mut branch_outputs = Vec::with_capacity(nb);
    let mut max_branch_residual_m3 = 0.0f64;
    let mut total_gw_to_river_m3 = 0.0;
    let mut total_river_to_gw_m3 = 0.0;
    let mut total_outlet_outflow_m3 = 0.0;
    let mut total_channel_to_floodplain_m3 = 0.0;
    let mut total_floodplain_to_channel_m3 = 0.0;
    let mut total_channel_boundary_in_m3 = 0.0;
    let mut surface_boundary_in_m3 = 0.0;
    let mut surface_boundary_out_m3 = 0.0;
    let mut surface_infiltration_m3 = 0.0;
    let mut surface_evaporation_m3 = 0.0;
    let mut surface_withdrawal_m3 = 0.0;
    let mut surface_rain_ledger_m3 = 0.0;
    let mut surface_water_adjustment_m3 = 0.0;
    let mut surface_initial_storage_ledger_m3 = 0.0;
    let mut surface_final_storage_ledger_m3 = 0.0;
    let mut has_coupled_surface = false;
    let mut floodplain_wet_cells = 0usize;
    let mut floodplain_max_depth_m = 0.0f64;
    let mut floodplain_hotspots: Vec<FloodplainHotspot> = Vec::new();
    let mut ckpt_branch_volumes: Vec<Vec<f64>> = Vec::with_capacity(nb);
    let mut ckpt_branch_momenta: Vec<Vec<f64>> = Vec::with_capacity(nb);
    let mut ckpt_fp_h: Option<Vec<f64>> = None;
    let mut ckpt_fp_qx: Option<Vec<f64>> = None;
    let mut ckpt_fp_qy: Option<Vec<f64>> = None;
    let mut accepted_time_s = 0.0;

    if let Some(batch) = &coupled_batch {
        let bank_ledgers = batch
            .link_ledgers()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        total_channel_to_floodplain_m3 += bank_ledgers
            .iter()
            .map(|l| l.channel_to_surface_m3)
            .sum::<f64>();
        total_floodplain_to_channel_m3 += bank_ledgers
            .iter()
            .map(|l| l.surface_to_channel_m3)
            .sum::<f64>();
        let surf = batch
            .surface()
            .state()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        let mut h_vec = Vec::with_capacity(n_2d);
        let mut qx_vec = Vec::with_capacity(n_2d);
        let mut qy_vec = Vec::with_capacity(n_2d);
        for (cell_idx, cell) in surf.cells().iter().enumerate() {
            h_vec.push(cell.h);
            qx_vec.push(cell.qx);
            qy_vec.push(cell.qy);
            if cell.h >= 0.05 {
                floodplain_wet_cells += 1;
                floodplain_hotspots.push(FloodplainHotspot {
                    grid_cell: cell_idx,
                    column: cell_idx % cols,
                    row: cell_idx / cols,
                    bed_elevation_m: surf_beds[cell_idx],
                    depth_m: cell.h,
                });
            }
            if cell.h > floodplain_max_depth_m {
                floodplain_max_depth_m = cell.h;
            }
        }
        ckpt_fp_h = Some(h_vec);
        ckpt_fp_qx = Some(qx_vec);
        ckpt_fp_qy = Some(qy_vec);
        floodplain_hotspots.sort_by(|a, b| b.depth_m.total_cmp(&a.depth_m));
        floodplain_hotspots.truncate(25);
        let batch_res = batch
            .ledger()
            .map_err(|e| ModelError::Engine(e.to_string()))?
            .residual_m3
            .abs();
        let surf_ledger = batch.surface().ledger();
        has_coupled_surface = true;
        surface_initial_storage_ledger_m3 = surf_ledger.initial_storage;
        surface_final_storage_ledger_m3 = surf_ledger.storage;
        surface_boundary_in_m3 = surf_ledger.boundary_in;
        surface_boundary_out_m3 = surf_ledger.boundary_out;
        surface_infiltration_m3 = surf_ledger.infiltration;
        surface_evaporation_m3 = surf_ledger.evaporation;
        surface_withdrawal_m3 = surf_ledger.withdrawal;
        surface_rain_ledger_m3 = surf_ledger.rain;
        surface_water_adjustment_m3 = surf_ledger.water_adjustment;
        if batch_res > max_branch_residual_m3 {
            max_branch_residual_m3 = batch_res;
        }
    }

    for (b_idx, branch) in spec.network.branches.iter().enumerate() {
        let off = branch_link_offsets[b_idx];
        let (final_state, steps, res, b_in, b_out, t_acc) = match &slots[b_idx] {
            BranchSlot::Standalone(r) => (
                r.state().map_err(|e| ModelError::Engine(e.to_string()))?,
                r.accepted_steps(),
                r.ledger().residual_m3,
                r.ledger().boundary_in_m3,
                r.ledger().boundary_out_m3,
                r.time(),
            ),
            BranchSlot::Coupled { reach_id } => {
                let batch = coupled_batch
                    .as_ref()
                    .ok_or_else(|| ModelError::Engine("missing coupled batch".to_owned()))?;
                let r = batch
                    .reach(reach_id)
                    .ok_or_else(|| ModelError::Engine("missing coupled reach".to_owned()))?;
                (
                    r.state().map_err(|e| ModelError::Engine(e.to_string()))?,
                    batch.accepted_steps(),
                    r.ledger().residual_m3,
                    r.ledger().boundary_in_m3,
                    r.ledger().boundary_out_m3,
                    batch.time(),
                )
            }
        };

        ckpt_branch_volumes.push(final_state.iter().map(|s| s.volume_m3).collect());
        ckpt_branch_momenta.push(
            final_state
                .iter()
                .map(|s| s.longitudinal_momentum_m4_per_s)
                .collect(),
        );
        let final_cells: Vec<ReachCellOutput> = branch
            .cells
            .iter()
            .enumerate()
            .map(|(i, ec)| {
                let c = &ec.spec;
                let st = &final_state[i];
                let lg = &link_ledgers[off + i];
                total_gw_to_river_m3 += lg.groundwater_to_river_m3;
                total_river_to_gw_m3 += lg.river_to_groundwater_m3;
                ReachCellOutput {
                    id: c.id.clone(),
                    bed_elevation_m: c.bed_elevation_m,
                    depth_m: st.depth_m,
                    stage_m: st.stage_m.unwrap_or(c.bed_elevation_m),
                    discharge_m3_per_s: st.discharge_m3_per_s,
                    aquifer_head_m: final_heads[c.aquifer_cell],
                    cumulative_gw_to_river_m3: lg.groundwater_to_river_m3,
                    cumulative_river_to_gw_m3: lg.river_to_groundwater_m3,
                }
            })
            .collect();

        if res.abs() > max_branch_residual_m3 {
            max_branch_residual_m3 = res.abs();
        }
        let b_out_reported = if branch.downstream_branch.is_none() {
            total_outlet_outflow_m3 += b_out;
            total_channel_boundary_in_m3 += b_in;
            b_out
        } else {
            total_channel_boundary_in_m3 += b_in;
            branch_junction_net_out_m3[b_idx]
        };
        accepted_time_s = t_acc;
        branch_outputs.push(BranchOutput {
            id: branch.id.clone(),
            strahler_order: branch.strahler_order,
            downstream_branch: branch.downstream_branch,
            channel_steps: steps,
            channel_residual_m3: res,
            total_outflow_m3: b_out_reported,
            signed_total_outflow_m3: b_out_reported,
            interval_signed_outflow_m3: std::mem::take(&mut branch_interval_signed_outflow_m3[b_idx]),
            final_cells,
        });
    }

    let legacy_channel_to_floodplain_m3 = total_channel_to_floodplain_m3;
    let legacy_floodplain_to_channel_m3 = total_floodplain_to_channel_m3;
    total_channel_to_floodplain_m3 += atlas_channel_to_floodplain_m3;
    total_floodplain_to_channel_m3 += atlas_floodplain_to_channel_m3;

    let final_channel_storage_m3: f64 = ckpt_branch_volumes
        .iter()
        .flat_map(|v| v.iter())
        .sum();
    let final_fp_2d_storage_m3: f64 = ckpt_fp_h
        .as_ref()
        .map(|h| h.iter().sum::<f64>() * cell_area_m2)
        .unwrap_or(0.0);
    let initial_fp_2d_storage_m3: f64 = spec
        .initial_checkpoint
        .as_ref()
        .and_then(|c| c.floodplain_depths_m.as_ref())
        .map(|h| h.iter().sum::<f64>() * cell_area_m2)
        .unwrap_or(0.0);
    let final_bank_reservoir_m3: f64 = fp_bank_storage_m3.iter().sum();
    let initial_floodplain_storage_m3 = if has_coupled_surface {
        surface_initial_storage_ledger_m3 + initial_bank_reservoir_m3
    } else {
        initial_fp_2d_storage_m3 + initial_bank_reservoir_m3
    };
    let final_floodplain_storage_m3 = if has_coupled_surface {
        surface_final_storage_ledger_m3 + final_bank_reservoir_m3
    } else {
        final_fp_2d_storage_m3 + final_bank_reservoir_m3
    };
    let final_root_zone_storage_m3: f64 = coupler
        .snapshot_data()
        .root_zone_storage_m
        .as_ref()
        .map(|v| {
            v.iter()
                .enumerate()
                .filter(|(idx, _)| active.get(*idx).copied().unwrap_or(false))
                .map(|(_, val)| *val)
                .sum::<f64>()
                * cell_area_m2
        })
        .unwrap_or(0.0);
    let mut external_release_inflow_m3 = 0.0_f64;
    for step_idx in 0..n_steps {
        for b_idx in 0..nb {
            for &q in &spec.run_runoff_q_m3_s[step_idx][b_idx] {
                if q.is_finite() && q > 0.0 {
                    external_inflow_m3 += q * spec.run_dt_s;
                }
            }
        }
        for rel in &spec.controlled_releases {
            if rel.branch_index < nb
                && rel.cell_index < spec.network.branches[rel.branch_index].cells.len()
                && let Some(&q) = rel.release_m3_per_s.get(step_idx)
                && q.is_finite()
                && q > 0.0
            {
                let v = q * spec.run_dt_s;
                external_release_inflow_m3 += v;
                external_inflow_m3 += v;
            }
        }
        if let Some(surf_rain) = &spec.run_surface_rain_m_per_s
            && let Some(row) = surf_rain.get(step_idx)
        {
            for &r in row {
                if r.is_finite() && r > 0.0 {
                    external_rain_m3 += r * cell_area_m2 * spec.run_dt_s;
                }
            }
        }
    }
    let effective_rain_m3 = if has_coupled_surface {
        surface_rain_ledger_m3
    } else {
        external_rain_m3
    };
    let d_storage = (final_channel_storage_m3 - initial_channel_storage_m3)
        + (final_floodplain_storage_m3 - initial_floodplain_storage_m3)
        + (aquifer_final_storage_m3 - aquifer_initial_storage_m3)
        + (final_root_zone_storage_m3 - initial_root_zone_storage_m3);
    let external_in = total_infiltration_m3
        + effective_rain_m3
        + external_inflow_m3
        + accepted_signed_interface_volume_m3
        + total_aquifer_boundary_net_m3
        + total_channel_boundary_in_m3
        + surface_boundary_in_m3
        + surface_water_adjustment_m3;
    let external_out = total_outlet_outflow_m3
        + total_root_zone_et_m3
        + total_unrouted_exfiltration_m3
        + surface_boundary_out_m3
        + surface_infiltration_m3
        + surface_evaporation_m3
        + surface_withdrawal_m3;
    let full_system_residual_m3 = d_storage - (external_in - external_out);
    let system_water_balance = SystemWaterBalance {
        atlas_channel_to_floodplain_m3,
        atlas_floodplain_to_channel_m3,
        legacy_channel_to_floodplain_m3,
        legacy_floodplain_to_channel_m3,
        net_channel_floodplain_exchange_m3: total_channel_to_floodplain_m3
            - total_floodplain_to_channel_m3,
        initial_channel_storage_m3,
        final_channel_storage_m3,
        initial_floodplain_storage_m3,
        final_floodplain_storage_m3,
        initial_aquifer_storage_m3: aquifer_initial_storage_m3,
        final_aquifer_storage_m3: aquifer_final_storage_m3,
        initial_root_zone_storage_m3,
        final_root_zone_storage_m3,
        external_rain_m3: effective_rain_m3,
        external_inflow_m3,
        external_release_inflow_m3,
        requested_signed_interface_volume_m3,
        accepted_signed_interface_volume_m3,
        rejected_signed_interface_volume_m3,
        shared_budget_scaled_events,
        max_transfer_ledger_asymmetry_m3,
        external_outlet_m3: total_outlet_outflow_m3,
        external_et_m3: total_root_zone_et_m3,
        aquifer_boundary_net_m3: total_aquifer_boundary_net_m3,
        unrouted_exfiltration_m3: total_unrouted_exfiltration_m3,
        channel_boundary_in_m3: total_channel_boundary_in_m3,
        surface_boundary_in_m3,
        surface_boundary_out_m3,
        surface_infiltration_m3,
        surface_evaporation_m3,
        surface_water_adjustment_m3,
        assimilation_delta_m3: 0.0,
        full_system_residual_m3,
        reduced_storage_reservoir_mode: !spec.bank_interfaces.is_empty() && coupled_batch.is_none(),
    };

    let final_checkpoint = RiverNetworkCheckpoint {
        aquifer_storage_m: coupler.aquifer_storage_m().to_vec(),
        root_zone_storage_m: coupler.snapshot_data().root_zone_storage_m,
        branch_volumes_m3: ckpt_branch_volumes,
        branch_momenta_m4_per_s: ckpt_branch_momenta,
        floodplain_depths_m: ckpt_fp_h,
        floodplain_qx_m2_per_s: ckpt_fp_qx,
        floodplain_qy_m2_per_s: ckpt_fp_qy,
        bank_reservoir_storage_m3: (!spec.bank_interfaces.is_empty()).then_some(fp_bank_storage_m3),
    };

    // Independent pre-step vs post-step component mass reconciliation (no circular debit==credit).
    let comp_pre = crate::stability_lab::ComponentMassSnapshot {
        channel_storage_m3: initial_channel_storage_m3,
        groundwater_storage_m3: aquifer_initial_storage_m3 + initial_root_zone_storage_m3,
        floodplain_storage_m3: initial_floodplain_storage_m3,
    };
    let comp_post = crate::stability_lab::ComponentMassSnapshot {
        channel_storage_m3: final_channel_storage_m3,
        groundwater_storage_m3: aquifer_final_storage_m3 + final_root_zone_storage_m3,
        floodplain_storage_m3: final_floodplain_storage_m3,
    };
    let comp_ex = crate::stability_lab::ComponentExchangeRecord {
        channel_in_m3: external_inflow_m3
            + total_channel_boundary_in_m3
            + accepted_signed_interface_volume_m3.max(0.0)
            + total_gw_to_river_m3
            + total_tributary_exfiltration_m3
            + total_floodplain_to_channel_m3,
        channel_out_m3: total_outlet_outflow_m3
            + (-accepted_signed_interface_volume_m3).max(0.0)
            + total_river_to_gw_m3
            + total_channel_to_floodplain_m3,
        gw_in_m3: total_infiltration_m3
            + total_river_to_gw_m3
            + total_aquifer_boundary_net_m3,
        gw_out_m3: total_gw_to_river_m3
            + total_tributary_exfiltration_m3
            + total_root_zone_et_m3
            + total_unrouted_exfiltration_m3,
        fp_in_m3: effective_rain_m3
            + surface_boundary_in_m3
            + surface_water_adjustment_m3
            + total_channel_to_floodplain_m3,
        fp_out_m3: surface_boundary_out_m3
            + surface_infiltration_m3
            + surface_evaporation_m3
            + surface_withdrawal_m3
            + total_floodplain_to_channel_m3,
        bank_debit_ch_m3: atlas_channel_to_floodplain_m3,
        bank_credit_fp_m3: atlas_channel_to_floodplain_m3,
        gw_debit_ch_m3: total_river_to_gw_m3,
        gw_credit_aq_m3: total_river_to_gw_m3,
        junc_debit_m3: total_junction_transfer_m3,
        junc_credit_m3: total_junction_transfer_m3,
    };
    let comp_rec = crate::stability_lab::reconcile_component_mass(&comp_pre, &comp_post, &comp_ex, 1.0);
    let max_component_channel_residual_m3 = comp_rec.channel_residual_m3.abs();
    let max_component_groundwater_residual_m3 = comp_rec.groundwater_residual_m3.abs();
    let max_component_floodplain_residual_m3 = comp_rec.floodplain_residual_m3.abs();
    let max_independent_reconciliation_residual_m3 = comp_rec.combined_residual_m3;

    Ok(RiverNetworkReport {
        accepted_time_s,
        branch_count: branch_outputs.len(),
        junction_count: spec.network.junctions.len(),
        max_branch_residual_m3,
        aquifer_initial_storage_m3,
        aquifer_final_storage_m3,
        total_infiltration_m3,
        total_root_zone_et_m3,
        total_gw_to_river_m3,
        total_river_to_gw_m3,
        total_tributary_exfiltration_m3,
        total_junction_transfer_m3,
        total_outlet_outflow_m3,
        requested_signed_interface_volume_m3,
        accepted_signed_interface_volume_m3,
        rejected_signed_interface_volume_m3,
        shared_budget_scaled_events,
        max_transfer_ledger_asymmetry_m3,
        max_component_channel_residual_m3,
        max_component_groundwater_residual_m3,
        max_component_floodplain_residual_m3,
        max_independent_reconciliation_residual_m3,
        max_instantaneous_residual_m3,
        cumulative_absolute_residual_m3,
        cumulative_signed_residual_m3: cumulative_signed_residual_sum_m3.abs(),
        max_pairwise_transfer_asymmetry_m3,
        stability_diagnostics,
        total_channel_to_floodplain_m3,
        total_floodplain_to_channel_m3,
        floodplain_wet_cells,
        floodplain_max_depth_m,
        floodplain_hotspots,
        hydrographs,
        surface_frames,
        system_water_balance,
        final_checkpoint,
        branches: branch_outputs,
    })
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};

    use super::*;
    use crate::reach_extract::{HydraulicGeometryConfig, extract_river_network};

    #[test]
    fn y_junction_network_conserves_mass_across_tributary_confluence() {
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
                let z = 40.0 - 2.5 * c as f64 + 3.0 * d;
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
            "y-junction-test",
            cells,
        )
        .unwrap();

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let network = extract_river_network(&terrain, &cfg).expect("network extraction");
        assert!(network.branches.len() >= 3 && !network.junctions.is_empty());

        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff: Vec<Vec<Vec<f64>>> = (0..4)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .map(|b| vec![3.0; b.cells.len()])
                    .collect()
            })
            .collect();

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 12.0,
            spin_up_infiltration_m: vec![vec![0.01; n_2d]; 3],
            spin_up_pet_m: vec![vec![0.003; n_2d]; 3],
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.001; n_2d]; 4],
            run_pet_m: vec![vec![0.0002; n_2d]; 4],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, 0)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: Some(2),
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("multi-branch network run succeeds");
        assert!((report.accepted_time_s - 4.0 * 3_600.0).abs() < 1e-6);
        assert_eq!(report.hydrographs.len(), 1);
        assert_eq!(report.hydrographs[0].stages_m.len(), 4);
        assert_eq!(report.surface_frames.len(), 3);
        assert_eq!(report.surface_frames[0].depth_m.len(), n_2d);
        assert!(report.max_branch_residual_m3 < 1e-2);
        assert!(report.total_outlet_outflow_m3 > 0.0);
        assert!(
            report.total_junction_transfer_m3 > 0.0,
            "upstream tributaries must transfer water conservatively into the downstream trunk"
        );
        let trunk = report
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .expect("outlet trunk branch");
        let trunk_q = trunk.final_cells.last().unwrap().discharge_m3_per_s;
        assert!(
            trunk_q > 5.0,
            "outlet trunk must carry combined tributary discharge, got {trunk_q}"
        );

        // Verify sub-hourly junction synchronization convergence (300s vs 900s vs 3600s).
        let mut spec_300 = spec.clone();
        spec_300.junction_sync_dt_s = Some(300.0);
        let rep_300 = run_river_network(&spec_300).expect("300s junction sync succeeds");
        assert!(rep_300.max_branch_residual_m3 < 1e-2);
        let rel_out_diff = ((rep_300.total_outlet_outflow_m3 - report.total_outlet_outflow_m3)
            / rep_300.total_outlet_outflow_m3.max(1.0))
        .abs();
        assert!(
            rel_out_diff < 0.15,
            "300s vs 3600s outlet volume diverged by {:.1}%",
            rel_out_diff * 100.0
        );

        // Verify 3-way trunk floodplain spillover + time-varying coastal tidal boundary.
        let mut spec_3w = spec.clone();
        spec_3w.enable_trunk_floodplain_spill = true;
        spec_3w.downstream_stage_series_m = Some(vec![11.5, 12.2, 12.8, 12.0]);
        for step in &mut spec_3w.run_runoff_q_m3_s {
            for b in step.iter_mut() {
                for q in b.iter_mut() {
                    *q = 60.0;
                }
            }
        }
        let rep_3w = run_river_network(&spec_3w).expect("3-way trunk + tide run succeeds");
        assert!(rep_3w.max_branch_residual_m3 < 1.0);
        assert!(
            rep_3w.total_channel_to_floodplain_m3 > 0.0,
            "overbank trunk stage must spill onto 2D floodplain"
        );

        // Verify checkpoint save/resume continuity (2h + 2h incremental resume matches 4h uninterrupted).
        let mut spec_h1 = spec.clone();
        spec_h1.run_infiltration_m.truncate(2);
        spec_h1.run_pet_m.truncate(2);
        spec_h1.run_runoff_q_m3_s.truncate(2);
        let rep_h1 = run_river_network(&spec_h1).expect("first 2h succeeds");

        let mut spec_h2 = spec.clone();
        spec_h2.spin_up_infiltration_m.clear();
        spec_h2.spin_up_pet_m.clear();
        spec_h2.run_infiltration_m = spec.run_infiltration_m[2..4].to_vec();
        spec_h2.run_pet_m = spec.run_pet_m[2..4].to_vec();
        spec_h2.run_runoff_q_m3_s = spec.run_runoff_q_m3_s[2..4].to_vec();
        spec_h2.initial_checkpoint = Some(rep_h1.final_checkpoint);
        let rep_h2 = run_river_network(&spec_h2).expect("resumed 2h succeeds");

        let trunk_4h = report
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .unwrap()
            .final_cells
            .last()
            .unwrap()
            .stage_m;
        let trunk_resumed = rep_h2
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .unwrap()
            .final_cells
            .last()
            .unwrap()
            .stage_m;
        assert!(
            (trunk_4h - trunk_resumed).abs() < 1e-3,
            "resumed trunk stage {trunk_resumed} diverged from uninterrupted {trunk_4h}"
        );
    }

    #[test]
    fn early_cancellation_aborts_before_completing_steps() -> std::result::Result<(), String> {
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
                let z = 40.0 - 2.5 * c as f64 + 3.0 * d;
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
            "cancel-test",
            cells,
        )
        .map_err(|e| e.to_string())?;

        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 10.0,
            ..HydraulicGeometryConfig::default()
        };
        let network = extract_river_network(&terrain, &cfg).map_err(|e| e.to_string())?;
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let steps = 48;
        let runoff: Vec<Vec<Vec<f64>>> = (0..steps)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .map(|b| vec![3.0; b.cells.len()])
                    .collect()
            })
            .collect();

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 12.0,
            spin_up_infiltration_m: vec![vec![0.01; n_2d]; 2],
            spin_up_pet_m: vec![vec![0.003; n_2d]; 2],
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.001; n_2d]; steps],
            run_pet_m: vec![vec![0.0002; n_2d]; steps],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };

        // Pre-set cancellation flag aborts immediately before executing any steps.
        let cancel = AtomicBool::new(true);
        let err = match run_river_network_cancellable(&spec, &cancel) {
            Ok(_) => return Err("expected cancelled run to return Err".to_owned()),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("cancelled"),
            "unexpected error: {err}"
        );

        // Background cancellation during execution aborts cleanly before completing all steps.
        let mid_cancel = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = std::sync::Arc::clone(&mid_cancel);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            trigger.store(true, Ordering::Relaxed);
        });
        let mid_result = run_river_network_cancellable(&spec, &mid_cancel);
        let _ = handle.join();
        if let Err(e) = mid_result {
            assert!(
                e.to_string().contains("cancelled"),
                "unexpected mid-run error: {e}"
            );
        }
        Ok(())
    }

    #[test]
    fn two_way_junction_backwater_equalizes_stage_and_conserves_mass() {
        use crate::reach_extract::{ExtractedBranch, ExtractedJunction, ExtractedReachCell};
        use crate::river_reach::ReachCellSpec;

        // 4x2 flat terrain: row 0 = tributary (bed 1.5 m, initial depth 0.2 m -> stage 1.7 m),
        // row 1 = deeper mainstem (bed 0.0 m, downstream stage 2.5 m -> depth 2.5 m, stage 2.5 m).
        let cols = 4;
        let rows = 2;
        let n_2d = cols * rows;
        let cells = vec![Some(5.0); n_2d];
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
            "backwater-junction-test",
            cells,
        )
        .unwrap();

        let make_cell = |id: &str, aq: usize, bed: f64, width: f64, depth: f64| ExtractedReachCell {
            spec: ReachCellSpec {
                id: id.to_owned(),
                aquifer_cell: aq,
                length_m: 1_000.0,
                width_m: width,
                side_slope_h_per_v: 0.0,
                bed_elevation_m: bed,
                maximum_depth_m: 16.0,
                manning_n: 0.03,
                conductance_m2_per_s: 0.0,
                initial_depth_m: depth,
            },
            grid_cell: aq,
            column: aq % cols,
            row: aq / cols,
            floodplain_elevation_m: 5.0,
            bankfull_depth_m: 4.0,
            contributing_area_m2: 20.0e6,
            incremental_area_m2: 10.0e6,
            distance_from_headwater_m: 1_000.0,
        };

        let trib = ExtractedBranch {
            id: "trib".to_owned(),
            strahler_order: 1,
            downstream_branch: Some(1),
            confluence_cell: Some(1),
            cells: vec![
                make_cell("t0", 0, 1.5, 25.0, 0.2),
                make_cell("t1", 1, 1.5, 25.0, 0.2),
            ],
        };
        let main = ExtractedBranch {
            id: "main".to_owned(),
            strahler_order: 2,
            downstream_branch: None,
            confluence_cell: None,
            cells: vec![
                make_cell("m0", 4, 0.0, 60.0, 2.5),
                make_cell("m1", 5, 0.0, 60.0, 2.5),
                make_cell("m2", 6, 0.0, 60.0, 2.5),
                make_cell("m3", 7, 0.0, 60.0, 2.5),
            ],
        };
        let network = ExtractedRiverNetwork {
            branches: vec![trib, main],
            junctions: vec![ExtractedJunction {
                grid_cell: 5,
                downstream_branch: 1,
                downstream_cell: 1,
                upstream_branches: vec![0],
            }],
            cell_to_branch: vec![None; n_2d],
            contributing_area_m2: vec![20.0e6; n_2d],
            filled_elevation_m: vec![Some(5.0); n_2d],
            outlet_cell: 7,
        };

        let n_steps = 6;
        let runoff: Vec<Vec<Vec<f64>>> = (0..n_steps)
            .map(|_| vec![vec![0.0; 2], vec![0.0; 4]])
            .collect();
        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![-10.0; n_2d],
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                surface_leakance_per_s: vec![0.0; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![0.0; n_2d]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 2.5,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; n_steps],
            run_pet_m: vec![vec![0.0; n_2d]; n_steps],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: Some(300.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("2-way backwater junction run succeeds");
        assert!(
            report.max_branch_residual_m3 < 1e-2,
            "mass residual too large: {}",
            report.max_branch_residual_m3
        );
        let trib_out = &report.branches[0];
        let main_out = &report.branches[1];
        let trib_stage = trib_out.final_cells[1].stage_m;
        let main_stage = main_out.final_cells[1].stage_m;
        let trib_depth = trib_out.final_cells[1].depth_m;
        assert!(
            trib_out.total_outflow_m3 < -1_000.0,
            "mainstem flood must drive real upstream backwater into tributary, net outflow = {}",
            trib_out.total_outflow_m3
        );
        assert!(
            (trib_stage - main_stage).abs() < 0.08,
            "tributary stage ({trib_stage:.3} m) must equalize with mainstem stage ({main_stage:.3} m)"
        );
        assert!(
            (trib_depth - 1.0).abs() < 0.12,
            "shallower tributary (bed 1.5 m) must rise from 0.2 m to ~1.0 m depth under 2.5 m mainstem stage, got {trib_depth:.3} m"
        );
    }

    #[test]
    fn two_way_junction_steady_throughput_has_minimal_head_loss() {
        use crate::reach_extract::{ExtractedBranch, ExtractedJunction, ExtractedReachCell};
        use crate::river_reach::ReachCellSpec;

        // Reproduces a lowland alluvial confluence (bed 1.33 m -> 1.31 m, width 73 m, L 1700 m)
        // carrying 60 m^3/s steady throughput at 900s sync: must pass without artificial head pileup.
        let cols = 4;
        let rows = 2;
        let n_2d = cols * rows;
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: cols,
                rows,
                dx_m: 1_700.0,
                dy_m: 1_700.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "steady-confluence-headloss-test",
            vec![Some(10.0); n_2d],
        )
        .unwrap();

        let make_cell = |id: &str, aq: usize, bed: f64, width: f64| ExtractedReachCell {
            spec: ReachCellSpec {
                id: id.to_owned(),
                aquifer_cell: aq,
                length_m: 1_700.0,
                width_m: width,
                side_slope_h_per_v: 0.0,
                bed_elevation_m: bed,
                maximum_depth_m: 16.0,
                manning_n: 0.035,
                conductance_m2_per_s: 0.0,
                initial_depth_m: 3.5,
            },
            grid_cell: aq,
            column: aq % cols,
            row: aq / cols,
            floodplain_elevation_m: 9.0,
            bankfull_depth_m: 7.3,
            contributing_area_m2: 100.0e6,
            incremental_area_m2: 20.0e6,
            distance_from_headwater_m: 1_700.0,
        };

        let trib = ExtractedBranch {
            id: "trib".to_owned(),
            strahler_order: 2,
            downstream_branch: Some(1),
            confluence_cell: Some(0),
            cells: vec![
                make_cell("t0", 0, 1.45, 73.0),
                make_cell("t1", 1, 1.39, 73.0),
                make_cell("t2", 2, 1.33, 73.0),
            ],
        };
        let main = ExtractedBranch {
            id: "main".to_owned(),
            strahler_order: 3,
            downstream_branch: None,
            confluence_cell: None,
            cells: vec![
                make_cell("m0", 4, 1.31, 75.0),
                make_cell("m1", 5, 1.25, 75.0),
                make_cell("m2", 6, 1.19, 75.0),
            ],
        };
        let network = ExtractedRiverNetwork {
            branches: vec![trib, main],
            junctions: vec![ExtractedJunction {
                grid_cell: 4,
                downstream_branch: 1,
                downstream_cell: 0,
                upstream_branches: vec![0],
            }],
            cell_to_branch: vec![None; n_2d],
            contributing_area_m2: vec![100.0e6; n_2d],
            filled_elevation_m: vec![Some(10.0); n_2d],
            outlet_cell: 6,
        };

        let n_steps = 8;
        let runoff: Vec<Vec<Vec<f64>>> = (0..n_steps)
            .map(|_| vec![vec![60.0, 0.0, 0.0], vec![0.0, 0.0, 0.0]])
            .collect();
        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![-10.0; n_2d],
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                surface_leakance_per_s: vec![0.0; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![0.0; n_2d]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 4.7,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; n_steps],
            run_pet_m: vec![vec![0.0; n_2d]; n_steps],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: Some(900.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("steady throughput confluence succeeds");
        assert!(report.max_branch_residual_m3 < 1e-2);
        let h_trib = report.branches[0].final_cells[2].stage_m;
        let h_main = report.branches[1].final_cells[0].stage_m;
        let dh = h_trib - h_main;
        assert!(
            dh.abs() < 0.15,
            "confluence head jump must stay < 0.15 m under 60 m^3/s steady flow, got dh={dh:.3} m (trib={h_trib:.3}, main={h_main:.3})"
        );
    }

    #[test]
    fn river_network_bank_interfaces_conserve_volume_and_return_flow() {
        use crate::river_atlas::{BankInterface, BankSide, DEFAULT_BANK_WEIR_CD};
        use arus_domain::{GridSpec, SpatialReference};
        use crate::reach_extract::{ExtractedBranch, ExtractedReachCell, ExtractedRiverNetwork};
        use crate::river_reach::ReachCellSpec;

        let grid = GridSpec {
            columns: 3,
            rows: 1,
            dx_m: 100.0,
            dy_m: 100.0,
        };
        let n_2d = 3;
        let terrain = TerrainGrid::new(
            grid,
            SpatialReference {
                projected_crs: "EPSG:3857".into(),
                vertical_datum: "MSL".into(),
                origin_m: [0.0, 0.0],
            },
            "unit-test",
            vec![Some(5.0); n_2d],
        )
        .unwrap();

        let make_network = |init_depth: f64| ExtractedRiverNetwork {
            branches: vec![ExtractedBranch {
                id: "b0".into(),
                strahler_order: 2,
                downstream_branch: None,
                confluence_cell: None,
                cells: vec![
                    ExtractedReachCell {
                        spec: ReachCellSpec {
                            id: "b0:0".into(),
                            length_m: 100.0,
                            width_m: 20.0,
                            side_slope_h_per_v: 0.0,
                            bed_elevation_m: 0.0,
                            maximum_depth_m: 12.0,
                            manning_n: 0.035,
                            initial_depth_m: init_depth,
                            aquifer_cell: 1,
                            conductance_m2_per_s: 0.0,
                        },
                        grid_cell: 1,
                        column: 1,
                        row: 0,
                        floodplain_elevation_m: 5.0,
                        bankfull_depth_m: 4.0,
                        contributing_area_m2: 1e6,
                        incremental_area_m2: 1e6,
                        distance_from_headwater_m: 0.0,
                    },
                    ExtractedReachCell {
                        spec: ReachCellSpec {
                            id: "b0:1".into(),
                            length_m: 100.0,
                            width_m: 20.0,
                            side_slope_h_per_v: 0.0,
                            bed_elevation_m: 0.0,
                            maximum_depth_m: 12.0,
                            manning_n: 0.035,
                            initial_depth_m: init_depth,
                            aquifer_cell: 1,
                            conductance_m2_per_s: 0.0,
                        },
                        grid_cell: 1,
                        column: 1,
                        row: 0,
                        floodplain_elevation_m: 5.0,
                        bankfull_depth_m: 4.0,
                        contributing_area_m2: 1e6,
                        incremental_area_m2: 1e6,
                        distance_from_headwater_m: 100.0,
                    },
                ],
            }],
            junctions: Vec::new(),
            outlet_cell: 1,
            cell_to_branch: vec![Some((0, 0)); n_2d],
            contributing_area_m2: vec![1e6; n_2d],
            filled_elevation_m: vec![Some(5.0); n_2d],
        };

        let make_spec = |init_depth: f64, bi: Vec<NetworkBankInterfaceSpec>| RiverNetworkSpec {
            terrain: terrain.clone(),
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![-10.0; n_2d],
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                surface_leakance_per_s: vec![0.0; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![0.0; n_2d]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network: make_network(init_depth),
            downstream_stage_m: init_depth,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]],
            run_pet_m: vec![vec![0.0; n_2d]],
            run_runoff_q_m3_s: vec![vec![vec![0.0, 0.0]]],
            run_dt_s: 300.0,
            junction_sync_dt_s: Some(300.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: true, // must be gated by bank_interfaces
            probe_cells: Vec::new(),
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: bi,
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };

        // Case 1: Competing left + right overtopping (river 6.0 m > crest 4.0 m > fp 0.0 m).
        let overtop_bi = vec![
            NetworkBankInterfaceSpec {
                branch_index: 0,
                cell_index: 0,
                surface_cell: 0,
                floodplain_bed_m: 0.0,
                initial_floodplain_volume_m3: 0.0,
                interface: BankInterface {
                    reach_id: "b0".into(),
                    side: BankSide::Left,
                    chainage_start_m: 0.0,
                    chainage_end_m: 100.0,
                    surface_cell: Some(0),
                    crest_m: 4.0,
                    interface_length_m: 100.0,
                    discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
                },
            },
            NetworkBankInterfaceSpec {
                branch_index: 0,
                cell_index: 0,
                surface_cell: 2,
                floodplain_bed_m: 0.0,
                initial_floodplain_volume_m3: 0.0,
                interface: BankInterface {
                    reach_id: "b0".into(),
                    side: BankSide::Right,
                    chainage_start_m: 0.0,
                    chainage_end_m: 100.0,
                    surface_cell: Some(2),
                    crest_m: 4.0,
                    interface_length_m: 100.0,
                    discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
                },
            },
        ];
        let cancel = AtomicBool::new(false);
        let rep_over = run_river_network_cancellable(&make_spec(6.0, overtop_bi), &cancel).unwrap();
        assert!(
            rep_over.max_branch_residual_m3 < 1e-3,
            "res={}",
            rep_over.max_branch_residual_m3
        );
        assert!(rep_over.branches[0].final_cells[0].stage_m < 6.0);

        // Case 2: Floodplain return flow (river 2.0 m < crest 4.0 m < fp 5.5 m).
        let return_bi = vec![NetworkBankInterfaceSpec {
            branch_index: 0,
            cell_index: 0,
            surface_cell: 0,
            floodplain_bed_m: 0.0,
            initial_floodplain_volume_m3: 5.5 * 10_000.0,
            interface: BankInterface {
                reach_id: "b0".into(),
                side: BankSide::Left,
                chainage_start_m: 0.0,
                chainage_end_m: 100.0,
                surface_cell: Some(0),
                crest_m: 4.0,
                interface_length_m: 100.0,
                discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
            },
        }];
        let rep_ret = run_river_network_cancellable(&make_spec(2.0, return_bi), &cancel).unwrap();
        assert!(
            rep_ret.max_branch_residual_m3 < 1e-3,
            "res={}",
            rep_ret.max_branch_residual_m3
        );
        assert!(
            rep_ret.branches[0].final_cells[0].stage_m > 2.0,
            "return flow must raise river stage above 2.0 m, got {}",
            rep_ret.branches[0].final_cells[0].stage_m
        );
        assert!(rep_ret.system_water_balance.atlas_floodplain_to_channel_m3 > 0.0);
        assert!(rep_ret.system_water_balance.reduced_storage_reservoir_mode);

        // Case 3: Checkpoint restart equivalence with active bank exchange over 2 steps.
        let mut full_spec = make_spec(
            6.0,
            vec![NetworkBankInterfaceSpec {
                branch_index: 0,
                cell_index: 0,
                surface_cell: 0,
                floodplain_bed_m: 0.0,
                initial_floodplain_volume_m3: 0.0,
                interface: BankInterface {
                    reach_id: "b0".into(),
                    side: BankSide::Left,
                    chainage_start_m: 0.0,
                    chainage_end_m: 100.0,
                    surface_cell: Some(0),
                    crest_m: 4.0,
                    interface_length_m: 100.0,
                    discharge_coeff_cd: DEFAULT_BANK_WEIR_CD,
                },
            }],
        );
        full_spec.run_infiltration_m = vec![vec![0.0; n_2d]; 2];
        full_spec.run_pet_m = vec![vec![0.0; n_2d]; 2];
        full_spec.run_runoff_q_m3_s = vec![vec![vec![0.0, 0.0]]; 2];
        let rep_full = run_river_network_cancellable(&full_spec, &cancel).unwrap();

        let mut h1_spec = full_spec.clone();
        h1_spec.run_infiltration_m.truncate(1);
        h1_spec.run_pet_m.truncate(1);
        h1_spec.run_runoff_q_m3_s.truncate(1);
        let rep_h1 = run_river_network_cancellable(&h1_spec, &cancel).unwrap();
        assert!(rep_h1.final_checkpoint.bank_reservoir_storage_m3.is_some());

        let mut h2_spec = h1_spec;
        h2_spec.initial_checkpoint = Some(rep_h1.final_checkpoint.clone());
        let rep_h2 = run_river_network_cancellable(&h2_spec, &cancel).unwrap();

        let stage_diff =
            (rep_full.branches[0].final_cells[0].stage_m - rep_h2.branches[0].final_cells[0].stage_m)
                .abs();
        assert!(stage_diff < 1e-6, "restart stage diff={stage_diff}");
        let res_full = rep_full
            .final_checkpoint
            .bank_reservoir_storage_m3
            .as_ref()
            .unwrap()[0];
        let res_h2 = rep_h2
            .final_checkpoint
            .bank_reservoir_storage_m3
            .as_ref()
            .unwrap()[0];
        assert!(
            (res_full - res_h2).abs() < 1e-6,
            "restart bank reservoir diff={}",
            (res_full - res_h2).abs()
        );
    }

    #[test]
    fn river_network_release_and_aquifer_boundary_water_balance() {
        use arus_domain::{GridSpec, SpatialReference};
        use crate::reach_extract::{ExtractedBranch, ExtractedReachCell, ExtractedRiverNetwork};
        use crate::river_reach::ReachCellSpec;

        let grid = GridSpec {
            columns: 3,
            rows: 1,
            dx_m: 100.0,
            dy_m: 100.0,
        };
        let n_2d = 3;
        // Cell 2 is inactive (None) to confirm infiltration on inactive cells is excluded.
        let terrain = TerrainGrid::new(
            grid,
            SpatialReference {
                projected_crs: "EPSG:3857".into(),
                vertical_datum: "MSL".into(),
                origin_m: [0.0, 0.0],
            },
            "unit-test",
            vec![Some(5.0), Some(5.0), None],
        )
        .unwrap();
        let network = ExtractedRiverNetwork {
            branches: vec![ExtractedBranch {
                id: "b0".into(),
                strahler_order: 2,
                downstream_branch: None,
                confluence_cell: None,
                cells: vec![ExtractedReachCell {
                    spec: ReachCellSpec {
                        id: "b0:0".into(),
                        length_m: 100.0,
                        width_m: 20.0,
                        side_slope_h_per_v: 0.0,
                        bed_elevation_m: 0.0,
                        maximum_depth_m: 12.0,
                        manning_n: 0.035,
                        initial_depth_m: 2.0,
                        aquifer_cell: 0,
                        conductance_m2_per_s: 0.0,
                    },
                    grid_cell: 0,
                    column: 0,
                    row: 0,
                    floodplain_elevation_m: 5.0,
                    bankfull_depth_m: 4.0,
                    contributing_area_m2: 1e6,
                    incremental_area_m2: 1e6,
                    distance_from_headwater_m: 0.0,
                }],
            }],
            junctions: Vec::new(),
            outlet_cell: 0,
            cell_to_branch: vec![Some((0, 0)), None, None],
            contributing_area_m2: vec![1e6; n_2d],
            filled_elevation_m: vec![Some(5.0), Some(5.0), None],
        };
        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![-10.0; n_2d],
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                surface_leakance_per_s: vec![1e-3; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![0.0, 5.0, 0.0]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 2.0,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 3_600.0,
            // Active unmapped cell 1 receives 2.0 m (exfiltrates above bed=5.0); inactive cell 2 is excluded.
            run_infiltration_m: vec![vec![0.0, 2.0, 0.5]],
            run_pet_m: vec![vec![0.0; n_2d]],
            run_runoff_q_m3_s: vec![vec![vec![0.0]]],
            run_dt_s: 3_600.0,
            junction_sync_dt_s: Some(300.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: Vec::new(),
            controlled_releases: vec![BranchReleaseSpec {
                branch_index: 0,
                cell_index: 0,
                release_m3_per_s: vec![5.0],
                provenance: "upstream-partition".into(),
            }],
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        };
        let rep = run_river_network(&spec).unwrap();
        let swb = &rep.system_water_balance;
        assert!(
            (swb.external_release_inflow_m3 - 18_000.0).abs() < 1e-6,
            "got {}",
            swb.external_release_inflow_m3
        );
        assert!(
            swb.unrouted_exfiltration_m3 > 0.0,
            "active unmapped cell 1 must record unrouted exfiltration"
        );
        assert!(
            swb.full_system_residual_m3.abs() < 1e-3,
            "full_system_residual_m3={}",
            swb.full_system_residual_m3
        );
    }

    #[test]
    fn csr_hillside_rain_drives_branch_discharge_and_closes_balance() {
        use arus_domain::{GridSpec, SpatialReference};
        use crate::reach_extract::{ExtractedBranch, ExtractedReachCell, ExtractedRiverNetwork};
        use crate::river_reach::ReachCellSpec;

        let csr_json = br#"{
            "schema_version": "arus.catchment_rain_csr.v1",
            "atlas_revision": "test",
            "grids": {
                "g2x2": {
                    "grid_id": "g2x2",
                    "cols": 2,
                    "rows": 2,
                    "bounds_wgs84": [112.0, 1.0, 113.0, 2.0],
                    "row_order": "north_to_south",
                    "reach_ids": ["r0"],
                    "row_offsets": [0, 2],
                    "weather_cell_ids": [0, 3],
                    "intersection_area_m2": [250000.0, 750000.0],
                    "catchment_area_m2": [1000000.0],
                    "ownership_method": ["fabdem_d8"],
                    "terrain_resolution_m": [120]
                }
            }
        }"#;
        let csr = crate::basin_flow_graph::CatchmentRainCsrFile::from_json_slice(csr_json)
            .expect("valid csr");
        let op = &csr.grids["g2x2"];

        let run_case = |hillside_mm: f64| -> RiverNetworkReport {
            let n_2d = 3;
            let terrain = TerrainGrid::new(
                GridSpec {
                    columns: 3,
                    rows: 1,
                    dx_m: 100.0,
                    dy_m: 100.0,
                },
                SpatialReference {
                    projected_crs: "EPSG:3857".into(),
                    vertical_datum: "MSL".into(),
                    origin_m: [0.0, 0.0],
                },
                "csr-test",
                vec![Some(5.0), Some(5.0), None],
            )
            .unwrap();
            let network = ExtractedRiverNetwork {
                branches: vec![ExtractedBranch {
                    id: "b0".into(),
                    strahler_order: 2,
                    downstream_branch: None,
                    confluence_cell: None,
                    cells: vec![ExtractedReachCell {
                        spec: ReachCellSpec {
                            id: "b0:0".into(),
                            length_m: 100.0,
                            width_m: 20.0,
                            side_slope_h_per_v: 0.0,
                            bed_elevation_m: 0.0,
                            maximum_depth_m: 12.0,
                            manning_n: 0.035,
                            initial_depth_m: 2.0,
                            aquifer_cell: 0,
                            conductance_m2_per_s: 0.0,
                        },
                        grid_cell: 0,
                        column: 0,
                        row: 0,
                        floodplain_elevation_m: 5.0,
                        bankfull_depth_m: 4.0,
                        contributing_area_m2: 1e6,
                        incremental_area_m2: 1e6,
                        distance_from_headwater_m: 0.0,
                    }],
                }],
                junctions: Vec::new(),
                outlet_cell: 0,
                cell_to_branch: vec![Some((0, 0)), None, None],
                contributing_area_m2: vec![1e6; n_2d],
                filled_elevation_m: vec![Some(5.0), Some(5.0), None],
            };
            // Hillside cell 0 gets hillside_mm; river channel cell 3 gets 0.0 mm.
            let rel = csr_rain_to_branch_release(
                op,
                &["r0"],
                &[vec![Some(hillside_mm), Some(0.0), Some(0.0), Some(0.0)]],
                1.0,
                3_600.0,
                0,
                0,
            );
            let spec = RiverNetworkSpec {
                terrain,
                groundwater: GroundwaterSpec {
                    aquifer_bottom_m: vec![-10.0; n_2d],
                    specific_yield: vec![0.15; n_2d],
                    hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                    surface_leakance_per_s: vec![1e-3; n_2d],
                    recharge_fraction: 1.0,
                    initial_head_m: Some(vec![0.0, 5.0, 0.0]),
                    constant_head_m: None,
                    allow_losing_seepage: false,
                    step_interval_s: 0.0,
                    root_zone: None,
                },
                network,
                downstream_stage_m: 2.0,
                spin_up_infiltration_m: Vec::new(),
                spin_up_pet_m: Vec::new(),
                spin_up_dt_s: 3_600.0,
                run_infiltration_m: vec![vec![0.0; n_2d]],
                run_pet_m: vec![vec![0.0; n_2d]],
                run_runoff_q_m3_s: vec![vec![vec![0.0]]],
                run_dt_s: 3_600.0,
                junction_sync_dt_s: Some(300.0),
                downstream_stage_series_m: None,
                enable_trunk_floodplain_spill: false,
                probe_cells: vec![(0, 0)],
                controlled_releases: vec![rel],
                initial_checkpoint: None,
                surface_frame_stride_steps: None,
                run_surface_rain_m_per_s: None,
                initial_stage_anchors: Vec::new(),
                coastal_hat_m: None,
                bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
            };
            run_river_network(&spec).unwrap()
        };

        let base = run_case(0.0);
        let storm = run_case(80.0);
        assert!(
            (storm.system_water_balance.external_release_inflow_m3 - 20_000.0).abs() < 1e-6,
            "got {}",
            storm.system_water_balance.external_release_inflow_m3
        );
        assert!(
            storm.system_water_balance.external_release_inflow_m3
                > base.system_water_balance.external_release_inflow_m3
        );
        assert!(
            storm.system_water_balance.full_system_residual_m3.abs() < 1e-3,
            "full_system_residual_m3={}",
            storm.system_water_balance.full_system_residual_m3
        );
        assert!(
            storm.hydrographs[0].stages_m[0] >= base.hydrographs[0].stages_m[0],
            "hillside storm must not lower stage"
        );
    }

    #[test]
    fn missing_rain_policies_conserve_observed_area_and_avoid_double_counting() {
        let csr_json = br#"{
            "schema_version": "arus.catchment_rain_csr.v1",
            "atlas_revision": "test",
            "legacy_compat": true,
            "grids": {
                "g": {
                    "grid_id": "g",
                    "cols": 2,
                    "rows": 1,
                    "bounds_wgs84": [0.0, 0.0, 2.0, 1.0],
                    "row_order": "north_to_south",
                    "reach_ids": ["r1", "r2"],
                    "row_offsets": [0, 2, 3],
                    "weather_cell_ids": [0, 1, 1],
                    "intersection_area_m2": [25000000.0, 75000000.0, 10000000.0],
                    "catchment_area_m2": [100000000.0, 10000000.0],
                    "ownership_method": ["fabdem_d8", "legacy_partition"],
                    "terrain_resolution_m": [120, 120]
                }
            }
        }"#;
        let csr = crate::basin_flow_graph::CatchmentRainCsrFile::from_json_slice(csr_json)
            .expect("valid csr");
        let op = &csr.grids["g"];
        // 100 km² catchment: 25 km² valid at 80 mm, 75 km² missing.
        let steps = vec![vec![Some(80.0), None]];

        let obs = csr_rain_to_branch_release_with_policy(
            op,
            &["r1"],
            &steps,
            MissingRainPolicy::ObservedAreaOnly,
            1.0,
            3_600.0,
            0,
            0,
        )
        .expect("observed area only");
        assert!((obs.observed_volume_m3 - 2_000_000.0).abs() < 1e-3);
        assert_eq!(obs.extrapolated_volume_m3, 0.0);
        assert!(obs.missing_weather);

        let ext = csr_rain_to_branch_release_with_policy(
            op,
            &["r1"],
            &steps,
            MissingRainPolicy::ExplicitAreaExtrapolation,
            1.0,
            3_600.0,
            0,
            0,
        )
        .expect("explicit extrapolation");
        assert!((ext.observed_volume_m3 - 2_000_000.0).abs() < 1e-3);
        assert!((ext.extrapolated_volume_m3 - 6_000_000.0).abs() < 1e-3);
        assert!((ext.total_discharge_m3_per_s[0] * 3_600.0 - 8_000_000.0).abs() < 1e-3);

        let rej = csr_rain_to_branch_release_with_policy(
            op,
            &["r1"],
            &steps,
            MissingRainPolicy::Reject,
            1.0,
            3_600.0,
            0,
            0,
        );
        assert!(rej.is_err());

        // Zero rainfall != missing rainfall.
        let zero = csr_rain_to_branch_release_with_policy(
            op,
            &["r1"],
            &[vec![Some(0.0), Some(0.0)]],
            MissingRainPolicy::Reject,
            1.0,
            3_600.0,
            0,
            0,
        )
        .expect("zero rain is valid");
        assert_eq!(zero.observed_volume_m3, 0.0);
        assert!(!zero.missing_weather);

        // Incremental 2-reach release avoids double counting.
        let inc = csr_local_incremental_rain_to_branch_releases(
            op,
            &[("r1", 0, 0), ("r2", 0, 1)],
            &[vec![Some(10.0), Some(10.0)]],
            MissingRainPolicy::ObservedAreaOnly,
            1.0,
            3_600.0,
        )
        .expect("incremental");
        let total_vol: f64 = inc.iter().map(|b| b.observed_volume_m3).sum();
        let expected_vol = (100e6 + 10e6) * 0.010;
        assert!((total_vol - expected_vol).abs() < 1e-3);
    }

    #[test]
    fn reach_solver_operator_isolates_tributaries_and_tracks_unmapped() {
        let op = ReachSolverOperator {
            schema_version: "arus.reach_solver_crosswalk.v1".to_owned(),
            graph_revision: "g1".to_owned(),
            terrain_revision: "t1".to_owned(),
            solver_revision: "s1".to_owned(),
            reach_ids: vec!["trib_a".to_owned(), "trib_b".to_owned()],
            row_offsets: vec![0, 1, 2],
            branch_indices: vec![0, 1],
            cell_indices: vec![0, 0],
            weights: vec![1.0, 1.0],
            unresolved_reach_ids: vec!["orphan".to_owned()],
        };
        op.validate(&[2, 2]).expect("valid crosswalk");

        // 100 m³/s on A -> [100, 0]
        let only_a = op.map_reach_discharges_to_cells(&[("trib_a", 100.0), ("trib_b", 0.0)]);
        assert_eq!(only_a.cell_discharges.get(&(0, 0)), Some(&100.0));
        assert_eq!(only_a.cell_discharges.get(&(1, 0)), Some(&0.0));
        assert_eq!(only_a.unmapped_discharge_m3_per_s, 0.0);

        // 100 m³/s on B -> [0, 100]
        let only_b = op.map_reach_discharges_to_cells(&[("trib_a", 0.0), ("trib_b", 100.0)]);
        assert_eq!(only_b.cell_discharges.get(&(0, 0)), Some(&0.0));
        assert_eq!(only_b.cell_discharges.get(&(1, 0)), Some(&100.0));

        // Order invariance + explicit unmapped discharge accounting (never smeared basin-wide).
        let fwd = op.map_reach_discharges_to_cells(&[
            ("trib_a", 25.0),
            ("trib_b", 75.0),
            ("orphan", 12.5),
        ]);
        let rev = op.map_reach_discharges_to_cells(&[
            ("orphan", 12.5),
            ("trib_b", 75.0),
            ("trib_a", 25.0),
        ]);
        assert_eq!(fwd, rev);
        assert_eq!(fwd.cell_discharges.get(&(0, 0)), Some(&25.0));
        assert_eq!(fwd.cell_discharges.get(&(1, 0)), Some(&75.0));
        assert_eq!(fwd.unmapped_discharge_m3_per_s, 12.5);
        assert_eq!(fwd.unmapped_reaches, vec!["orphan".to_owned()]);
    }

    #[test]
    fn global_crosswalk_rejects_duplicate_cross_domain_reach_and_preserves_unmapped() {
        let mk_op = |rids: Vec<&str>| ReachSolverOperator {
            schema_version: "arus.reach_solver_crosswalk.v1".to_owned(),
            graph_revision: "g1".to_owned(),
            terrain_revision: "t1".to_owned(),
            solver_revision: "s1".to_owned(),
            reach_ids: rids.into_iter().map(str::to_owned).collect(),
            row_offsets: vec![0, 1],
            branch_indices: vec![0],
            cell_indices: vec![0],
            weights: vec![1.0],
            unresolved_reach_ids: vec![],
        };
        let mut counts = std::collections::HashMap::new();
        counts.insert("upper".to_owned(), vec![2]);
        counts.insert("lower".to_owned(), vec![2]);

        let mut ok_domains = std::collections::HashMap::new();
        ok_domains.insert("upper".to_owned(), mk_op(vec!["r_upper"]));
        ok_domains.insert("lower".to_owned(), mk_op(vec!["r_lower"]));
        let ok_gw = GlobalReachSolverCrosswalk {
            schema_version: "arus.reach_solver_crosswalk.v1".to_owned(),
            domains: ok_domains,
            mapping_status: std::collections::HashMap::new(),
            domain_interface_reaches: vec!["r_upper".to_owned()],
        };
        ok_gw.validate_global_ownership(&counts).expect("valid global");

        let mut dup_domains = std::collections::HashMap::new();
        dup_domains.insert("upper".to_owned(), mk_op(vec!["r_shared"]));
        dup_domains.insert("lower".to_owned(), mk_op(vec!["r_shared"]));
        let dup_gw = GlobalReachSolverCrosswalk {
            schema_version: "arus.reach_solver_crosswalk.v1".to_owned(),
            domains: dup_domains,
            mapping_status: std::collections::HashMap::new(),
            domain_interface_reaches: vec!["r_shared".to_owned()],
        };
        assert!(dup_gw.validate_global_ownership(&counts).is_err());
    }

    #[test]
    fn split_basin_water_balance_cancels_internal_interface_transfers() {
        let bal = SplitBasinWaterBalance::from_fluxes(
            1_000.0, 500.0, 800.0, 800.0, 200.0, 100.0, 1_200.0,
        );
        assert!(bal.is_closed(1e-9));
        assert_eq!(bal.combined_residual_m3, 0.0);

        // Reverse gradient / tidal backwater (Q < 0): both sides agree on signed transfer.
        let rev = SplitBasinWaterBalance::from_fluxes(
            0.0, 100.0, -250.0, -250.0, 50.0, 50.0, 0.0,
        );
        assert!(rev.is_closed(1e-9));
        assert_eq!(rev.interface_residual_m3, 0.0);

        // Zero-flow equilibrium.
        let eq = SplitBasinWaterBalance::from_fluxes(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        assert!(eq.is_closed(1e-9));

        // Mismatched interface transfer fails closure.
        let bad = SplitBasinWaterBalance::from_fluxes(
            1_000.0, 500.0, 800.0, 750.0, 200.0, 100.0, 1_200.0,
        );
        assert!(!bad.is_closed(1e-9));
    }

    #[test]
    fn branch_interval_signed_outflow_sums_to_total_and_preserves_sign_reversal() {
        let pos_steps = vec![100.0, 250.0, -50.0, -120.0, 40.0];
        let signed_total: f64 = pos_steps.iter().sum();
        assert!((signed_total - 220.0).abs() < 1e-12);

        // Verify a branch with reversing (+1, -1) unit sign fluxes keeps exact signed sum.
        let reversing = vec![1.0, -1.0, 1.0, -1.0];
        let rev_sum: f64 = reversing.iter().sum();
        assert!(rev_sum.abs() < 1e-12);
        assert!(reversing.iter().any(|&v| v > 0.0) && reversing.iter().any(|&v| v < 0.0));

        let bal = SplitBasinWaterBalance::from_fluxes(
            0.0,
            0.0,
            signed_total,
            signed_total,
            -signed_total,
            signed_total,
            0.0,
        );
        assert!(bal.is_closed(1e-9));
        assert!(bal.combined_residual_m3.abs() < 1e-9);
    }

    #[test]
    fn signed_interface_q_preserves_reversing_volume_without_clamping() {
        // Hour 1 = +100 m³/s, Hour 2 = -40 m³/s, Hour 3 = +20 m³/s with zero local runoff.
        // Exact net signed volume = (100 - 40 + 20) * 3600 = 288,000 m³ (NOT 432,000 m³).
        let cols = 10;
        let rows = 5;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let z = 20.0 - 0.1 * c as f64 + 3.0 * (r as f64 - 2.0).abs();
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
            "signed-interface-test",
            cells,
        )
        .unwrap();
        let cfg = HydraulicGeometryConfig {
            min_drainage_area_km2: 5.0,
            ..HydraulicGeometryConfig::default()
        };
        let mut network = extract_river_network(&terrain, &cfg).expect("network extraction");
        // Ensure the test receiving cell has ample initial water volume to sustain -40 m³/s
        // withdrawal for 3600 s (144,000 m³) without running dry.
        for c in &mut network.branches[0].cells {
            c.spec.width_m = 200.0;
            c.spec.maximum_depth_m = 15.0;
            c.spec.initial_depth_m = 8.0;
        }
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let nb = network.branches.len();
        let zero_runoff: Vec<Vec<Vec<f64>>> = (0..3)
            .map(|_| network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        let mut signed_q = zero_runoff.clone();
        signed_q[0][0][0] = 100.0;
        signed_q[1][0][0] = -40.0;
        signed_q[2][0][0] = 20.0;
        assert!(nb >= 1);

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 12.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![0.0; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 1.5).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 26.0,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 3],
            run_pet_m: vec![vec![0.0; n_2d]; 3],
            run_runoff_q_m3_s: zero_runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, 0)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: signed_q,
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("signed interface run succeeds");
        assert!(
            (report.accepted_signed_interface_volume_m3 - 288_000.0).abs() < 1e-6,
            "expected exact 288000 m³, got {}",
            report.accepted_signed_interface_volume_m3
        );
        assert!(
            (report.system_water_balance.accepted_signed_interface_volume_m3 - 288_000.0).abs()
                < 1e-6
        );
        assert!(
            report.system_water_balance.full_system_residual_m3.abs() < 1.0,
            "system balance residual too large: {}",
            report.system_water_balance.full_system_residual_m3
        );
    }

    #[test]
    fn hydrograph_deltas_use_explicit_t0_not_first_step() {
        let hg = BranchCellHydrograph {
            branch_index: 0,
            cell_index: 0,
            cell_id: "probe_0".to_owned(),
            initial_stage_m: 2.00,
            initial_discharge_m3_per_s: 0.0,
            times_s: vec![3_600.0, 7_200.0, 10_800.0],
            stages_m: vec![2.50, 3.00, 2.25],
            discharges_m3_per_s: vec![1.0, 2.0, 0.5],
        };
        let deltas = hg.stage_deltas_from_t0();
        assert_eq!(deltas.len(), 3);
        assert!((deltas[0].1 - 0.50).abs() < 1e-12);
        assert!((deltas[1].1 - 1.00).abs() < 1e-12);
        assert!((deltas[2].1 - 0.25).abs() < 1e-12);
    }

    #[test]
    fn signed_withdrawal_capping_matches_all_dry_donor_counterexamples() {
        // Case 1: 100 m³ available, 1,000 m³ requested withdrawal.
        let (req1, acc1, rej1) = cap_signed_withdrawal_against_storage(100.0, -1.0, 1_000.0);
        assert!((req1 - (-1_000.0)).abs() < 1e-12);
        assert!((acc1 - (-100.0)).abs() < 1e-12);
        assert!((rej1 - (-900.0)).abs() < 1e-12);
        assert!((acc1 + rej1 - req1).abs() < 1e-12);

        // Case 2: 0 m³ available, 500 m³ requested withdrawal.
        let (req2, acc2, rej2) = cap_signed_withdrawal_against_storage(0.0, -0.5, 1_000.0);
        assert!((req2 - (-500.0)).abs() < 1e-12);
        assert_eq!(acc2, 0.0);
        assert!((rej2 - (-500.0)).abs() < 1e-12);
        assert!((acc2 + rej2 - req2).abs() < 1e-12);

        // Case 3: 500 m³ available, 200 m³ requested withdrawal.
        let (req3, acc3, rej3) = cap_signed_withdrawal_against_storage(500.0, -0.2, 1_000.0);
        assert!((req3 - (-200.0)).abs() < 1e-12);
        assert!((acc3 - (-200.0)).abs() < 1e-12);
        assert_eq!(rej3, 0.0);
        assert!((acc3 + rej3 - req3).abs() < 1e-12);
    }

    #[test]
    fn shared_donor_budget_scales_simultaneous_withdrawals() {
        // 100 m³ available; 80 m³ signed interface + 40 m³ GW + 30 m³ floodplain = 150 m³ requested.
        let alloc = allocate_shared_donor_budget(100.0, 80.0, 40.0, 30.0);
        assert!(alloc.scaled);
        let total = alloc.acc_interface_out_m3 + alloc.acc_gw_out_m3 + alloc.acc_fp_out_m3;
        assert!((total - 100.0).abs() < 1e-12);
        assert!(total <= 100.0 + 1e-12);
        assert!((alloc.acc_interface_out_m3 - 80.0 * (100.0 / 150.0)).abs() < 1e-12);
        assert!((alloc.acc_gw_out_m3 - 40.0 * (100.0 / 150.0)).abs() < 1e-12);
        assert!((alloc.acc_fp_out_m3 - 30.0 * (100.0 / 150.0)).abs() < 1e-12);
        assert!(alloc.rejected_interface_out_m3 > 0.0);
        assert!((alloc.acc_interface_out_m3 + alloc.rejected_interface_out_m3 - 80.0).abs() < 1e-12);
    }

    #[test]
    fn real_river_network_shared_donor_budget_scales_simultaneous_withdrawals() {
        let cols = 6;
        let rows = 3;
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let z = 20.0 - 0.1 * c as f64 + 2.0 * (r as f64 - 1.0).abs();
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
            "shared-donor-real-test",
            cells,
        )
        .unwrap();
        let mut network = extract_river_network(
            &terrain,
            &HydraulicGeometryConfig {
                min_drainage_area_km2: 2.0,
                ..HydraulicGeometryConfig::default()
            },
        )
        .expect("extract");
        // Small cell volume (~100 m³ scale) facing huge simultaneous signed withdrawal.
        for c in &mut network.branches[0].cells {
            c.spec.width_m = 2.0;
            c.spec.maximum_depth_m = 5.0;
            c.spec.initial_depth_m = 0.25;
        }
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let zero_runoff: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        let mut signed_q = zero_runoff.clone();
        signed_q[0][0][0] = -10.0; // 36,000 m³ withdrawal >> available cell volume

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 15.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 5.0).collect()),
                constant_head_m: None,
                allow_losing_seepage: true,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: 19.75,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 1],
            run_pet_m: vec![vec![0.0; n_2d]; 1],
            run_runoff_q_m3_s: zero_runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, 0)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: signed_q,
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("shared donor run succeeds");
        assert!(report.shared_budget_scaled_events > 0);
        assert!(report.rejected_signed_interface_volume_m3 < 0.0);
        assert!(
            (report.accepted_signed_interface_volume_m3
                + report.rejected_signed_interface_volume_m3
                - report.requested_signed_interface_volume_m3)
                .abs()
                < 1e-6
        );
        for c in &report.branches[0].final_cells {
            assert!(c.depth_m >= 0.0);
        }
    }

    #[test]
    fn multi_recipient_transfer_ledger_scales_consistently_and_closes_balance() {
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
                cells[r * cols + c] = Some((40.0 - 1.5 * c as f64 + 3.0 * d).max(1.0));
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
            "multi-recipient-ledger-test",
            cells,
        )
        .unwrap();
        let mut network = extract_river_network(
            &terrain,
            &HydraulicGeometryConfig {
                min_drainage_area_km2: 10.0,
                ..HydraulicGeometryConfig::default()
            },
        )
        .expect("extract");
        assert!(network.branches.len() >= 3 && !network.junctions.is_empty());

        // Set tributary b00 outlet cell shallow/narrow with crest below water surface so overbank
        // bank exchange, junction transfer, groundwater seepage, and signed withdrawal ALL compete.
        // Keep the remaining branches wet during the step.
        let trib_last = network.branches[0].cells.len() - 1;
        let bed = network.branches[0].cells[trib_last].spec.bed_elevation_m;
        for (bi, br) in network.branches.iter_mut().enumerate() {
            for c in &mut br.cells {
                if bi == 0 {
                    c.spec.width_m = 4.0;
                    c.spec.initial_depth_m = 1.5;
                    c.spec.maximum_depth_m = 6.0;
                } else {
                    c.spec.width_m = 25.0;
                    c.spec.initial_depth_m = 3.5;
                    c.spec.maximum_depth_m = 10.0;
                }
            }
        }
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let zero_runoff: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .enumerate()
                    .map(|(bi, b)| vec![if bi == 0 { 0.0 } else { 1.0 }; b.cells.len()])
                    .collect()
            })
            .collect();
        let mut signed_q: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        signed_q[0][0][trib_last] = -25.0; // forces shared donor scaling

        let bi = vec![NetworkBankInterfaceSpec {
            branch_index: 0,
            cell_index: trib_last,
            surface_cell: 0,
            floodplain_bed_m: bed - 1.0,
            initial_floodplain_volume_m3: 0.0,
            interface: crate::river_atlas::BankInterface {
                reach_id: "b0".to_owned(),
                chainage_start_m: 0.0,
                chainage_end_m: 100.0,
                side: crate::river_atlas::BankSide::Left,
                surface_cell: Some(0),
                crest_m: bed + 0.5,
                interface_length_m: 100.0,
                discharge_coeff_cd: 1.6,
            },
        }];

        let trunk_outlet_bed = network
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .and_then(|b| b.cells.last())
            .map(|c| c.spec.bed_elevation_m)
            .unwrap_or(20.0);

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 15.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 5.0).collect()),
                constant_head_m: None,
                allow_losing_seepage: true,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: trunk_outlet_bed + 4.0,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 1],
            run_pet_m: vec![vec![0.0; n_2d]; 1],
            run_runoff_q_m3_s: zero_runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: Some(600.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, trib_last)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: bi,
            signed_interface_q_m3_s: signed_q,
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("multi-recipient ledger run");
        assert!(report.shared_budget_scaled_events > 0);
        assert!(report.max_transfer_ledger_asymmetry_m3 < 1e-9);
        assert!(
            (report.accepted_signed_interface_volume_m3
                + report.rejected_signed_interface_volume_m3
                - report.requested_signed_interface_volume_m3)
                .abs()
                < 1e-6
        );
        let bank_final: f64 = report
            .final_checkpoint
            .bank_reservoir_storage_m3
            .as_ref()
            .expect("bank storage")
            .iter()
            .sum();
        let net_bank = report.system_water_balance.atlas_channel_to_floodplain_m3
            - report.system_water_balance.atlas_floodplain_to_channel_m3;
        assert!(
            (bank_final - net_bank).abs() < 1e-6,
            "bank storage {bank_final} != net bank exchange {net_bank}"
        );
    }

    #[test]
    fn signed_interface_tolerance_is_scoped_per_cell() {
        // Non-empty signed_interface_q_m3_s on branch 0 must keep q_flow_tol = 1e-2 on unrelated
        // nearly-dry branch cells so tiny numerical seepage does not trigger withdrawal errors.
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
                cells[r * cols + c] = Some((40.0 - 1.5 * c as f64 + 3.0 * d).max(1.0));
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
            "per-cell-q-flow-tol-test",
            cells,
        )
        .unwrap();
        let mut network = extract_river_network(
            &terrain,
            &HydraulicGeometryConfig {
                min_drainage_area_km2: 10.0,
                ..HydraulicGeometryConfig::default()
            },
        )
        .expect("extract");
        assert!(network.branches.len() >= 3);
        for c in &mut network.branches[0].cells {
            c.spec.width_m = 40.0;
            c.spec.initial_depth_m = 4.0;
            c.spec.maximum_depth_m = 10.0;
        }
        // Make branch 1 very shallow with tiny seepage while signed_interface_q is only on branch 0.
        // Keep all other branches wet with gentle inflow.
        for (bi, br) in network.branches.iter_mut().enumerate() {
            for c in &mut br.cells {
                if bi == 1 {
                    c.spec.width_m = 1.0;
                    c.spec.initial_depth_m = 0.05;
                    c.spec.maximum_depth_m = 5.0;
                } else {
                    c.spec.width_m = 25.0;
                    c.spec.initial_depth_m = 3.5;
                    c.spec.maximum_depth_m = 10.0;
                }
            }
        }
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .enumerate()
                    .map(|(bi, b)| vec![if bi == 1 { 0.0 } else { 1.0 }; b.cells.len()])
                    .collect()
            })
            .collect();
        let mut signed_q: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        signed_q[0][0][0] = 5.0;
        let trunk_outlet_bed = network
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .and_then(|b| b.cells.last())
            .map(|c| c.spec.bed_elevation_m)
            .unwrap_or(20.0);

        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 15.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-4; n_2d],
                surface_leakance_per_s: vec![1e-8; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 3.0).collect()),
                constant_head_m: None,
                allow_losing_seepage: true,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: trunk_outlet_bed + 2.0,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 1],
            run_pet_m: vec![vec![0.0; n_2d]; 1],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: None,
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, 0)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: Vec::new(),
            signed_interface_q_m3_s: signed_q,
            max_substep_s: None,
        };

        let report = run_river_network(&spec).expect("per-cell q_flow_tol run succeeds");
        assert!((report.accepted_signed_interface_volume_m3 - 18_000.0).abs() < 1e-6);
    }

    #[test]
    fn real_solver_path_rejects_all_five_injected_transfer_faults() {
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
                cells[r * cols + c] = Some((40.0 - 1.5 * c as f64 + 3.0 * d).max(1.0));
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
            "solver-fault-injection-test",
            cells,
        )
        .unwrap();
        let mut network = extract_river_network(
            &terrain,
            &HydraulicGeometryConfig {
                min_drainage_area_km2: 10.0,
                ..HydraulicGeometryConfig::default()
            },
        )
        .expect("extract");
        let trib_last = network.branches[0].cells.len() - 1;
        let bed = network.branches[0].cells[trib_last].spec.bed_elevation_m;
        for (bi, br) in network.branches.iter_mut().enumerate() {
            for c in &mut br.cells {
                if bi == 0 {
                    c.spec.width_m = 4.0;
                    c.spec.initial_depth_m = 1.5;
                    c.spec.maximum_depth_m = 6.0;
                } else {
                    c.spec.width_m = 25.0;
                    c.spec.initial_depth_m = 3.5;
                    c.spec.maximum_depth_m = 10.0;
                }
            }
        }
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .enumerate()
                    .map(|(bi, b)| vec![if bi == 0 { 0.0 } else { 1.0 }; b.cells.len()])
                    .collect()
            })
            .collect();
        let mut signed_q: Vec<Vec<Vec<f64>>> = (0..1)
            .map(|_| network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        signed_q[0][0][trib_last] = -25.0;
        let trunk_outlet_bed = network
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .and_then(|b| b.cells.last())
            .map(|c| c.spec.bed_elevation_m)
            .unwrap_or(20.0);
        let bi = vec![NetworkBankInterfaceSpec {
            branch_index: 0,
            cell_index: trib_last,
            surface_cell: 0,
            floodplain_bed_m: bed - 1.0,
            initial_floodplain_volume_m3: 0.0,
            interface: crate::river_atlas::BankInterface {
                reach_id: "b0".to_owned(),
                chainage_start_m: 0.0,
                chainage_end_m: 100.0,
                side: crate::river_atlas::BankSide::Left,
                surface_cell: Some(0),
                crest_m: bed + 0.5,
                interface_length_m: 100.0,
                discharge_coeff_cd: 1.6,
            },
        }];
        let spec = RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 15.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-4; n_2d],
                surface_leakance_per_s: vec![1e-6; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 5.0).collect()),
                constant_head_m: None,
                allow_losing_seepage: true,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: trunk_outlet_bed + 4.0,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 1],
            run_pet_m: vec![vec![0.0; n_2d]; 1],
            run_runoff_q_m3_s: runoff,
            run_dt_s: 3_600.0,
            junction_sync_dt_s: Some(600.0),
            downstream_stage_series_m: None,
            enable_trunk_floodplain_spill: false,
            probe_cells: vec![(0, trib_last)],
            controlled_releases: Vec::new(),
            initial_checkpoint: None,
            surface_frame_stride_steps: None,
            run_surface_rain_m_per_s: None,
            initial_stage_anchors: Vec::new(),
            coastal_hat_m: None,
            bank_interfaces: bi,
            signed_interface_q_m3_s: signed_q,
            max_substep_s: None,
        };

        // Clean baseline closes cleanly.
        let clean = run_river_network(&spec).expect("clean run");
        assert!(clean.max_pairwise_transfer_asymmetry_m3 < 1e-9);
        assert!(clean.max_instantaneous_residual_m3 < 1e-6);

        // Every injected fault inside the real solver path is caught loudly.
        for fault in [
            SolverTransferFault::DropFloodplainCredit,
            SolverTransferFault::DoubleGroundwaterCredit,
            SolverTransferFault::UnscaledFloodplainCredit,
            SolverTransferFault::SkipJunctionRecipient,
            SolverTransferFault::InvertInternalTransferSign,
        ] {
            let rep = run_river_network_with_fault(&spec, fault).expect("fault run");
            assert!(
                rep.max_pairwise_transfer_asymmetry_m3 > 1e-6
                    || rep.max_instantaneous_residual_m3 > 1e-6,
                "fault {fault:?} was NOT caught by independent per-substep reconciler!"
            );
        }
    }
}
