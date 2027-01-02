//! Datum-invariant relative-stage assimilation with hydraulic network localization
//! and strict telemetry quality control.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use arus_model_api::{ModelError, Result};
use serde::{Deserialize, Serialize};

use crate::forecast_runner::{ForecastCheckpoint, compute_checkpoint_sha256};
use crate::reach_extract::ExtractedRiverNetwork;

/// Quality-control thresholds applied to raw gauge stage observations before assimilation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryQcConfig {
    /// Maximum physically plausible stage rate of change (`m/hr`).
    pub max_rate_m_per_hr: f64,
    /// Minimum consecutive identical readings flagged as a stuck flatline sensor.
    pub flatline_min_samples: usize,
    /// Step discontinuity threshold (`m`) flagged as a datum reset when preceded/followed by a shift.
    pub datum_reset_step_m: f64,
}

impl Default for TelemetryQcConfig {
    fn default() -> Self {
        Self {
            max_rate_m_per_hr: 3.0,
            flatline_min_samples: 4,
            datum_reset_step_m: 1.5,
        }
    }
}

/// Reason an observation was rejected by telemetry quality control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryQcReason {
    NonFinite,
    NonMonotonicTimestamp,
    RateSpike,
    FlatlineStuck,
    DatumResetStep,
}

/// Reason an entire gauge constraint was rejected before assimilation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintRejectionReason {
    InsufficientAcceptedObservations,
    InsufficientSpan,
    StaleEndpoint,
    OutsideModelTrajectorySupport,
    NonFiniteModelStage,
    InvalidGaugeLocation,
}

/// Deterministic multi-gauge assimilation method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssimilationMethod {
    /// Zero update, identity passthrough.
    #[serde(alias = "A0")]
    NoAssimilation,
    /// Independent cumulative scalar sequential update.
    #[serde(alias = "A1")]
    IndependentScalarSequential,
    /// Simultaneous normalized multi-gauge correction (default).
    #[default]
    #[serde(alias = "A2")]
    NormalizedMultiGauge,
    /// Per-cell nearest hydraulically connected accepted gauge.
    #[serde(alias = "A3")]
    NearestEligibleGauge,
    /// Distance-weighted normalized average attenuated by maximum gauge weight.
    #[serde(alias = "A4")]
    DistanceWeightedNormalized,
    /// Hydraulic wave travel-time Gaussian localization with normalized multi-gauge combination.
    #[serde(alias = "A5")]
    HydraulicTravelTime,
    /// Travel-time (or distance) multi-gauge correction scaled to respect a total storage budget.
    #[serde(alias = "A6")]
    StorageBudgetConstrained,
    /// Regularized graph least-squares over the active localized hydraulic subgraph.
    #[serde(alias = "A7")]
    RegularizedGraphLeastSquares,
}

/// Single timestamped stage point used for model trajectories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimedStage {
    pub time_s: f64,
    pub stage_m: f64,
}

/// Single raw stage observation at one gauge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageObservation {
    pub time_s: f64,
    pub stage_m: f64,
}

/// QC decision for one raw stage observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryQcFlag {
    pub index: usize,
    pub time_s: f64,
    pub accepted: bool,
    #[serde(default)]
    pub reason: Option<TelemetryQcReason>,
}

/// Evaluates telemetry QC flags for a chronologically ordered gauge stage series.
pub fn qc_stage_series(
    observations: &[StageObservation],
    cfg: &TelemetryQcConfig,
) -> Vec<TelemetryQcFlag> {
    let n = observations.len();
    let mut flags: Vec<TelemetryQcFlag> = observations
        .iter()
        .enumerate()
        .map(|(i, o)| TelemetryQcFlag {
            index: i,
            time_s: o.time_s,
            accepted: o.stage_m.is_finite() && o.time_s.is_finite(),
            reason: if o.stage_m.is_finite() && o.time_s.is_finite() {
                None
            } else {
                Some(TelemetryQcReason::NonFinite)
            },
        })
        .collect();

    // Reject non-monotonic timestamps before flatline or rate checks.
    let mut prev_monotonic_t: Option<f64> = None;
    for (i, o) in observations.iter().enumerate() {
        if !flags[i].accepted {
            continue;
        }
        if let Some(pt) = prev_monotonic_t
            && o.time_s <= pt
        {
            flags[i].accepted = false;
            flags[i].reason = Some(TelemetryQcReason::NonMonotonicTimestamp);
            continue;
        }
        prev_monotonic_t = Some(o.time_s);
    }

    // Flag flatline stuck sensors (runs of >= flatline_min_samples identical accepted readings).
    if cfg.flatline_min_samples >= 2 {
        let mut run_indices: Vec<usize> = Vec::new();
        for i in 0..n {
            if !flags[i].accepted {
                continue;
            }
            if let Some(&last_idx) = run_indices.last() {
                if (observations[i].stage_m - observations[last_idx].stage_m).abs() <= 1e-12 {
                    run_indices.push(i);
                } else {
                    if run_indices.len() >= cfg.flatline_min_samples {
                        for &ri in &run_indices {
                            flags[ri].accepted = false;
                            flags[ri].reason = Some(TelemetryQcReason::FlatlineStuck);
                        }
                    }
                    run_indices.clear();
                    run_indices.push(i);
                }
            } else {
                run_indices.push(i);
            }
        }
        if run_indices.len() >= cfg.flatline_min_samples {
            for &ri in &run_indices {
                flags[ri].accepted = false;
                flags[ri].reason = Some(TelemetryQcReason::FlatlineStuck);
            }
        }
    }

    // Flag rate-of-change spikes and datum-reset step discontinuities.
    let mut prev_accepted: Option<usize> = None;
    for i in 0..n {
        if !flags[i].accepted {
            continue;
        }
        if let Some(p) = prev_accepted {
            let dt_hr = (observations[i].time_s - observations[p].time_s) / 3_600.0;
            let dh = observations[i].stage_m - observations[p].stage_m;
            if dt_hr > 0.0 {
                let rate = (dh / dt_hr).abs();
                if dh.abs() >= cfg.datum_reset_step_m {
                    let next_stays = (i + 1 < n)
                        && flags[i + 1].accepted
                        && (observations[i + 1].stage_m - observations[i].stage_m).abs()
                            < 0.25 * dh.abs();
                    if next_stays {
                        flags[i].accepted = false;
                        flags[i].reason = Some(TelemetryQcReason::DatumResetStep);
                        continue;
                    }
                }
                if rate > cfg.max_rate_m_per_hr {
                    flags[i].accepted = false;
                    flags[i].reason = Some(TelemetryQcReason::RateSpike);
                    continue;
                }
            }
        }
        prev_accepted = Some(i);
    }

    flags
}

const GRAVITY_M_PER_S2: f64 = 9.80665;
const DRY_CELERITY_FLOOR_M_PER_S: f64 = 0.25;
const DEFAULT_TRAVEL_TIME_SCALE_S: f64 = 3_600.0;

#[derive(Debug, Clone, Copy)]
struct HeapEntry {
    cost: f64,
    node: (usize, usize),
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cost.to_bits() == other.cost.to_bits() && self.node == other.node
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}

fn build_network_adjacency(
    network: &ExtractedRiverNetwork,
) -> BTreeMap<(usize, usize), Vec<((usize, usize), f64)>> {
    let mut adj: BTreeMap<(usize, usize), Vec<((usize, usize), f64)>> = BTreeMap::new();
    for (b_idx, br) in network.branches.iter().enumerate() {
        for c_idx in 0..br.cells.len() {
            if c_idx + 1 < br.cells.len() {
                let d = 0.5
                    * (br.cells[c_idx].spec.length_m.max(0.0)
                        + br.cells[c_idx + 1].spec.length_m.max(0.0));
                adj.entry((b_idx, c_idx))
                    .or_default()
                    .push(((b_idx, c_idx + 1), d));
                adj.entry((b_idx, c_idx + 1))
                    .or_default()
                    .push(((b_idx, c_idx), d));
            }
        }
        if let (Some(parent_b), Some(conf_c)) = (br.downstream_branch, br.confluence_cell)
            && !br.cells.is_empty()
            && let Some(p_br) = network.branches.get(parent_b)
            && conf_c < p_br.cells.len()
        {
            let trib_c = br.cells.len() - 1;
            let d = 0.5
                * (br.cells[trib_c].spec.length_m.max(0.0)
                    + p_br.cells[conf_c].spec.length_m.max(0.0));
            adj.entry((b_idx, trib_c))
                .or_default()
                .push(((parent_b, conf_c), d));
            adj.entry((parent_b, conf_c))
                .or_default()
                .push(((b_idx, trib_c), d));
        }
    }
    adj
}

fn run_dijkstra(
    adj: &BTreeMap<(usize, usize), Vec<((usize, usize), f64)>>,
    start: (usize, usize),
    cutoff: f64,
) -> BTreeMap<(usize, usize), f64> {
    let mut dist: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    dist.insert(start, 0.0);
    let mut heap: BinaryHeap<HeapEntry> = BinaryHeap::new();
    heap.push(HeapEntry {
        cost: 0.0,
        node: start,
    });
    while let Some(HeapEntry {
        cost: d_cur,
        node,
    }) = heap.pop()
    {
        if d_cur > *dist.get(&node).unwrap_or(&f64::INFINITY) {
            continue;
        }
        if let Some(nbrs) = adj.get(&node) {
            for &(nxt, w) in nbrs {
                let d_nxt = d_cur + w;
                if d_nxt <= cutoff && d_nxt + 1e-12 < *dist.get(&nxt).unwrap_or(&f64::INFINITY) {
                    dist.insert(nxt, d_nxt);
                    heap.push(HeapEntry {
                        cost: d_nxt,
                        node: nxt,
                    });
                }
            }
        }
    }
    dist
}

/// Computes hydraulic path distances (in metres) from `(anchor_branch, anchor_cell)` across
/// connected edges of `network` only (never Euclidean distance).
///
/// Disconnected components and nodes beyond `cutoff_m` are omitted from the returned map.
pub fn hydraulic_network_distances(
    network: &ExtractedRiverNetwork,
    anchor_branch: usize,
    anchor_cell: usize,
    cutoff_m: f64,
) -> BTreeMap<(usize, usize), f64> {
    let Some(anchor_br) = network.branches.get(anchor_branch) else {
        return BTreeMap::new();
    };
    if anchor_cell >= anchor_br.cells.len() || cutoff_m < 0.0 {
        return BTreeMap::new();
    }
    let adj = build_network_adjacency(network);
    run_dijkstra(&adj, (anchor_branch, anchor_cell), cutoff_m)
}

/// Computes hydraulic wave travel times (in seconds) from `(anchor_branch, anchor_cell)` across
/// connected edges of `network` only.
///
/// Edge travel time uses `L_e / (|u_e| + c_e)` with `c_e = sqrt(g * A_e / T_e)` and a safe floor
/// for dry cells. Disconnected components and nodes beyond `cutoff_s` are omitted.
pub fn hydraulic_network_travel_times(
    network: &ExtractedRiverNetwork,
    branch_volumes_m3: &[Vec<f64>],
    branch_momenta_m4_per_s: &[Vec<f64>],
    anchor_branch: usize,
    anchor_cell: usize,
    cutoff_s: f64,
) -> BTreeMap<(usize, usize), f64> {
    let Some(anchor_br) = network.branches.get(anchor_branch) else {
        return BTreeMap::new();
    };
    if anchor_cell >= anchor_br.cells.len() || cutoff_s < 0.0 {
        return BTreeMap::new();
    }
    let cell_half_travel = |bi: usize, ci: usize| -> f64 {
        let cell_spec = &network.branches[bi].cells[ci].spec;
        let len = cell_spec.length_m.max(0.0);
        let vol = branch_volumes_m3
            .get(bi)
            .and_then(|r| r.get(ci))
            .copied()
            .unwrap_or(0.0)
            .max(0.0);
        let h = trapezoidal_depth_from_volume_m(
            cell_spec.width_m,
            cell_spec.side_slope_h_per_v,
            len,
            vol,
        );
        let w = cell_spec.width_m.max(0.0);
        let s = cell_spec.side_slope_h_per_v.max(0.0);
        let area = (w + s * h) * h;
        let top_width = w + 2.0 * s * h;
        let c = if area > 1e-12 && top_width > 1e-12 {
            (GRAVITY_M_PER_S2 * area / top_width)
                .sqrt()
                .max(DRY_CELERITY_FLOOR_M_PER_S)
        } else {
            DRY_CELERITY_FLOOR_M_PER_S
        };
        let mom = branch_momenta_m4_per_s
            .get(bi)
            .and_then(|r| r.get(ci))
            .copied()
            .unwrap_or(0.0);
        let u = if area > 1e-12 && len > 1e-12 && mom.is_finite() {
            (mom / (area * len)).abs()
        } else {
            0.0
        };
        let speed = (u + c).max(DRY_CELERITY_FLOOR_M_PER_S);
        0.5 * (len / speed)
    };

    let dist_adj = build_network_adjacency(network);
    let mut time_adj: BTreeMap<(usize, usize), Vec<((usize, usize), f64)>> = BTreeMap::new();
    for (&u, nbrs) in &dist_adj {
        let tu = cell_half_travel(u.0, u.1);
        for &(v, _) in nbrs {
            let tv = cell_half_travel(v.0, v.1);
            time_adj.entry(u).or_default().push((v, tu + tv));
        }
    }
    run_dijkstra(&time_adj, (anchor_branch, anchor_cell), cutoff_s)
}

/// Linearly interpolates a timestamped model stage trajectory at `t`.
///
/// Returns `None` if `trajectory` is empty, contains no finite points, or `t` falls outside
/// `[t_min, t_max]`.
fn interpolate_model_stage(trajectory: &[TimedStage], t: f64) -> Option<f64> {
    if !t.is_finite() {
        return None;
    }
    let mut pts: Vec<(f64, f64)> = trajectory
        .iter()
        .filter(|p| p.time_s.is_finite() && p.stage_m.is_finite())
        .map(|p| (p.time_s, p.stage_m))
        .collect();
    if pts.is_empty() {
        return None;
    }
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (t_min, s_min) = pts[0];
    let (t_max, s_max) = pts[pts.len() - 1];
    if t < t_min - 1e-9 || t > t_max + 1e-9 {
        return None;
    }
    if t <= t_min + 1e-9 {
        return Some(s_min);
    }
    if t >= t_max - 1e-9 {
        return Some(s_max);
    }
    for win in pts.windows(2) {
        let (t0, s0) = win[0];
        let (t1, s1) = win[1];
        if t >= t0 && t <= t1 {
            let dt = t1 - t0;
            if dt <= 1e-12 {
                return Some(s1);
            }
            let frac = (t - t0) / dt;
            return Some(s0 + frac * (s1 - s0));
        }
    }
    None
}

/// Trapezoidal channel volume (`m³`) for water depth `depth_m` in a cell.
#[inline]
pub fn trapezoidal_cell_volume_m3(
    width_m: f64,
    side_slope_h_per_v: f64,
    length_m: f64,
    depth_m: f64,
) -> f64 {
    let h = depth_m.max(0.0);
    let area = (width_m.max(0.0) + side_slope_h_per_v.max(0.0) * h) * h;
    area * length_m.max(0.0)
}

/// Inverse trapezoidal channel depth (`m`) from volume (`m³`).
#[inline]
pub fn trapezoidal_depth_from_volume_m(
    width_m: f64,
    side_slope_h_per_v: f64,
    length_m: f64,
    volume_m3: f64,
) -> f64 {
    let l = length_m.max(1e-12);
    let area = (volume_m3.max(0.0)) / l;
    let w = width_m.max(0.0);
    let s = side_slope_h_per_v.max(0.0);
    if s <= 1e-12 {
        return if w > 1e-12 { area / w } else { 0.0 };
    }
    // s * h^2 + w * h - area = 0
    ((-w + (w * w + 4.0 * s * area).sqrt()) / (2.0 * s)).max(0.0)
}

/// One gauge relative-stage assimilation constraint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelativeStageConstraint {
    pub gauge_id: String,
    pub branch_index: usize,
    pub cell_index: usize,
    /// Chronological observed stage series ending at or before `t0`.
    pub observations: Vec<StageObservation>,
    /// Timestamped model stage trajectory at this gauge cell used for exact QC-aligned interpolation.
    #[serde(default)]
    pub model_trajectory: Vec<TimedStage>,
    /// Backward-compatible fallback model reference stage used only when `model_trajectory` is empty.
    #[serde(default)]
    pub model_ref_stage_m: f64,
    /// Backward-compatible fallback model current stage used only when `model_trajectory` is empty.
    #[serde(default)]
    pub model_cur_stage_m: f64,
    /// Observation error variance (`m²`).
    pub r_obs_m2: f64,
    /// Minimum required time span (`s`) between first and last accepted observations.
    #[serde(default)]
    pub min_span_s: f64,
    /// Maximum allowed staleness (`s`) between `analysis_time_s` and the last accepted observation.
    #[serde(default)]
    pub max_staleness_s: f64,
    /// Analysis timestamp (`s`) used to check endpoint staleness.
    #[serde(default)]
    pub analysis_time_s: Option<f64>,
}

/// Input specification for `--run-assimilation <spec.json>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelativeStageAssimilationSpec {
    pub network: ExtractedRiverNetwork,
    pub checkpoint: ForecastCheckpoint,
    pub constraints: Vec<RelativeStageConstraint>,
    /// Forecast background error variance (`m²`).
    pub p_f_m2: f64,
    /// Upper bound on scalar gain `K_t`.
    pub max_gain: f64,
    /// Maximum absolute stage correction (`m`) applied at any cell.
    pub max_correction_m: f64,
    /// Exponential hydraulic-distance localization scale (`m`).
    pub length_scale_m: f64,
    /// Hard hydraulic path cutoff distance (`m`).
    pub cutoff_m: f64,
    #[serde(default)]
    pub qc_config: TelemetryQcConfig,
    /// Assimilation method (`normalized_multi_gauge` by default).
    #[serde(default)]
    pub method: AssimilationMethod,
    /// Gaussian hydraulic wave travel-time localization scale (`s`) for travel-time methods.
    #[serde(default)]
    pub travel_time_scale_s: Option<f64>,
    /// Hard hydraulic wave travel-time cutoff (`s`) for travel-time methods.
    #[serde(default)]
    pub travel_time_cutoff_s: Option<f64>,
    /// Maximum allowed `|Delta_V_assim| / background_storage_m3` ratio for budget-constrained methods.
    #[serde(default)]
    pub max_storage_fraction: Option<f64>,
    /// Explicit maximum allowed `|Delta_V_assim|` (`m³`) for budget-constrained methods.
    #[serde(default)]
    pub max_storage_delta_m3: Option<f64>,
    /// Graph Laplacian smoothness weight (`lambda`) for regularized graph least-squares.
    #[serde(default)]
    pub graph_smoothness_lambda: Option<f64>,
    /// Background variance regularization weight (`mu`) for regularized graph least-squares.
    #[serde(default)]
    pub graph_background_mu: Option<f64>,
}

/// Diagnostic stage and storage delta applied to one hydraulic cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CellCorrectionDiagnostic {
    pub branch_index: usize,
    pub cell_index: usize,
    pub delta_eta_m: f64,
    pub delta_volume_m3: f64,
    pub overlapping_gauges: usize,
}

/// Diagnostic summary for one assimilated gauge constraint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeAssimilationResult {
    pub gauge_id: String,
    pub branch_index: usize,
    pub cell_index: usize,
    pub qc_flags: Vec<TelemetryQcFlag>,
    pub qc_rejected_count: usize,
    #[serde(default)]
    pub rejection_reason: Option<ConstraintRejectionReason>,
    #[serde(default)]
    pub accepted_t_ref_s: Option<f64>,
    #[serde(default)]
    pub accepted_t_cur_s: Option<f64>,
    #[serde(default)]
    pub interpolated_model_ref_m: Option<f64>,
    #[serde(default)]
    pub interpolated_model_cur_m: Option<f64>,
    pub delta_h_obs_m: Option<f64>,
    pub delta_h_model_m: Option<f64>,
    pub innovation_m: Option<f64>,
    pub gain_k: f64,
    pub applied_delta_eta_m: f64,
    pub localized_cell_count: usize,
    pub assimilation_volume_delta_m3: f64,
}

/// Output report emitted by [`run_relative_stage_assimilation`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelativeStageAssimilationReport {
    pub method: AssimilationMethod,
    pub background_storage_m3: f64,
    pub gauge_results: Vec<GaugeAssimilationResult>,
    pub total_qc_rejected: usize,
    pub total_localized_cells: usize,
    pub total_assimilation_storage_delta_m3: f64,
    pub storage_delta_ratio: f64,
    pub max_overlapping_gauges: usize,
    pub mean_overlapping_gauges: f64,
    pub per_cell_corrections: Vec<CellCorrectionDiagnostic>,
    pub updated_checkpoint: ForecastCheckpoint,
}

struct AcceptedGauge {
    result_idx: usize,
    gauge_id: String,
    branch_index: usize,
    cell_index: usize,
    r_obs_m2: f64,
    innovation_m: f64,
    gain_k: f64,
    dists_m: BTreeMap<(usize, usize), f64>,
    weights: BTreeMap<(usize, usize), f64>,
}

fn compute_cell_volume_delta(
    network: &ExtractedRiverNetwork,
    branch_volumes_m3: &[Vec<f64>],
    bi: usize,
    ci: usize,
    d_h: f64,
) -> (f64, f64, f64) {
    let cell_spec = &network.branches[bi].cells[ci].spec;
    let v_before = branch_volumes_m3[bi][ci].max(0.0);
    let h_before = trapezoidal_depth_from_volume_m(
        cell_spec.width_m,
        cell_spec.side_slope_h_per_v,
        cell_spec.length_m,
        v_before,
    );
    let h_after = (h_before + d_h).clamp(0.0, cell_spec.maximum_depth_m.max(0.0));
    let v_after = trapezoidal_cell_volume_m3(
        cell_spec.width_m,
        cell_spec.side_slope_h_per_v,
        cell_spec.length_m,
        h_after,
    );
    (v_before, v_after, h_after - h_before)
}

fn total_delta_volume_for_scale(
    network: &ExtractedRiverNetwork,
    branch_volumes_m3: &[Vec<f64>],
    cell_deltas: &BTreeMap<(usize, usize), f64>,
    alpha: f64,
) -> f64 {
    let mut sum = 0.0_f64;
    for (&(bi, ci), &dh) in cell_deltas {
        let (v_before, v_after, _) =
            compute_cell_volume_delta(network, branch_volumes_m3, bi, ci, alpha * dh);
        sum += v_after - v_before;
    }
    sum
}

fn resolve_storage_budget(
    spec: &RelativeStageAssimilationSpec,
    background_storage_m3: f64,
) -> Option<f64> {
    let frac_cap = spec
        .max_storage_fraction
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|f| f * background_storage_m3.max(0.0));
    let abs_cap = spec
        .max_storage_delta_m3
        .filter(|v| v.is_finite() && *v >= 0.0);
    match (frac_cap, abs_cap) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn scale_deltas_to_storage_budget(
    network: &ExtractedRiverNetwork,
    branch_volumes_m3: &[Vec<f64>],
    cell_deltas: &mut BTreeMap<(usize, usize), f64>,
    budget_m3: f64,
) {
    let dv_full = total_delta_volume_for_scale(network, branch_volumes_m3, cell_deltas, 1.0);
    if dv_full.abs() <= budget_m3 {
        return;
    }
    if budget_m3 <= 0.0 || dv_full.abs() <= 1e-18 {
        for v in cell_deltas.values_mut() {
            *v = 0.0;
        }
        return;
    }
    let mut alpha = (budget_m3 / dv_full.abs()).clamp(0.0, 1.0);
    for _ in 0..2 {
        let dv_cur = total_delta_volume_for_scale(network, branch_volumes_m3, cell_deltas, alpha);
        if dv_cur.abs() > 1e-18 {
            alpha = (alpha * (budget_m3 / dv_cur.abs())).clamp(0.0, 1.0);
        }
    }
    // Guarantee strict compliance under trapezoidal nonlinearity via bracketed bisection if still over.
    let dv_check = total_delta_volume_for_scale(network, branch_volumes_m3, cell_deltas, alpha);
    if dv_check.abs() > budget_m3 {
        let mut lo = 0.0_f64;
        let mut hi = alpha;
        for _ in 0..40 {
            let mid = 0.5 * (lo + hi);
            let dv_mid = total_delta_volume_for_scale(network, branch_volumes_m3, cell_deltas, mid);
            if dv_mid.abs() <= budget_m3 {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        alpha = lo;
    }
    for v in cell_deltas.values_mut() {
        *v *= alpha;
    }
}

fn solve_spd_dense_cholesky(n: usize, mat: &[f64], rhs: &[f64]) -> Vec<f64> {
    let mut l = vec![0.0_f64; n * n];
    for i in 0..n {
        for j in 0..=i {
            let mut sum = mat[i * n + j];
            for k in 0..j {
                sum -= l[i * n + k] * l[j * n + k];
            }
            if i == j {
                l[i * n + j] = sum.max(1e-18).sqrt();
            } else {
                l[i * n + j] = sum / l[j * n + j];
            }
        }
    }
    let mut y = vec![0.0_f64; n];
    for i in 0..n {
        let mut sum = rhs[i];
        for k in 0..i {
            sum -= l[i * n + k] * y[k];
        }
        y[i] = sum / l[i * n + i];
    }
    let mut x = vec![0.0_f64; n];
    for i in (0..n).rev() {
        let mut sum = y[i];
        for k in (i + 1)..n {
            sum -= l[k * n + i] * x[k];
        }
        x[i] = sum / l[i * n + i];
    }
    x
}

fn solve_spd_pcg(n: usize, diag: &[f64], adj: &[Vec<(usize, f64)>], rhs: &[f64]) -> Vec<f64> {
    let mut x = vec![0.0_f64; n];
    let mut r = rhs.to_vec();
    let rhs_norm = rhs.iter().map(|v| v * v).sum::<f64>().sqrt().max(1e-15);
    let mut z: Vec<f64> = r
        .iter()
        .zip(diag.iter())
        .map(|(&ri, &di)| ri / di.max(1e-18))
        .collect();
    let mut p = z.clone();
    let mut rz_old: f64 = r.iter().zip(z.iter()).map(|(&ri, &zi)| ri * zi).sum();
    let max_iter = n.saturating_mul(8).max(500);
    let mut ap = vec![0.0_f64; n];
    for _ in 0..max_iter {
        let r_norm = r.iter().map(|v| v * v).sum::<f64>().sqrt();
        if r_norm <= 1e-12 * rhs_norm {
            break;
        }
        for i in 0..n {
            let mut acc = diag[i] * p[i];
            for &(j, w) in &adj[i] {
                acc += w * p[j];
            }
            ap[i] = acc;
        }
        let pap: f64 = p.iter().zip(ap.iter()).map(|(&pi, &api)| pi * api).sum();
        if pap.abs() <= 1e-30 {
            break;
        }
        let alpha = rz_old / pap;
        for i in 0..n {
            x[i] += alpha * p[i];
            r[i] -= alpha * ap[i];
            z[i] = r[i] / diag[i].max(1e-18);
        }
        let rz_new: f64 = r.iter().zip(z.iter()).map(|(&ri, &zi)| ri * zi).sum();
        if rz_old.abs() <= 1e-30 {
            break;
        }
        let beta = rz_new / rz_old;
        for i in 0..n {
            p[i] = z[i] + beta * p[i];
        }
        rz_old = rz_new;
    }
    x
}

fn solve_regularized_graph_ls(
    network: &ExtractedRiverNetwork,
    accepted: &[AcceptedGauge],
    active_nodes: &[(usize, usize)],
    p_f_m2: f64,
    lambda: f64,
    mu: f64,
) -> BTreeMap<(usize, usize), f64> {
    let n = active_nodes.len();
    if n == 0 || accepted.is_empty() {
        return BTreeMap::new();
    }
    let node_to_idx: BTreeMap<(usize, usize), usize> = active_nodes
        .iter()
        .enumerate()
        .map(|(i, &k)| (k, i))
        .collect();

    let net_adj = build_network_adjacency(network);
    let mut edge_list: Vec<(usize, usize, f64)> = Vec::new();
    let mut sum_dx = 0.0_f64;
    for (u_idx, &u_node) in active_nodes.iter().enumerate() {
        if let Some(nbrs) = net_adj.get(&u_node) {
            for &(v_node, d_edge) in nbrs {
                if let Some(&v_idx) = node_to_idx.get(&v_node)
                    && u_idx < v_idx
                {
                    let dx = d_edge.max(1.0);
                    edge_list.push((u_idx, v_idx, dx));
                    sum_dx += dx;
                }
            }
        }
    }
    let mean_dx = if edge_list.is_empty() {
        1.0
    } else {
        (sum_dx / edge_list.len() as f64).max(1.0)
    };

    let bg_prec = mu.max(0.0) / p_f_m2.max(1e-12);
    let mut diag = vec![bg_prec.max(1e-12); n];
    let mut sparse_adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n];
    let mut rhs = vec![0.0_f64; n];

    // Add dimensionless weighted graph Laplacian operator over connected channel edges.
    if lambda > 0.0 {
        for &(u, v, dx) in &edge_list {
            let w = lambda * (mean_dx / dx);
            diag[u] += w;
            diag[v] += w;
            sparse_adj[u].push((v, -w));
            sparse_adj[v].push((u, -w));
        }
    }

    // Group observations at identical anchor cells using mean variance so duplicate
    // gauges leave the normal equations invariant.
    let mut by_anchor: BTreeMap<usize, Vec<&AcceptedGauge>> = BTreeMap::new();
    for g in accepted {
        if let Some(&idx) = node_to_idx.get(&(g.branch_index, g.cell_index)) {
            by_anchor.entry(idx).or_default().push(g);
        }
    }
    for (idx, group) in by_anchor {
        let count = group.len() as f64;
        let inv_r_sum: f64 = group.iter().map(|g| 1.0 / g.r_obs_m2.max(1e-12)).sum();
        let e_weighted: f64 = group
            .iter()
            .map(|g| g.innovation_m / g.r_obs_m2.max(1e-12))
            .sum::<f64>()
            / inv_r_sum;
        let r_mean: f64 = group.iter().map(|g| g.r_obs_m2.max(1e-12)).sum::<f64>() / count;
        let h_prec = 1.0 / r_mean;
        diag[idx] += h_prec;
        rhs[idx] += h_prec * e_weighted;
    }

    let x = if n <= 400 {
        let mut mat = vec![0.0_f64; n * n];
        for i in 0..n {
            mat[i * n + i] = diag[i];
            for &(j, w) in &sparse_adj[i] {
                mat[i * n + j] += w;
            }
        }
        solve_spd_dense_cholesky(n, &mat, &rhs)
    } else {
        solve_spd_pcg(n, &diag, &sparse_adj, &rhs)
    };

    active_nodes
        .iter()
        .enumerate()
        .map(|(i, &k)| (k, x[i]))
        .collect()
}

/// Executes datum-invariant relative-stage assimilation with hydraulic network localization
/// and updates the checkpoint's channel volumes and canonical SHA-256 stamp.
pub fn run_relative_stage_assimilation(
    spec: &RelativeStageAssimilationSpec,
) -> Result<RelativeStageAssimilationReport> {
    let mut updated_ckpt = spec.checkpoint.clone();
    let Some(net_ckpt) = updated_ckpt.network_checkpoint.as_mut() else {
        return Err(ModelError::InvalidInput(
            "checkpoint must include network_checkpoint for stage assimilation".to_owned(),
        ));
    };

    if net_ckpt.branch_volumes_m3.len() != spec.network.branches.len() {
        return Err(ModelError::InvalidInput(
            "checkpoint branch_volumes_m3 count does not match network branches".to_owned(),
        ));
    }

    let background_storage_m3: f64 = net_ckpt
        .branch_volumes_m3
        .iter()
        .flat_map(|row| row.iter())
        .map(|&v| v.max(0.0))
        .sum();

    let p_f = spec.p_f_m2.max(0.0);
    let max_gain = spec.max_gain.clamp(0.0, 1.0);
    let max_corr = spec.max_correction_m.max(0.0);
    let length_scale = spec.length_scale_m.max(1.0);
    let method = spec.method;

    let use_travel_time = match method {
        AssimilationMethod::HydraulicTravelTime => true,
        AssimilationMethod::StorageBudgetConstrained => {
            spec.travel_time_scale_s.is_some_and(|s| s > 0.0 && s.is_finite())
        }
        _ => false,
    };
    let tau_scale = spec
        .travel_time_scale_s
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(DEFAULT_TRAVEL_TIME_SCALE_S);
    let tau_cutoff = spec
        .travel_time_cutoff_s
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(3.0 * tau_scale);

    let mut gauge_results = Vec::with_capacity(spec.constraints.len());
    let mut total_qc_rejected = 0usize;
    let mut accepted_gauges: Vec<AcceptedGauge> = Vec::new();

    for (idx, con) in spec.constraints.iter().enumerate() {
        let qc_flags = qc_stage_series(&con.observations, &spec.qc_config);
        let rejected = qc_flags.iter().filter(|f| !f.accepted).count();
        total_qc_rejected += rejected;

        let make_rejected = |reason: ConstraintRejectionReason,
                             t_ref: Option<f64>,
                             t_cur: Option<f64>,
                             m_ref: Option<f64>,
                             m_cur: Option<f64>,
                             dh_obs: Option<f64>| {
            GaugeAssimilationResult {
                gauge_id: con.gauge_id.clone(),
                branch_index: con.branch_index,
                cell_index: con.cell_index,
                qc_flags: qc_flags.clone(),
                qc_rejected_count: rejected,
                rejection_reason: Some(reason),
                accepted_t_ref_s: t_ref,
                accepted_t_cur_s: t_cur,
                interpolated_model_ref_m: m_ref,
                interpolated_model_cur_m: m_cur,
                delta_h_obs_m: dh_obs,
                delta_h_model_m: None,
                innovation_m: None,
                gain_k: 0.0,
                applied_delta_eta_m: 0.0,
                localized_cell_count: 0,
                assimilation_volume_delta_m3: 0.0,
            }
        };

        let valid_loc = spec
            .network
            .branches
            .get(con.branch_index)
            .is_some_and(|b| con.cell_index < b.cells.len());
        if !valid_loc {
            gauge_results.push(make_rejected(
                ConstraintRejectionReason::InvalidGaugeLocation,
                None,
                None,
                None,
                None,
                None,
            ));
            continue;
        }

        let accepted: Vec<&StageObservation> = con
            .observations
            .iter()
            .zip(qc_flags.iter())
            .filter(|(_, f)| f.accepted)
            .map(|(o, _)| o)
            .collect();

        if accepted.len() < 2 {
            gauge_results.push(make_rejected(
                ConstraintRejectionReason::InsufficientAcceptedObservations,
                None,
                None,
                None,
                None,
                None,
            ));
            continue;
        }

        let first = accepted.first().unwrap();
        let last = accepted.last().unwrap();
        let t_a = first.time_s;
        let t_b = last.time_s;
        let y_a = first.stage_m;
        let y_b = last.stage_m;
        let dh_obs = y_b - y_a;

        if con.min_span_s.is_finite() && con.min_span_s > 0.0 && (t_b - t_a) < con.min_span_s {
            gauge_results.push(make_rejected(
                ConstraintRejectionReason::InsufficientSpan,
                Some(t_a),
                Some(t_b),
                None,
                None,
                Some(dh_obs),
            ));
            continue;
        }

        if let Some(t_analysis) = con.analysis_time_s
            && t_analysis.is_finite()
            && con.max_staleness_s.is_finite()
            && con.max_staleness_s >= 0.0
            && (t_analysis - t_b) > con.max_staleness_s
        {
            gauge_results.push(make_rejected(
                ConstraintRejectionReason::StaleEndpoint,
                Some(t_a),
                Some(t_b),
                None,
                None,
                Some(dh_obs),
            ));
            continue;
        }

        let (m_ref, m_cur) = if !con.model_trajectory.is_empty() {
            match (
                interpolate_model_stage(&con.model_trajectory, t_a),
                interpolate_model_stage(&con.model_trajectory, t_b),
            ) {
                (Some(r), Some(c)) => (r, c),
                _ => {
                    gauge_results.push(make_rejected(
                        ConstraintRejectionReason::OutsideModelTrajectorySupport,
                        Some(t_a),
                        Some(t_b),
                        None,
                        None,
                        Some(dh_obs),
                    ));
                    continue;
                }
            }
        } else {
            if !con.model_ref_stage_m.is_finite() || !con.model_cur_stage_m.is_finite() {
                gauge_results.push(make_rejected(
                    ConstraintRejectionReason::NonFiniteModelStage,
                    Some(t_a),
                    Some(t_b),
                    None,
                    None,
                    Some(dh_obs),
                ));
                continue;
            }
            (con.model_ref_stage_m, con.model_cur_stage_m)
        };

        let dh_model = m_cur - m_ref;
        let innov = dh_obs - dh_model;
        let r_obs = con.r_obs_m2.max(1e-12);
        let gain_k = if method == AssimilationMethod::NoAssimilation {
            0.0
        } else {
            (p_f / (p_f + r_obs)).clamp(0.0, max_gain)
        };

        let dists_m = hydraulic_network_distances(
            &spec.network,
            con.branch_index,
            con.cell_index,
            spec.cutoff_m,
        );
        let weights: BTreeMap<(usize, usize), f64> = if use_travel_time {
            let travel_times = hydraulic_network_travel_times(
                &spec.network,
                &net_ckpt.branch_volumes_m3,
                &net_ckpt.branch_momenta_m4_per_s,
                con.branch_index,
                con.cell_index,
                tau_cutoff,
            );
            travel_times
                .into_iter()
                .map(|(k, tau_s)| (k, (-(tau_s / tau_scale).powi(2)).exp()))
                .collect()
        } else {
            dists_m
                .iter()
                .map(|(&k, &d_m)| (k, (-d_m / length_scale).exp()))
                .collect()
        };

        gauge_results.push(GaugeAssimilationResult {
            gauge_id: con.gauge_id.clone(),
            branch_index: con.branch_index,
            cell_index: con.cell_index,
            qc_flags,
            qc_rejected_count: rejected,
            rejection_reason: None,
            accepted_t_ref_s: Some(t_a),
            accepted_t_cur_s: Some(t_b),
            interpolated_model_ref_m: Some(m_ref),
            interpolated_model_cur_m: Some(m_cur),
            delta_h_obs_m: Some(dh_obs),
            delta_h_model_m: Some(dh_model),
            innovation_m: Some(innov),
            gain_k,
            applied_delta_eta_m: 0.0,
            localized_cell_count: weights.len(),
            assimilation_volume_delta_m3: 0.0,
        });

        accepted_gauges.push(AcceptedGauge {
            result_idx: idx,
            gauge_id: con.gauge_id.clone(),
            branch_index: con.branch_index,
            cell_index: con.cell_index,
            r_obs_m2: r_obs,
            innovation_m: innov,
            gain_k,
            dists_m,
            weights,
        });
    }

    // Track per-cell gauge overlap counts for all methods.
    let mut cell_overlap: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for g in &accepted_gauges {
        for (&k, &w) in &g.weights {
            if w > 0.0 {
                *cell_overlap.entry(k).or_insert(0) += 1;
            }
        }
    }

    let mut total_dv = 0.0_f64;
    let mut per_cell_corrections: Vec<CellCorrectionDiagnostic> = Vec::new();
    let all_zero_innovation = accepted_gauges.iter().all(|g| g.innovation_m == 0.0);

    if method == AssimilationMethod::NoAssimilation || accepted_gauges.is_empty() || all_zero_innovation {
        // Leave state bit-for-bit untouched.
        if method == AssimilationMethod::NoAssimilation {
            for gr in &mut gauge_results {
                gr.localized_cell_count = 0;
            }
        }
    } else if method == AssimilationMethod::IndependentScalarSequential {
        let mut cell_dv: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        let mut cell_dh: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        for g in &accepted_gauges {
            let delta_eta = (g.gain_k * g.innovation_m).clamp(-max_corr, max_corr);
            let mut gauge_dv = 0.0_f64;
            for (&(bi, ci), &w) in &g.weights {
                let d_h = w * delta_eta;
                let (v_before, v_after, dh_eff) =
                    compute_cell_volume_delta(&spec.network, &net_ckpt.branch_volumes_m3, bi, ci, d_h);
                net_ckpt.branch_volumes_m3[bi][ci] = v_after;
                if let Some(m_row) = net_ckpt.branch_momenta_m4_per_s.get_mut(bi)
                    && let Some(m_slot) = m_row.get_mut(ci)
                {
                    if v_after <= 0.0 || v_before <= 0.0 {
                        *m_slot = 0.0;
                    } else if v_after < v_before {
                        *m_slot *= (v_after / v_before).clamp(0.0, 1.0);
                    }
                }
                let dv = v_after - v_before;
                gauge_dv += dv;
                *cell_dv.entry((bi, ci)).or_insert(0.0) += dv;
                *cell_dh.entry((bi, ci)).or_insert(0.0) += dh_eff;
            }
            total_dv += gauge_dv;
            let gr = &mut gauge_results[g.result_idx];
            gr.applied_delta_eta_m = delta_eta;
            gr.assimilation_volume_delta_m3 = gauge_dv;
        }
        for (&(bi, ci), &dh) in &cell_dh {
            let dv = cell_dv.get(&(bi, ci)).copied().unwrap_or(0.0);
            per_cell_corrections.push(CellCorrectionDiagnostic {
                branch_index: bi,
                cell_index: ci,
                delta_eta_m: dh,
                delta_volume_m3: dv,
                overlapping_gauges: cell_overlap.get(&(bi, ci)).copied().unwrap_or(0),
            });
        }
    } else {
        // Sort gauges deterministically so all simultaneous methods are strictly permutation-invariant.
        let mut sorted_gauges: Vec<&AcceptedGauge> = accepted_gauges.iter().collect();
        sorted_gauges.sort_by(|a, b| {
            a.gauge_id
                .cmp(&b.gauge_id)
                .then_with(|| a.branch_index.cmp(&b.branch_index))
                .then_with(|| a.cell_index.cmp(&b.cell_index))
        });

        let active_nodes: Vec<(usize, usize)> = cell_overlap.keys().copied().collect();
        let mut cell_deltas: BTreeMap<(usize, usize), f64> = BTreeMap::new();

        match method {
            AssimilationMethod::NormalizedMultiGauge
            | AssimilationMethod::HydraulicTravelTime
            | AssimilationMethod::StorageBudgetConstrained => {
                for &node in &active_nodes {
                    let mut sum_w = 0.0_f64;
                    let mut sum_wk_e = 0.0_f64;
                    for g in &sorted_gauges {
                        if let Some(&w) = g.weights.get(&node)
                            && w > 0.0
                        {
                            sum_w += w;
                            sum_wk_e += w * g.gain_k * g.innovation_m;
                        }
                    }
                    if sum_w > 0.0 {
                        let d_h = (sum_wk_e / sum_w.max(1.0)).clamp(-max_corr, max_corr);
                        cell_deltas.insert(node, d_h);
                    }
                }
            }
            AssimilationMethod::NearestEligibleGauge => {
                for &node in &active_nodes {
                    let mut best_d = f64::INFINITY;
                    let mut tied_vals: Vec<f64> = Vec::new();
                    for g in &sorted_gauges {
                        if let (Some(&d), Some(&w)) = (g.dists_m.get(&node), g.weights.get(&node)) {
                            if d + 1e-9 < best_d {
                                best_d = d;
                                tied_vals.clear();
                                tied_vals.push(w * g.gain_k * g.innovation_m);
                            } else if (d - best_d).abs() <= 1e-9 {
                                tied_vals.push(w * g.gain_k * g.innovation_m);
                            }
                        }
                    }
                    if !tied_vals.is_empty() {
                        let avg = tied_vals.iter().sum::<f64>() / tied_vals.len() as f64;
                        cell_deltas.insert(node, avg.clamp(-max_corr, max_corr));
                    }
                }
            }
            AssimilationMethod::DistanceWeightedNormalized => {
                for &node in &active_nodes {
                    let mut sum_w = 0.0_f64;
                    let mut sum_wk_e = 0.0_f64;
                    let mut max_w = 0.0_f64;
                    for g in &sorted_gauges {
                        if let Some(&w) = g.weights.get(&node)
                            && w > 0.0
                        {
                            sum_w += w;
                            sum_wk_e += w * g.gain_k * g.innovation_m;
                            if w > max_w {
                                max_w = w;
                            }
                        }
                    }
                    if sum_w > 0.0 {
                        let d_h = (max_w * (sum_wk_e / sum_w)).clamp(-max_corr, max_corr);
                        cell_deltas.insert(node, d_h);
                    }
                }
            }
            AssimilationMethod::RegularizedGraphLeastSquares => {
                let lambda = spec.graph_smoothness_lambda.unwrap_or(1.0);
                let mu = spec.graph_background_mu.unwrap_or(1.0);
                let raw = solve_regularized_graph_ls(
                    &spec.network,
                    &accepted_gauges,
                    &active_nodes,
                    p_f,
                    lambda,
                    mu,
                );
                for (node, dh) in raw {
                    cell_deltas.insert(node, dh.clamp(-max_corr, max_corr));
                }
            }
            AssimilationMethod::NoAssimilation
            | AssimilationMethod::IndependentScalarSequential => unreachable!(),
        }

        // Physical storage-budget projection for budget-constrained and graph least-squares methods.
        if matches!(
            method,
            AssimilationMethod::StorageBudgetConstrained
                | AssimilationMethod::RegularizedGraphLeastSquares
        ) && let Some(budget_m3) = resolve_storage_budget(spec, background_storage_m3)
        {
            scale_deltas_to_storage_budget(
                &spec.network,
                &net_ckpt.branch_volumes_m3,
                &mut cell_deltas,
                budget_m3,
            );
        }

        // Apply final simultaneous cell corrections once per cell.
        let mut cell_dv_map: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        for (&(bi, ci), &d_h) in &cell_deltas {
            let (v_before, v_after, dh_eff) =
                compute_cell_volume_delta(&spec.network, &net_ckpt.branch_volumes_m3, bi, ci, d_h);
            net_ckpt.branch_volumes_m3[bi][ci] = v_after;
            if let Some(m_row) = net_ckpt.branch_momenta_m4_per_s.get_mut(bi)
                && let Some(m_slot) = m_row.get_mut(ci)
            {
                if v_after <= 0.0 || v_before <= 0.0 {
                    *m_slot = 0.0;
                } else if v_after < v_before {
                    *m_slot *= (v_after / v_before).clamp(0.0, 1.0);
                }
            }
            let dv = v_after - v_before;
            total_dv += dv;
            cell_dv_map.insert((bi, ci), dv);
            per_cell_corrections.push(CellCorrectionDiagnostic {
                branch_index: bi,
                cell_index: ci,
                delta_eta_m: dh_eff,
                delta_volume_m3: dv,
                overlapping_gauges: cell_overlap.get(&(bi, ci)).copied().unwrap_or(0),
            });
        }

        // Attribute anchor correction and weighted localized volume delta back to each gauge diagnostic.
        let mut cell_weight_sum: BTreeMap<(usize, usize), f64> = BTreeMap::new();
        for g in &accepted_gauges {
            for (&k, &w) in &g.weights {
                if w > 0.0 {
                    *cell_weight_sum.entry(k).or_insert(0.0) += w;
                }
            }
        }
        for g in &accepted_gauges {
            let anchor_dh = cell_deltas
                .get(&(g.branch_index, g.cell_index))
                .copied()
                .unwrap_or(0.0);
            let mut gauge_dv = 0.0_f64;
            for (&k, &w) in &g.weights {
                if w > 0.0
                    && let Some(&dv) = cell_dv_map.get(&k)
                {
                    let denom = cell_weight_sum.get(&k).copied().unwrap_or(1.0).max(1e-18);
                    gauge_dv += dv * (w / denom);
                }
            }
            let gr = &mut gauge_results[g.result_idx];
            gr.applied_delta_eta_m = anchor_dh;
            gr.assimilation_volume_delta_m3 = gauge_dv;
        }
    }

    let max_overlapping_gauges = cell_overlap.values().copied().max().unwrap_or(0);
    let mean_overlapping_gauges = if cell_overlap.is_empty() {
        0.0
    } else {
        cell_overlap.values().sum::<usize>() as f64 / cell_overlap.len() as f64
    };
    let storage_delta_ratio = if background_storage_m3 > 0.0 {
        total_dv.abs() / background_storage_m3
    } else {
        0.0
    };

    updated_ckpt.content_sha256 = Some(compute_checkpoint_sha256(&updated_ckpt));

    Ok(RelativeStageAssimilationReport {
        method,
        background_storage_m3,
        gauge_results,
        total_qc_rejected,
        total_localized_cells: cell_overlap.len(),
        total_assimilation_storage_delta_m3: total_dv,
        storage_delta_ratio,
        max_overlapping_gauges,
        mean_overlapping_gauges,
        per_cell_corrections,
        updated_checkpoint: updated_ckpt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reach_extract::{ExtractedBranch, ExtractedReachCell};
    use crate::river_network::RiverNetworkCheckpoint;
    use crate::river_reach::ReachCellSpec;

    fn cell(id: &str, len: f64, width: f64, slope: f64) -> ExtractedReachCell {
        ExtractedReachCell {
            spec: ReachCellSpec {
                id: id.to_owned(),
                length_m: len,
                bed_elevation_m: 10.0,
                width_m: width,
                side_slope_h_per_v: slope,
                maximum_depth_m: 8.0,
                manning_n: 0.035,
                initial_depth_m: 2.0,
                aquifer_cell: 0,
                conductance_m2_per_s: 0.0,
            },
            grid_cell: 0,
            column: 0,
            row: 0,
            floodplain_elevation_m: 14.0,
            bankfull_depth_m: 4.0,
            contributing_area_m2: 1_000_000.0,
            incremental_area_m2: 1_000_000.0,
            distance_from_headwater_m: 0.0,
        }
    }

    fn two_component_network() -> ExtractedRiverNetwork {
        ExtractedRiverNetwork {
            branches: vec![
                ExtractedBranch {
                    id: "main".to_owned(),
                    strahler_order: 2,
                    downstream_branch: None,
                    confluence_cell: None,
                    cells: vec![
                        cell("m0", 1_000.0, 20.0, 1.5),
                        cell("m1", 1_000.0, 20.0, 1.5),
                    ],
                },
                ExtractedBranch {
                    id: "parallel_disconnected".to_owned(),
                    strahler_order: 1,
                    downstream_branch: None,
                    confluence_cell: None,
                    cells: vec![cell("p0", 1_000.0, 20.0, 1.5)],
                },
            ],
            junctions: Vec::new(),
            cell_to_branch: Vec::new(),
            contributing_area_m2: vec![1_000_000.0],
            filled_elevation_m: vec![Some(10.0)],
            outlet_cell: 0,
        }
    }

    fn make_checkpoint(net: &ExtractedRiverNetwork, depth_m: f64, momentum: f64) -> ForecastCheckpoint {
        let mut branch_volumes_m3 = Vec::with_capacity(net.branches.len());
        let mut branch_momenta_m4_per_s = Vec::with_capacity(net.branches.len());
        for br in &net.branches {
            let mut vols = Vec::with_capacity(br.cells.len());
            let mut moms = Vec::with_capacity(br.cells.len());
            for c in &br.cells {
                vols.push(trapezoidal_cell_volume_m3(
                    c.spec.width_m,
                    c.spec.side_slope_h_per_v,
                    c.spec.length_m,
                    depth_m,
                ));
                moms.push(momentum);
            }
            branch_volumes_m3.push(vols);
            branch_momenta_m4_per_s.push(moms);
        }
        let mut ckpt = ForecastCheckpoint {
            catchment_units: Vec::new(),
            network_checkpoint: Some(RiverNetworkCheckpoint {
                aquifer_storage_m: Vec::new(),
                root_zone_storage_m: None,
                branch_volumes_m3,
                branch_momenta_m4_per_s,
                floodplain_depths_m: None,
                floodplain_qx_m2_per_s: None,
                floodplain_qy_m2_per_s: None,
                bank_reservoir_storage_m3: None,
            }),
            basin_id: Some("basin-a".to_owned()),
            state_timestamp_utc: Some(1_700_000_000),
            input_cutoff_utc: Some(1_700_000_000),
            geometry_revision: Some("g1".to_owned()),
            parameter_revision: Some("p1".to_owned()),
            content_sha256: None,
        };
        ckpt.content_sha256 = Some(compute_checkpoint_sha256(&ckpt));
        ckpt
    }

    fn base_constraint(
        gauge_id: &str,
        branch_index: usize,
        cell_index: usize,
        obs: Vec<StageObservation>,
        traj: Vec<TimedStage>,
        r_obs_m2: f64,
    ) -> RelativeStageConstraint {
        RelativeStageConstraint {
            gauge_id: gauge_id.to_owned(),
            branch_index,
            cell_index,
            observations: obs,
            model_trajectory: traj,
            model_ref_stage_m: 0.0,
            model_cur_stage_m: 0.0,
            r_obs_m2,
            min_span_s: 0.0,
            max_staleness_s: 0.0,
            analysis_time_s: None,
        }
    }

    fn base_spec(
        net: ExtractedRiverNetwork,
        ckpt: ForecastCheckpoint,
        constraints: Vec<RelativeStageConstraint>,
        method: AssimilationMethod,
    ) -> RelativeStageAssimilationSpec {
        RelativeStageAssimilationSpec {
            network: net,
            checkpoint: ckpt,
            constraints,
            p_f_m2: 0.04,
            max_gain: 0.8,
            max_correction_m: 2.5,
            length_scale_m: 5_000.0,
            cutoff_m: 20_000.0,
            qc_config: TelemetryQcConfig::default(),
            method,
            travel_time_scale_s: Some(3_600.0),
            travel_time_cutoff_s: Some(12_000.0),
            max_storage_fraction: None,
            max_storage_delta_m3: None,
            graph_smoothness_lambda: Some(1.0),
            graph_background_mu: Some(1.0),
        }
    }

    fn line_network_with_disconnected(n_main: usize, cell_len_m: f64) -> ExtractedRiverNetwork {
        let main_cells: Vec<ExtractedReachCell> = (0..n_main)
            .map(|i| cell(&format!("m{i}"), cell_len_m, 20.0, 1.5))
            .collect();
        ExtractedRiverNetwork {
            branches: vec![
                ExtractedBranch {
                    id: "main".to_owned(),
                    strahler_order: 2,
                    downstream_branch: None,
                    confluence_cell: None,
                    cells: main_cells,
                },
                ExtractedBranch {
                    id: "parallel_disconnected".to_owned(),
                    strahler_order: 1,
                    downstream_branch: None,
                    confluence_cell: None,
                    cells: vec![cell("p0", cell_len_m, 20.0, 1.5)],
                },
            ],
            junctions: Vec::new(),
            cell_to_branch: Vec::new(),
            contributing_area_m2: vec![1_000_000.0],
            filled_elevation_m: vec![Some(10.0)],
            outlet_cell: 0,
        }
    }

    const ALL_METHODS: [AssimilationMethod; 8] = [
        AssimilationMethod::NoAssimilation,
        AssimilationMethod::IndependentScalarSequential,
        AssimilationMethod::NormalizedMultiGauge,
        AssimilationMethod::NearestEligibleGauge,
        AssimilationMethod::DistanceWeightedNormalized,
        AssimilationMethod::HydraulicTravelTime,
        AssimilationMethod::StorageBudgetConstrained,
        AssimilationMethod::RegularizedGraphLeastSquares,
    ];

    #[test]
    fn datum_invariance_and_zero_cross_watershed_leakage_and_trapezoidal_volume() {
        let net = two_component_network();
        let v_init = trapezoidal_cell_volume_m3(20.0, 1.5, 1_000.0, 2.0);
        let mk_ckpt = || make_checkpoint(&net, 2.0, 0.0);

        let run_offset = |offset_m: f64| {
            let mut con = base_constraint(
                "g0",
                0,
                0,
                vec![
                    StageObservation {
                        time_s: 0.0,
                        stage_m: 12.0 + offset_m,
                    },
                    StageObservation {
                        time_s: 3_600.0,
                        stage_m: 12.8 + offset_m,
                    },
                ],
                Vec::new(),
                0.04,
            );
            con.model_ref_stage_m = 12.0;
            con.model_cur_stage_m = 12.2;
            let mut spec = base_spec(
                net.clone(),
                mk_ckpt(),
                vec![con],
                AssimilationMethod::NormalizedMultiGauge,
            );
            spec.max_correction_m = 1.0;
            spec.cutoff_m = 10_000.0;
            run_relative_stage_assimilation(&spec).expect("assimilation")
        };

        let r0 = run_offset(0.0);
        let r_plus = run_offset(100.0);
        let r_minus = run_offset(-37.5);

        assert!((r0.gauge_results[0].innovation_m.unwrap() - 0.6).abs() < 1e-12);
        assert!((r0.gauge_results[0].applied_delta_eta_m - 0.3).abs() < 1e-12);
        assert!(
            (r_plus.gauge_results[0].innovation_m.unwrap()
                - r0.gauge_results[0].innovation_m.unwrap())
            .abs()
                < 1e-12
        );
        assert!(
            (r_minus.gauge_results[0].applied_delta_eta_m
                - r0.gauge_results[0].applied_delta_eta_m)
                .abs()
                < 1e-12
        );
        assert_eq!(
            r_plus.updated_checkpoint.content_sha256,
            r0.updated_checkpoint.content_sha256
        );
        assert_eq!(
            r_minus.updated_checkpoint.content_sha256,
            r0.updated_checkpoint.content_sha256
        );

        // Zero cross-watershed leakage onto disconnected parallel branch.
        let p0_vol = r0
            .updated_checkpoint
            .network_checkpoint
            .as_ref()
            .unwrap()
            .branch_volumes_m3[1][0];
        assert!((p0_vol - v_init).abs() < 1e-12);

        // Exact trapezoidal volume accounting.
        let expected_v0 = trapezoidal_cell_volume_m3(20.0, 1.5, 1_000.0, 2.3);
        let h1 = 2.0 + 0.3 * (-1_000.0_f64 / 5_000.0).exp();
        let expected_v1 = trapezoidal_cell_volume_m3(20.0, 1.5, 1_000.0, h1);
        let expected_dv = (expected_v0 - v_init) + (expected_v1 - v_init);
        assert!((r0.total_assimilation_storage_delta_m3 - expected_dv).abs() < 1e-9);
    }

    #[test]
    fn telemetry_qc_rejects_spikes_flatlines_and_datum_resets() {
        let cfg = TelemetryQcConfig {
            max_rate_m_per_hr: 2.0,
            flatline_min_samples: 3,
            datum_reset_step_m: 1.5,
        };
        let obs = vec![
            StageObservation { time_s: 0.0, stage_m: 1.0 },
            StageObservation { time_s: 3_600.0, stage_m: 5.5 }, // spike
            StageObservation { time_s: 7_200.0, stage_m: 1.2 },
            StageObservation { time_s: 10_800.0, stage_m: 3.5 }, // datum reset step
            StageObservation { time_s: 14_400.0, stage_m: 3.6 },
            StageObservation { time_s: 18_000.0, stage_m: 3.7 },
            StageObservation { time_s: 21_600.0, stage_m: 2.0 }, // flatline
            StageObservation { time_s: 25_200.0, stage_m: 2.0 },
            StageObservation { time_s: 28_800.0, stage_m: 2.0 },
            StageObservation { time_s: 32_400.0, stage_m: f64::NAN }, // non-finite
        ];
        let flags = qc_stage_series(&obs, &cfg);
        assert!(flags[0].accepted);
        assert_eq!(flags[1].reason, Some(TelemetryQcReason::RateSpike));
        assert!(flags[2].accepted);
        assert_eq!(flags[3].reason, Some(TelemetryQcReason::DatumResetStep));
        assert_eq!(flags[6].reason, Some(TelemetryQcReason::FlatlineStuck));
        assert_eq!(flags[7].reason, Some(TelemetryQcReason::FlatlineStuck));
        assert_eq!(flags[8].reason, Some(TelemetryQcReason::FlatlineStuck));
        assert_eq!(flags[9].reason, Some(TelemetryQcReason::NonFinite));
    }

    #[test]
    fn negative_stage_update_zeros_dry_momentum_and_clamps_to_max_depth() {
        let net = two_component_network();
        let ckpt = make_checkpoint(&net, 0.2, 5.0);
        let mut con = base_constraint(
            "g0",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 10.5 },
                StageObservation { time_s: 3_600.0, stage_m: 9.5 },
            ],
            Vec::new(),
            0.01,
        );
        con.model_ref_stage_m = 10.2;
        con.model_cur_stage_m = 10.2;
        let mut spec = base_spec(net, ckpt, vec![con], AssimilationMethod::NormalizedMultiGauge);
        spec.p_f_m2 = 0.1;
        spec.max_gain = 1.0;
        spec.max_correction_m = 1.0;
        spec.cutoff_m = 10_000.0;

        let rep = run_relative_stage_assimilation(&spec).expect("assimilation");
        let nckpt = rep.updated_checkpoint.network_checkpoint.as_ref().unwrap();
        assert_eq!(nckpt.branch_volumes_m3[0][0], 0.0);
        assert_eq!(nckpt.branch_momenta_m4_per_s[0][0], 0.0);
        assert_eq!(nckpt.branch_volumes_m3[0][1], 0.0);
        assert_eq!(nckpt.branch_momenta_m4_per_s[0][1], 0.0);
    }

    #[test]
    fn qc_aligned_endpoint_spike_produces_zero_innovation_and_no_state_change() {
        let net = two_component_network();
        let ckpt = make_checkpoint(&net, 2.0, 1.5);
        let obs = vec![
            StageObservation { time_s: 0.0, stage_m: 2.0 },
            StageObservation { time_s: 3_600.0, stage_m: 2.5 },
            StageObservation { time_s: 7_200.0, stage_m: 3.0 },
            StageObservation { time_s: 10_800.0, stage_m: 9.0 }, // endpoint spike
        ];
        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 3_600.0, stage_m: 2.5 },
            TimedStage { time_s: 7_200.0, stage_m: 3.0 },
            TimedStage { time_s: 10_800.0, stage_m: 3.5 },
        ];
        let con = base_constraint("g0", 0, 0, obs, traj, 0.04);
        let rep = run_relative_stage_assimilation(&base_spec(
            net,
            ckpt.clone(),
            vec![con],
            AssimilationMethod::NormalizedMultiGauge,
        ))
        .expect("assimilation");

        let gr = &rep.gauge_results[0];
        assert_eq!(gr.qc_rejected_count, 1);
        assert_eq!(gr.qc_flags[3].reason, Some(TelemetryQcReason::RateSpike));
        assert_eq!(gr.accepted_t_ref_s, Some(0.0));
        assert_eq!(gr.accepted_t_cur_s, Some(7_200.0));
        assert_eq!(gr.interpolated_model_ref_m, Some(2.0));
        assert_eq!(gr.interpolated_model_cur_m, Some(3.0));
        assert_eq!(gr.innovation_m, Some(0.0));
        assert_eq!(rep.total_assimilation_storage_delta_m3, 0.0);
        assert_eq!(
            rep.updated_checkpoint.network_checkpoint.as_ref().unwrap().branch_volumes_m3,
            ckpt.network_checkpoint.as_ref().unwrap().branch_volumes_m3
        );
        assert_eq!(rep.updated_checkpoint.content_sha256, ckpt.content_sha256);
    }

    #[test]
    fn rejects_insufficient_span_stale_endpoint_outside_trajectory_and_non_monotonic_timestamps() {
        let net = two_component_network();
        let ckpt = make_checkpoint(&net, 2.0, 0.0);

        // Non-monotonic timestamp rejected in QC leaving only 1 accepted observation.
        let obs_nonmono = vec![
            StageObservation { time_s: 3_600.0, stage_m: 2.0 },
            StageObservation { time_s: 3_600.0, stage_m: 2.5 }, // duplicate timestamp
            StageObservation { time_s: 1_800.0, stage_m: 2.2 }, // backwards timestamp
        ];
        let flags = qc_stage_series(&obs_nonmono, &TelemetryQcConfig::default());
        assert!(flags[0].accepted);
        assert_eq!(flags[1].reason, Some(TelemetryQcReason::NonMonotonicTimestamp));
        assert_eq!(flags[2].reason, Some(TelemetryQcReason::NonMonotonicTimestamp));

        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 7_200.0, stage_m: 2.5 },
        ];

        // Insufficient span.
        let mut c_span = base_constraint(
            "g_span",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 1_800.0, stage_m: 2.5 },
            ],
            traj.clone(),
            0.04,
        );
        c_span.min_span_s = 3_600.0;

        // Stale endpoint.
        let mut c_stale = base_constraint(
            "g_stale",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 3_600.0, stage_m: 2.5 },
            ],
            traj.clone(),
            0.04,
        );
        c_stale.analysis_time_s = Some(10_800.0);
        c_stale.max_staleness_s = 3_600.0;

        // Outside model trajectory support.
        let c_oob = base_constraint(
            "g_oob",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 10_800.0, stage_m: 2.5 },
            ],
            traj,
            0.04,
        );

        let rep = run_relative_stage_assimilation(&base_spec(
            net,
            ckpt,
            vec![c_span, c_stale, c_oob],
            AssimilationMethod::NormalizedMultiGauge,
        ))
        .expect("assimilation");
        assert_eq!(
            rep.gauge_results[0].rejection_reason,
            Some(ConstraintRejectionReason::InsufficientSpan)
        );
        assert_eq!(
            rep.gauge_results[1].rejection_reason,
            Some(ConstraintRejectionReason::StaleEndpoint)
        );
        assert_eq!(
            rep.gauge_results[2].rejection_reason,
            Some(ConstraintRejectionReason::OutsideModelTrajectorySupport)
        );
        assert_eq!(rep.total_assimilation_storage_delta_m3, 0.0);
    }

    #[test]
    fn duplicate_gauge_invariance_and_a1_amplification() {
        let net = two_component_network();
        let ckpt = make_checkpoint(&net, 2.0, 0.0);
        let mk_con = |id: &str| {
            base_constraint(
                id,
                0,
                0,
                vec![
                    StageObservation { time_s: 0.0, stage_m: 2.0 },
                    StageObservation { time_s: 3_600.0, stage_m: 3.0 },
                ],
                vec![
                    TimedStage { time_s: 0.0, stage_m: 2.0 },
                    TimedStage { time_s: 3_600.0, stage_m: 2.0 },
                ],
                0.04,
            )
        };

        for method in [
            AssimilationMethod::NormalizedMultiGauge,
            AssimilationMethod::DistanceWeightedNormalized,
            AssimilationMethod::HydraulicTravelTime,
            AssimilationMethod::StorageBudgetConstrained,
            AssimilationMethod::RegularizedGraphLeastSquares,
        ] {
            let r1 = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                vec![mk_con("g0")],
                method,
            ))
            .expect("single");
            let r2 = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                vec![mk_con("g0"), mk_con("g1")],
                method,
            ))
            .expect("dup");
            assert!(
                (r1.gauge_results[0].applied_delta_eta_m - r2.gauge_results[0].applied_delta_eta_m)
                    .abs()
                    < 1e-12,
                "method {method:?} should be invariant to duplicate gauge"
            );
        }

        // A1 demonstrably amplifies duplicate observations.
        let a1_single = run_relative_stage_assimilation(&base_spec(
            net.clone(),
            ckpt.clone(),
            vec![mk_con("g0")],
            AssimilationMethod::IndependentScalarSequential,
        ))
        .expect("a1 single");
        let a1_dup = run_relative_stage_assimilation(&base_spec(
            net,
            ckpt,
            vec![mk_con("g0"), mk_con("g1")],
            AssimilationMethod::IndependentScalarSequential,
        ))
        .expect("a1 dup");
        assert!(
            a1_dup.total_assimilation_storage_delta_m3
                > 1.8 * a1_single.total_assimilation_storage_delta_m3
        );
    }

    #[test]
    fn permutation_invariance_across_simultaneous_methods() {
        let net = line_network_with_disconnected(6, 2_000.0);
        let ckpt = make_checkpoint(&net, 2.0, 0.0);
        let mk_con = |id: &str, ci: usize, obs_end: f64| {
            base_constraint(
                id,
                0,
                ci,
                vec![
                    StageObservation { time_s: 0.0, stage_m: 2.0 },
                    StageObservation { time_s: 3_600.0, stage_m: obs_end },
                ],
                vec![
                    TimedStage { time_s: 0.0, stage_m: 2.0 },
                    TimedStage { time_s: 3_600.0, stage_m: 2.0 },
                ],
                0.04,
            )
        };
        let forward = vec![
            mk_con("g_a", 0, 3.0),
            mk_con("g_b", 2, 1.4),
            mk_con("g_c", 5, 2.7),
        ];
        let mut reversed = forward.clone();
        reversed.reverse();

        for method in [
            AssimilationMethod::NormalizedMultiGauge,
            AssimilationMethod::NearestEligibleGauge,
            AssimilationMethod::DistanceWeightedNormalized,
            AssimilationMethod::HydraulicTravelTime,
            AssimilationMethod::StorageBudgetConstrained,
            AssimilationMethod::RegularizedGraphLeastSquares,
        ] {
            let rf = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                forward.clone(),
                method,
            ))
            .expect("forward");
            let rr = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                reversed.clone(),
                method,
            ))
            .expect("reversed");
            assert_eq!(
                rf.updated_checkpoint.content_sha256,
                rr.updated_checkpoint.content_sha256,
                "method {method:?} should be permutation-invariant"
            );
            assert!(
                (rf.total_assimilation_storage_delta_m3 - rr.total_assimilation_storage_delta_m3)
                    .abs()
                    < 1e-12
            );
        }
    }

    #[test]
    fn opposing_innovations_cancel_at_symmetric_midpoint() {
        let net = line_network_with_disconnected(3, 1_000.0);
        let ckpt = make_checkpoint(&net, 2.0, 0.0);
        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 3_600.0, stage_m: 2.0 },
        ];
        let constraints = vec![
            base_constraint(
                "g_pos",
                0,
                0,
                vec![
                    StageObservation { time_s: 0.0, stage_m: 2.0 },
                    StageObservation { time_s: 3_600.0, stage_m: 3.0 },
                ],
                traj.clone(),
                0.04,
            ),
            base_constraint(
                "g_neg",
                0,
                2,
                vec![
                    StageObservation { time_s: 0.0, stage_m: 2.0 },
                    StageObservation { time_s: 3_600.0, stage_m: 1.0 },
                ],
                traj,
                0.04,
            ),
        ];

        for method in [
            AssimilationMethod::NormalizedMultiGauge,
            AssimilationMethod::NearestEligibleGauge,
            AssimilationMethod::DistanceWeightedNormalized,
            AssimilationMethod::HydraulicTravelTime,
            AssimilationMethod::StorageBudgetConstrained,
            AssimilationMethod::RegularizedGraphLeastSquares,
        ] {
            let rep = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                constraints.clone(),
                method,
            ))
            .expect("opposing");
            let mid = rep
                .per_cell_corrections
                .iter()
                .find(|c| c.branch_index == 0 && c.cell_index == 1)
                .map(|c| c.delta_eta_m)
                .unwrap_or(0.0);
            assert!(
                mid.abs() < 1e-12,
                "method {method:?} midpoint should be 0.0 m, got {mid}"
            );
        }
    }

    #[test]
    fn repeated_gauges_along_river_stay_bounded_unlike_a1() {
        // 4 gauges spaced at 0, 5, 10, 15 km with +1.0 m innovation.
        let net = line_network_with_disconnected(4, 5_000.0);
        let ckpt = make_checkpoint(&net, 2.0, 0.0);
        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 3_600.0, stage_m: 2.0 },
        ];
        let constraints: Vec<RelativeStageConstraint> = (0..4)
            .map(|i| {
                base_constraint(
                    &format!("g{i}"),
                    0,
                    i,
                    vec![
                        StageObservation { time_s: 0.0, stage_m: 2.0 },
                        StageObservation { time_s: 3_600.0, stage_m: 3.0 },
                    ],
                    traj.clone(),
                    0.04,
                )
            })
            .collect();

        let a1 = run_relative_stage_assimilation(&base_spec(
            net.clone(),
            ckpt.clone(),
            constraints.clone(),
            AssimilationMethod::IndependentScalarSequential,
        ))
        .expect("a1");
        let a1_max = a1
            .per_cell_corrections
            .iter()
            .map(|c| c.delta_eta_m)
            .fold(0.0_f64, f64::max);
        assert!(a1_max > 0.75, "A1 should amplify beyond 0.75 m, got {a1_max}");

        for method in [
            AssimilationMethod::NormalizedMultiGauge,
            AssimilationMethod::NearestEligibleGauge,
            AssimilationMethod::DistanceWeightedNormalized,
            AssimilationMethod::HydraulicTravelTime,
            AssimilationMethod::StorageBudgetConstrained,
            AssimilationMethod::RegularizedGraphLeastSquares,
        ] {
            let mut spec = base_spec(net.clone(), ckpt.clone(), constraints.clone(), method);
            spec.length_scale_m = 10_000.0;
            spec.cutoff_m = 50_000.0;
            spec.travel_time_scale_s = Some(10_000.0);
            spec.travel_time_cutoff_s = Some(30_000.0);
            let rep = run_relative_stage_assimilation(&spec).expect("bounded");
            let max_dh = rep
                .per_cell_corrections
                .iter()
                .map(|c| c.delta_eta_m)
                .fold(0.0_f64, f64::max);
            assert!(
                max_dh <= 0.75 + 1e-12,
                "method {method:?} exceeded 0.75 m bound with {max_dh}"
            );
        }
    }

    #[test]
    fn disconnected_watershed_and_zero_innovation_across_all_methods() {
        let net = two_component_network();
        let ckpt = make_checkpoint(&net, 2.0, 1.25);
        let v_init = ckpt.network_checkpoint.as_ref().unwrap().branch_volumes_m3[1][0];
        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 3_600.0, stage_m: 2.4 },
        ];
        let pos_con = base_constraint(
            "g0",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 3_600.0, stage_m: 3.2 },
            ],
            traj.clone(),
            0.04,
        );
        let zero_con = base_constraint(
            "g0",
            0,
            0,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 3_600.0, stage_m: 2.4 },
            ],
            traj,
            0.04,
        );

        for method in ALL_METHODS {
            let rep_pos = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                vec![pos_con.clone()],
                method,
            ))
            .expect("pos");
            let p0_vol = rep_pos
                .updated_checkpoint
                .network_checkpoint
                .as_ref()
                .unwrap()
                .branch_volumes_m3[1][0];
            assert!(
                (p0_vol - v_init).abs() < 1e-12,
                "method {method:?} leaked onto disconnected watershed"
            );

            let rep_zero = run_relative_stage_assimilation(&base_spec(
                net.clone(),
                ckpt.clone(),
                vec![zero_con.clone()],
                method,
            ))
            .expect("zero");
            assert_eq!(
                rep_zero.updated_checkpoint.network_checkpoint.as_ref().unwrap().branch_volumes_m3,
                ckpt.network_checkpoint.as_ref().unwrap().branch_volumes_m3,
                "method {method:?} altered volumes on zero innovation"
            );
            assert_eq!(
                rep_zero.updated_checkpoint.network_checkpoint.as_ref().unwrap().branch_momenta_m4_per_s,
                ckpt.network_checkpoint.as_ref().unwrap().branch_momenta_m4_per_s,
                "method {method:?} altered momenta on zero innovation"
            );
            assert_eq!(rep_zero.updated_checkpoint.content_sha256, ckpt.content_sha256);
        }
    }

    #[test]
    fn storage_budget_enforced_strictly_for_a6_and_a7() {
        let net = line_network_with_disconnected(5, 2_000.0);
        let ckpt = make_checkpoint(&net, 2.0, 0.0);
        let traj = vec![
            TimedStage { time_s: 0.0, stage_m: 2.0 },
            TimedStage { time_s: 3_600.0, stage_m: 2.0 },
        ];
        let con = base_constraint(
            "g0",
            0,
            2,
            vec![
                StageObservation { time_s: 0.0, stage_m: 2.0 },
                StageObservation { time_s: 3_600.0, stage_m: 5.0 },
            ],
            traj,
            0.01,
        );

        for method in [
            AssimilationMethod::StorageBudgetConstrained,
            AssimilationMethod::RegularizedGraphLeastSquares,
        ] {
            let mut spec = base_spec(net.clone(), ckpt.clone(), vec![con.clone()], method);
            spec.p_f_m2 = 0.2;
            spec.max_gain = 1.0;
            spec.max_storage_fraction = Some(0.05);
            let rep = run_relative_stage_assimilation(&spec).expect("budgeted");
            let budget = 0.05 * rep.background_storage_m3;
            assert!(
                rep.total_assimilation_storage_delta_m3.abs() <= budget + 1e-9,
                "method {method:?} exceeded budget: {} > {}",
                rep.total_assimilation_storage_delta_m3.abs(),
                budget
            );
            assert!(rep.storage_delta_ratio <= 0.05 + 1e-12);
        }
    }
}
