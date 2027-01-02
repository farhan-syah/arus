//! Datum-invariant relative-stage assimilation with hydraulic network localization
//! and strict telemetry quality control.

use std::collections::{BTreeMap, VecDeque};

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
    RateSpike,
    FlatlineStuck,
    DatumResetStep,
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

    // Flag flatline stuck sensors FIRST (runs of >= flatline_min_samples identical finite readings).
    if cfg.flatline_min_samples >= 2 {
        let mut run_start = 0usize;
        while run_start < n {
            if !observations[run_start].stage_m.is_finite() {
                run_start += 1;
                continue;
            }
            let val = observations[run_start].stage_m;
            let mut run_end = run_start + 1;
            while run_end < n
                && observations[run_end].stage_m.is_finite()
                && (observations[run_end].stage_m - val).abs() <= 1e-12
            {
                run_end += 1;
            }
            if run_end - run_start >= cfg.flatline_min_samples {
                for f in &mut flags[run_start..run_end] {
                    if f.accepted {
                        f.accepted = false;
                        f.reason = Some(TelemetryQcReason::FlatlineStuck);
                    }
                }
            }
            run_start = run_end;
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
    let mut dist: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    let Some(anchor_br) = network.branches.get(anchor_branch) else {
        return dist;
    };
    if anchor_cell >= anchor_br.cells.len() || cutoff_m < 0.0 {
        return dist;
    }

    // Build undirected adjacency list over connected hydraulic branch cells and junctions.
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

    // Dijkstra / shortest-path traversal over hydraulic edges.
    let start = (anchor_branch, anchor_cell);
    dist.insert(start, 0.0);
    let mut queue: VecDeque<((usize, usize), f64)> = VecDeque::new();
    queue.push_back((start, 0.0));
    while let Some((node, d_cur)) = queue.pop_front() {
        if d_cur > *dist.get(&node).unwrap_or(&f64::INFINITY) {
            continue;
        }
        if let Some(nbrs) = adj.get(&node) {
            for &(nxt, w) in nbrs {
                let d_nxt = d_cur + w;
                if d_nxt <= cutoff_m && d_nxt + 1e-12 < *dist.get(&nxt).unwrap_or(&f64::INFINITY) {
                    dist.insert(nxt, d_nxt);
                    queue.push_back((nxt, d_nxt));
                }
            }
        }
    }
    dist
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
    /// Model reference stage at `t - tau` (matching the earliest accepted observation).
    pub model_ref_stage_m: f64,
    /// Model current stage at `t0` (matching the latest accepted observation).
    pub model_cur_stage_m: f64,
    /// Observation error variance (`m²`).
    pub r_obs_m2: f64,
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
    /// Maximum absolute stage correction (`m`) applied at any gauge anchor.
    pub max_correction_m: f64,
    /// Exponential hydraulic-distance localization scale (`m`).
    pub length_scale_m: f64,
    /// Hard hydraulic path cutoff distance (`m`).
    pub cutoff_m: f64,
    #[serde(default)]
    pub qc_config: TelemetryQcConfig,
}

/// Diagnostic summary for one assimilated gauge constraint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeAssimilationResult {
    pub gauge_id: String,
    pub branch_index: usize,
    pub cell_index: usize,
    pub qc_flags: Vec<TelemetryQcFlag>,
    pub qc_rejected_count: usize,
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
    pub gauge_results: Vec<GaugeAssimilationResult>,
    pub total_qc_rejected: usize,
    pub total_localized_cells: usize,
    pub total_assimilation_storage_delta_m3: f64,
    pub updated_checkpoint: ForecastCheckpoint,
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

    let p_f = spec.p_f_m2.max(0.0);
    let max_gain = spec.max_gain.clamp(0.0, 1.0);
    let max_corr = spec.max_correction_m.max(0.0);
    let length_scale = spec.length_scale_m.max(1.0);

    let mut gauge_results = Vec::with_capacity(spec.constraints.len());
    let mut total_qc_rejected = 0usize;
    let mut touched_cells: BTreeMap<(usize, usize), f64> = BTreeMap::new();
    let mut total_dv = 0.0_f64;

    for con in &spec.constraints {
        let qc_flags = qc_stage_series(&con.observations, &spec.qc_config);
        let rejected = qc_flags.iter().filter(|f| !f.accepted).count();
        total_qc_rejected += rejected;

        let accepted: Vec<&StageObservation> = con
            .observations
            .iter()
            .zip(qc_flags.iter())
            .filter(|(_, f)| f.accepted)
            .map(|(o, _)| o)
            .collect();

        if accepted.len() < 2
            || !con.model_ref_stage_m.is_finite()
            || !con.model_cur_stage_m.is_finite()
        {
            gauge_results.push(GaugeAssimilationResult {
                gauge_id: con.gauge_id.clone(),
                branch_index: con.branch_index,
                cell_index: con.cell_index,
                qc_flags,
                qc_rejected_count: rejected,
                delta_h_obs_m: None,
                delta_h_model_m: None,
                innovation_m: None,
                gain_k: 0.0,
                applied_delta_eta_m: 0.0,
                localized_cell_count: 0,
                assimilation_volume_delta_m3: 0.0,
            });
            continue;
        }

        let obs_ref = accepted.first().unwrap().stage_m;
        let obs_cur = accepted.last().unwrap().stage_m;
        let dh_obs = obs_cur - obs_ref;
        let dh_model = con.model_cur_stage_m - con.model_ref_stage_m;
        let innov = dh_obs - dh_model;
        let r_obs = con.r_obs_m2.max(1e-12);
        let gain_k = (p_f / (p_f + r_obs)).clamp(0.0, max_gain);
        let delta_eta = (gain_k * innov).clamp(-max_corr, max_corr);

        let dists = hydraulic_network_distances(
            &spec.network,
            con.branch_index,
            con.cell_index,
            spec.cutoff_m,
        );
        let mut gauge_dv = 0.0_f64;
        for (&(bi, ci), &d_m) in &dists {
            let w = (-d_m / length_scale).exp();
            let d_h = w * delta_eta;
            let cell_spec = &spec.network.branches[bi].cells[ci].spec;
            let v_before = net_ckpt.branch_volumes_m3[bi][ci].max(0.0);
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
            *touched_cells.entry((bi, ci)).or_insert(0.0) += dv;
        }
        total_dv += gauge_dv;
        gauge_results.push(GaugeAssimilationResult {
            gauge_id: con.gauge_id.clone(),
            branch_index: con.branch_index,
            cell_index: con.cell_index,
            qc_flags,
            qc_rejected_count: rejected,
            delta_h_obs_m: Some(dh_obs),
            delta_h_model_m: Some(dh_model),
            innovation_m: Some(innov),
            gain_k,
            applied_delta_eta_m: delta_eta,
            localized_cell_count: dists.len(),
            assimilation_volume_delta_m3: gauge_dv,
        });
    }

    updated_ckpt.content_sha256 = Some(compute_checkpoint_sha256(&updated_ckpt));

    Ok(RelativeStageAssimilationReport {
        gauge_results,
        total_qc_rejected,
        total_localized_cells: touched_cells.len(),
        total_assimilation_storage_delta_m3: total_dv,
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

    #[test]
    fn datum_invariance_and_zero_cross_watershed_leakage_and_trapezoidal_volume() {
        let net = two_component_network();
        let v_init = trapezoidal_cell_volume_m3(20.0, 1.5, 1_000.0, 2.0);
        let mk_ckpt = || ForecastCheckpoint {
            catchment_units: Vec::new(),
            network_checkpoint: Some(RiverNetworkCheckpoint {
                aquifer_storage_m: Vec::new(),
                root_zone_storage_m: None,
                branch_volumes_m3: vec![vec![v_init, v_init], vec![v_init]],
                branch_momenta_m4_per_s: vec![vec![0.0, 0.0], vec![0.0]],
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

        let run_offset = |offset_m: f64| {
            run_relative_stage_assimilation(&RelativeStageAssimilationSpec {
                network: net.clone(),
                checkpoint: mk_ckpt(),
                constraints: vec![RelativeStageConstraint {
                    gauge_id: "g0".to_owned(),
                    branch_index: 0,
                    cell_index: 0,
                    observations: vec![
                        StageObservation {
                            time_s: 0.0,
                            stage_m: 12.0 + offset_m,
                        },
                        StageObservation {
                            time_s: 3_600.0,
                            stage_m: 12.8 + offset_m,
                        },
                    ],
                    model_ref_stage_m: 12.0,
                    model_cur_stage_m: 12.2,
                    r_obs_m2: 0.04,
                }],
                p_f_m2: 0.04,
                max_gain: 0.8,
                max_correction_m: 1.0,
                length_scale_m: 5_000.0,
                cutoff_m: 10_000.0,
                qc_config: TelemetryQcConfig::default(),
            })
            .expect("assimilation")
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
        let v_init = trapezoidal_cell_volume_m3(20.0, 1.5, 1_000.0, 0.2);
        let mut ckpt = ForecastCheckpoint {
            catchment_units: Vec::new(),
            network_checkpoint: Some(RiverNetworkCheckpoint {
                aquifer_storage_m: Vec::new(),
                root_zone_storage_m: None,
                branch_volumes_m3: vec![vec![v_init, v_init], vec![v_init]],
                branch_momenta_m4_per_s: vec![vec![5.0, 5.0], vec![5.0]],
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

        let rep = run_relative_stage_assimilation(&RelativeStageAssimilationSpec {
            network: net,
            checkpoint: ckpt,
            constraints: vec![RelativeStageConstraint {
                gauge_id: "g0".to_owned(),
                branch_index: 0,
                cell_index: 0,
                observations: vec![
                    StageObservation { time_s: 0.0, stage_m: 10.5 },
                    StageObservation { time_s: 3_600.0, stage_m: 9.5 },
                ],
                model_ref_stage_m: 10.2,
                model_cur_stage_m: 10.2,
                r_obs_m2: 0.01,
            }],
            p_f_m2: 0.1,
            max_gain: 1.0,
            max_correction_m: 1.0,
            length_scale_m: 5_000.0,
            cutoff_m: 10_000.0,
            qc_config: TelemetryQcConfig::default(),
        })
        .expect("assimilation");
        let nckpt = rep.updated_checkpoint.network_checkpoint.as_ref().unwrap();
        assert_eq!(nckpt.branch_volumes_m3[0][0], 0.0);
        assert_eq!(nckpt.branch_momenta_m4_per_s[0][0], 0.0);
        assert_eq!(nckpt.branch_volumes_m3[0][1], 0.0);
        assert_eq!(nckpt.branch_momenta_m4_per_s[0][1], 0.0);
    }
}
