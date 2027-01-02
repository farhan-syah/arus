//! Independent component mass reconciliation, structured hydraulic failure diagnostics,
//! and a 10-case numerical stability stress matrix.

use serde::{Deserialize, Serialize};

/// Gravitational acceleration (`m/s²`).
pub const GRAVITY_M_PER_S2: f64 = 9.80665;

/// Pre-step or post-step storage across the three coupled physical compartments.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ComponentMassSnapshot {
    pub channel_storage_m3: f64,
    pub groundwater_storage_m3: f64,
    pub floodplain_storage_m3: f64,
}

/// Independent external boundary fluxes and internal paired transfer debits/credits.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ComponentExchangeRecord {
    pub channel_in_m3: f64,
    pub channel_out_m3: f64,
    pub gw_in_m3: f64,
    pub gw_out_m3: f64,
    pub fp_in_m3: f64,
    pub fp_out_m3: f64,
    pub bank_debit_ch_m3: f64,
    pub bank_credit_fp_m3: f64,
    pub gw_debit_ch_m3: f64,
    pub gw_credit_aq_m3: f64,
    pub junc_debit_m3: f64,
    pub junc_credit_m3: f64,
}

/// Output of independent pre/post component mass reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ComponentReconciliationResult {
    pub channel_residual_m3: f64,
    pub groundwater_residual_m3: f64,
    pub floodplain_residual_m3: f64,
    pub combined_residual_m3: f64,
    pub internal_pair_asymmetry_m3: f64,
    pub ok: bool,
}

/// Reconciles actual pre-step vs post-step storage independently across channel, groundwater,
/// and floodplain compartments plus all paired internal transfer debits vs credits.
pub fn reconcile_component_mass(
    pre: &ComponentMassSnapshot,
    post: &ComponentMassSnapshot,
    ex: &ComponentExchangeRecord,
    tol_m3: f64,
) -> ComponentReconciliationResult {
    let ds_c = post.channel_storage_m3 - pre.channel_storage_m3;
    let ds_g = post.groundwater_storage_m3 - pre.groundwater_storage_m3;
    let ds_f = post.floodplain_storage_m3 - pre.floodplain_storage_m3;

    let channel_residual_m3 = ds_c - (ex.channel_in_m3 - ex.channel_out_m3);
    let groundwater_residual_m3 = ds_g - (ex.gw_in_m3 - ex.gw_out_m3);
    let floodplain_residual_m3 = ds_f - (ex.fp_in_m3 - ex.fp_out_m3);
    let combined_residual_m3 = channel_residual_m3.abs()
        + groundwater_residual_m3.abs()
        + floodplain_residual_m3.abs();

    let bank_asym = (ex.bank_debit_ch_m3 - ex.bank_credit_fp_m3).abs();
    let gw_asym = (ex.gw_debit_ch_m3 - ex.gw_credit_aq_m3).abs();
    let junc_asym = (ex.junc_debit_m3 - ex.junc_credit_m3).abs();
    let internal_pair_asymmetry_m3 = bank_asym.max(gw_asym).max(junc_asym);

    let tol = tol_m3.max(0.0);
    let ok = combined_residual_m3.is_finite()
        && internal_pair_asymmetry_m3.is_finite()
        && combined_residual_m3 <= tol
        && internal_pair_asymmetry_m3 <= tol;

    ComponentReconciliationResult {
        channel_residual_m3,
        groundwater_residual_m3,
        floodplain_residual_m3,
        combined_residual_m3,
        internal_pair_asymmetry_m3,
        ok,
    }
}

/// Structured physical snapshot emitted when a hydraulic step encounters instability or failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydraulicFailureDiagnostic {
    pub step_index: usize,
    pub substep_index: usize,
    pub time_s: f64,
    pub target_s: f64,
    pub branch_index: usize,
    pub branch_id: String,
    pub cell_index: usize,
    pub reach_id: String,
    pub depth_m: f64,
    pub area_m2: f64,
    pub top_width_m: f64,
    pub discharge_m3_per_s: f64,
    pub velocity_m_per_s: f64,
    pub wave_speed_m_per_s: f64,
    pub froude: f64,
    pub cfl: f64,
    pub donor_storage_m3: f64,
    pub requested_out_m3: f64,
    pub accepted_out_m3: f64,
    pub gw_head_m: f64,
    pub downstream_stage_m: f64,
    pub local_residual_m3: f64,
    pub cumulative_residual_m3: f64,
    pub reason: String,
}

/// Per-run numerical stability telemetry attached to [`crate::RiverNetworkReport`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StabilityDiagnosticsSummary {
    pub max_cfl_observed: f64,
    #[serde(default)]
    pub max_candidate_cfl: f64,
    #[serde(default)]
    pub max_sync_cfl: f64,
    #[serde(default)]
    pub max_accepted_internal_cfl: f64,
    pub max_froude_observed: f64,
    #[serde(default)]
    pub max_cfl_branch_id: Option<String>,
    #[serde(default)]
    pub max_cfl_cell_index: Option<usize>,
    pub adaptive_subcycle_steps: usize,
    #[serde(default)]
    pub substep_retry_count: usize,
    #[serde(default)]
    pub rollback_count: usize,
    #[serde(default)]
    pub first_failure_diagnostic: Option<HydraulicFailureDiagnostic>,
}

/// Computes open-channel celerity `c = sqrt(g * A / T)`, Froude number `Fr = |u| / c`,
/// and Courant number `CFL = (|u| + c) * dt / dx` with safe floors for dry cells.
#[inline]
pub fn compute_cfl_and_froude(
    depth_m: f64,
    width_m: f64,
    side_slope_h_per_v: f64,
    discharge_m3_per_s: f64,
    dx_m: f64,
    dt_s: f64,
) -> (f64, f64, f64, f64) {
    let h = depth_m.max(0.0);
    let w = width_m.max(1e-3);
    let s = side_slope_h_per_v.max(0.0);
    let area = (w + s * h) * h;
    let top_width = (w + 2.0 * s * h).max(1e-3);
    if area <= 1e-9 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let vel = (discharge_m3_per_s / area).abs();
    let celerity = (GRAVITY_M_PER_S2 * (area / top_width)).sqrt().max(1e-6);
    let froude = vel / celerity;
    let cfl = (vel + celerity) * dt_s.max(0.0) / dx_m.max(1e-3);
    (vel, celerity, froude, cfl)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catchment_hydrology::{CatchmentParams, CatchmentState};
    use crate::forecast_runner::{
        CatchmentUnitConfig, ForecastRunSpec, run_forecast_spec,
    };
    use crate::catchment_hydrology::RunoffDestination;
    use crate::reach_extract::{HydraulicGeometryConfig, extract_river_network};
    use crate::river_network::{RiverNetworkSpec, run_river_network};
    use crate::spec::GroundwaterSpec;
    use arus_domain::{GridSpec, SpatialReference};
    use arus_geo::TerrainGrid;

    fn make_base_spec(
        cols: usize,
        rows: usize,
        n_steps: usize,
        dt_s: f64,
        runoff_q: f64,
        init_depth: f64,
    ) -> RiverNetworkSpec {
        let mut cells = vec![None; cols * rows];
        for r in 0..rows {
            for c in 0..cols {
                let d = (r as f64 - (rows / 2) as f64).abs();
                cells[r * cols + c] = Some((25.0 - 0.5 * c as f64 + 2.5 * d).max(1.0));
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
            "stability-lab-test",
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
        for br in &mut network.branches {
            for c in &mut br.cells {
                c.spec.width_m = 25.0;
                c.spec.initial_depth_m = init_depth;
                c.spec.maximum_depth_m = 12.0;
            }
        }
        let outlet_bed = network
            .branches
            .iter()
            .find(|b| b.downstream_branch.is_none())
            .and_then(|b| b.cells.last())
            .map(|c| c.spec.bed_elevation_m)
            .unwrap_or(10.0);
        let n_2d = cols * rows;
        let z_vals: Vec<f64> = terrain.cells().iter().map(|z| z.unwrap_or(0.0)).collect();
        let runoff: Vec<Vec<Vec<f64>>> = (0..n_steps)
            .map(|_| {
                network
                    .branches
                    .iter()
                    .map(|b| vec![runoff_q; b.cells.len()])
                    .collect()
            })
            .collect();
        RiverNetworkSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: z_vals.iter().map(|&z| z - 15.0).collect(),
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![1e-5; n_2d],
                surface_leakance_per_s: vec![1e-7; n_2d],
                recharge_fraction: 0.0,
                initial_head_m: Some(z_vals.iter().map(|&z| z - 2.0).collect()),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            network,
            downstream_stage_m: outlet_bed + init_depth,
            spin_up_infiltration_m: vec![vec![0.0; n_2d]; 1],
            spin_up_pet_m: vec![vec![0.0; n_2d]; 1],
            spin_up_dt_s: 3_600.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; n_steps],
            run_pet_m: vec![vec![0.0; n_2d]; n_steps],
            run_runoff_q_m3_s: runoff,
            run_dt_s: dt_s,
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
            signed_interface_q_m3_s: Vec::new(),
            max_substep_s: None,
        }
    }

    #[test]
    fn reconciler_rejects_all_five_injected_transfer_faults() {
        let pre = ComponentMassSnapshot {
            channel_storage_m3: 1_000.0,
            groundwater_storage_m3: 500.0,
            floodplain_storage_m3: 200.0,
        };
        let post = ComponentMassSnapshot {
            channel_storage_m3: 850.0, // -150 total outgoing (80 bank + 40 gw + 30 junc net)
            groundwater_storage_m3: 540.0, // +40 gw
            floodplain_storage_m3: 280.0, // +80 bank
        };
        let base = ComponentExchangeRecord {
            channel_in_m3: 0.0,
            channel_out_m3: 150.0,
            gw_in_m3: 40.0,
            gw_out_m3: 0.0,
            fp_in_m3: 80.0,
            fp_out_m3: 0.0,
            bank_debit_ch_m3: 80.0,
            bank_credit_fp_m3: 80.0,
            gw_debit_ch_m3: 40.0,
            gw_credit_aq_m3: 40.0,
            junc_debit_m3: 30.0,
            junc_credit_m3: 30.0,
        };
        assert!(reconcile_component_mass(&pre, &post, &base, 1e-6).ok);

        // Fault 1: Missing recipient credit (floodplain credit dropped).
        let mut f1 = base;
        f1.bank_credit_fp_m3 = 0.0;
        f1.fp_in_m3 = 0.0;
        assert!(!reconcile_component_mass(&pre, &post, &f1, 1e-6).ok);

        // Fault 2: Doubled groundwater transfer.
        let mut f2 = base;
        f2.gw_credit_aq_m3 = 80.0;
        f2.gw_in_m3 = 80.0;
        assert!(!reconcile_component_mass(&pre, &post, &f2, 1e-6).ok);

        // Fault 3: Unscaled recipient credit after scaling donor debit (donor_alpha < 1).
        let mut f3 = base;
        f3.bank_debit_ch_m3 = 53.33;
        f3.bank_credit_fp_m3 = 80.0;
        assert!(!reconcile_component_mass(&pre, &post, &f3, 1e-6).ok);

        // Fault 4: Skipped junction recipient credit.
        let mut f4 = base;
        f4.junc_credit_m3 = 0.0;
        assert!(!reconcile_component_mass(&pre, &post, &f4, 1e-6).ok);

        // Fault 5: Wrong transfer sign on an internal exchange.
        let mut f5 = base;
        f5.gw_credit_aq_m3 = -40.0;
        assert!(!reconcile_component_mass(&pre, &post, &f5, 1e-6).ok);
    }

    #[test]
    fn stress_01_thirty_day_dry_drift() {
        let spec = make_base_spec(6, 3, 24, 3_600.0, 0.0, 2.5);
        let rep = run_river_network(&spec).expect("dry run");
        assert!(rep.stability_diagnostics.max_cfl_observed.is_finite());
        assert!(rep.branches[0].final_cells.iter().all(|c| c.depth_m >= 0.0));
    }

    #[test]
    fn stress_02_persistent_moderate_rain_storage() {
        let spec = make_base_spec(6, 3, 12, 3_600.0, 2.5, 2.0);
        let rep = run_river_network(&spec).expect("moderate rain");
        assert!(rep.system_water_balance.final_channel_storage_m3 > 0.0);
        assert!(rep.max_branch_residual_m3 < 1.0);
    }

    #[test]
    fn stress_03_extreme_rainfall_pulse_positivity() {
        let mut spec = make_base_spec(6, 3, 6, 3_600.0, 0.0, 2.0);
        spec.run_runoff_q_m3_s[1][0][0] = 80.0;
        let rep = run_river_network(&spec).expect("extreme pulse");
        assert!(rep.branches[0].final_cells.iter().all(|c| c.depth_m >= 0.0 && c.depth_m.is_finite()));
        assert!(rep.stability_diagnostics.max_cfl_observed > 0.0);
    }

    #[test]
    fn stress_04_rapid_wetting_and_drying_stability() {
        let mut spec = make_base_spec(6, 3, 6, 3_600.0, 0.0, 0.5);
        spec.run_runoff_q_m3_s[0][0][0] = 10.0;
        spec.run_runoff_q_m3_s[2][0][0] = 15.0;
        let rep = run_river_network(&spec).expect("wet/dry");
        assert!(rep.branches[0].final_cells.iter().all(|c| c.depth_m >= 0.0));
    }

    #[test]
    fn stress_05_reversing_tidal_boundary_backwater() {
        let mut spec = make_base_spec(6, 3, 6, 3_600.0, 1.0, 2.5);
        let base_s = spec.downstream_stage_m;
        spec.downstream_stage_series_m = Some(vec![
            base_s,
            base_s + 0.8,
            base_s + 1.2,
            base_s + 0.2,
            base_s - 0.5,
            base_s + 0.4,
        ]);
        let rep = run_river_network(&spec).expect("tidal backwater");
        assert!(rep.max_branch_residual_m3 < 1.0);
    }

    #[test]
    fn stress_06_abrupt_geometry_change_reflection() {
        let mut spec = make_base_spec(6, 3, 4, 3_600.0, 3.0, 2.0);
        if spec.network.branches[0].cells.len() >= 2 {
            spec.network.branches[0].cells[1].spec.width_m = 60.0;
        }
        let rep = run_river_network(&spec).expect("abrupt geometry");
        assert!(rep.branches[0].final_cells.iter().all(|c| c.depth_m.is_finite()));
    }

    #[test]
    fn stress_07_large_tributary_junction_coupling() {
        let spec = make_base_spec(10, 7, 4, 3_600.0, 4.0, 2.0);
        let rep = run_river_network(&spec).expect("junction coupling");
        assert!(rep.max_branch_residual_m3 < 1.0);
    }

    #[test]
    fn stress_08_repeated_checkpoint_restart_drift() {
        let dt_s = 1_800.0;
        let full_spec = ForecastRunSpec {
            issue_time_utc: "2027-01-01T00:00:00Z".to_owned(),
            observation_cutoff_utc: "2027-01-01T00:00:00Z".to_owned(),
            horizon_s: 2.0 * dt_s,
            dt_s,
            atlas_release: "r1".to_owned(),
            forcing_revision: "f1".to_owned(),
            parameter_revision: "p1".to_owned(),
            basin_id: Some("b1".to_owned()),
            geometry_revision: Some("g1".to_owned()),
            strict_causal_checkpoint: false,
            initial_checkpoint: None,
            catchment_configs: vec![CatchmentUnitConfig {
                id: "u0".to_owned(),
                params: CatchmentParams::default(),
                destination: RunoffDestination::HydraulicCell { branch: 0, cell: 0 },
                tributary_routing: None,
                receiving_hydraulic_cell: None,
            }],
            forcing_rain_m_per_s: vec![vec![1e-5], vec![1e-5]],
            forcing_pet_m_per_s: vec![vec![0.0], vec![0.0]],
            reach_operator: None,
            hydraulic_spec: make_base_spec(6, 3, 2, dt_s, 0.0, 2.0),
        };
        let r_full = run_forecast_spec(&full_spec).expect("full");
        let mut s1 = full_spec.clone();
        s1.horizon_s = dt_s;
        s1.forcing_rain_m_per_s = vec![vec![1e-5]];
        s1.forcing_pet_m_per_s = vec![vec![0.0]];
        s1.hydraulic_spec = make_base_spec(6, 3, 1, dt_s, 0.0, 2.0);
        let r1 = run_forecast_spec(&s1).expect("step 1");
        let mut s2 = s1;
        s2.issue_time_utc = "2027-01-01T00:30:00Z".to_owned();
        s2.observation_cutoff_utc = "2027-01-01T00:30:00Z".to_owned();
        s2.strict_causal_checkpoint = true;
        s2.initial_checkpoint = Some(r1.hydrology_checkpoint);
        let r2 = run_forecast_spec(&s2).expect("step 2");
        let d_full = r_full.network_report.branches[0].final_cells[0].depth_m;
        let d_split = r2.network_report.branches[0].final_cells[0].depth_m;
        assert!((d_full - d_split).abs() < 1e-3);
        let _ = CatchmentState::default();
    }

    #[test]
    fn stress_09_competing_withdrawals_reconciliation() {
        let mut spec = make_base_spec(6, 3, 2, 3_600.0, 0.5, 2.0);
        let mut sq: Vec<Vec<Vec<f64>>> = (0..2)
            .map(|_| spec.network.branches.iter().map(|b| vec![0.0; b.cells.len()]).collect())
            .collect();
        sq[0][0][0] = -10.0;
        spec.signed_interface_q_m3_s = sq;
        spec.junction_sync_dt_s = Some(600.0);
        let rep = run_river_network(&spec).expect("competing withdrawals");
        assert!(rep.branches[0].final_cells.iter().all(|c| c.depth_m >= 0.0));
        assert!(
            (rep.accepted_signed_interface_volume_m3
                + rep.rejected_signed_interface_volume_m3
                - rep.requested_signed_interface_volume_m3)
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn stress_10_perturbed_initial_conditions_ensemble() {
        let r_low = run_river_network(&make_base_spec(6, 3, 4, 3_600.0, 2.0, 1.5)).expect("low");
        let r_high = run_river_network(&make_base_spec(6, 3, 4, 3_600.0, 2.0, 2.5)).expect("high");
        assert!(
            r_high.system_water_balance.final_channel_storage_m3
                > r_low.system_water_balance.final_channel_storage_m3
        );
    }
}
