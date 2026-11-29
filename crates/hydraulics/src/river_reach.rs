//! Coupled 1D Saint-Venant river reach + 2D unconfined Darcy aquifer simulation driver.
//!
//! Runs an optional independent multi-month subsurface spin-up to establish antecedent
//! root-zone moisture and floodplain water-table heads, then advances a 1D river reach
//! coupled conservatively to the 2D aquifer via bidirectional conductance exchange.

use arus_geo::TerrainGrid;
use arus_model_api::{ModelError, Result};
use hydr::channel::{
    ChannelBoundary, ChannelConfig, ChannelForcingInterval, ChannelGeometry, ChannelInitialState,
    ChannelLateralBinding, ChannelLateralDirection, ChannelLateralInput, ChannelReach,
    ChannelReachDefinition, RectangularChannelCell,
};
use hydr::coupling::{RiverAquiferCoupler, RiverAquiferLink};
use hydr::forcing::WaterAmount;
use hydr::solver::{GroundwaterConfig, RootZoneConfig, UnconfinedAquifer};
use serde::{Deserialize, Serialize};

use crate::runtime::{ReferenceRuntime, reference_cpu_client};
use crate::spec::GroundwaterSpec;
use crate::surface::domain_from_terrain;

/// Geometry and riverbed conductance for one ordered 1D channel cell along a river mainstem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReachCellSpec {
    pub id: String,
    pub length_m: f64,
    pub width_m: f64,
    pub bed_elevation_m: f64,
    pub maximum_depth_m: f64,
    pub manning_n: f64,
    pub initial_depth_m: f64,
    pub aquifer_cell: usize,
    pub conductance_m2_per_s: f64,
}

/// Complete specification for a coupled 1D river reach + 2D unconfined aquifer run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverReachAquiferSpec {
    pub terrain: TerrainGrid,
    pub groundwater: GroundwaterSpec,
    pub cells: Vec<ReachCellSpec>,
    pub downstream_stage_m: f64,
    pub spin_up_infiltration_m: Vec<Vec<f64>>,
    pub spin_up_pet_m: Vec<Vec<f64>>,
    pub spin_up_dt_s: f64,
    pub run_infiltration_m: Vec<Vec<f64>>,
    pub run_pet_m: Vec<Vec<f64>>,
    /// Per-interval lateral surface runoff inflow per reach cell in m³/s (`run_runoff_q_m3_s[step][cell]`).
    pub run_runoff_q_m3_s: Vec<Vec<f64>>,
    pub run_dt_s: f64,
    /// Optional 2D-cell-to-1D-reach mapping from DEM drainage extraction. When provided,
    /// hillslope/tributary aquifer exfiltration routes conservatively into its receiving reach cell.
    #[serde(default)]
    pub cell_to_reach: Option<Vec<Option<usize>>>,
}

/// Final hydraulic and groundwater state at one ordered 1D reach cell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReachCellOutput {
    pub id: String,
    pub bed_elevation_m: f64,
    pub depth_m: f64,
    pub stage_m: f64,
    pub discharge_m3_per_s: f64,
    pub aquifer_head_m: f64,
    pub cumulative_gw_to_river_m3: f64,
    pub cumulative_river_to_gw_m3: f64,
}

/// Summary report emitted by [`run_river_aquifer_reach`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RiverReachAquiferReport {
    pub accepted_time_s: f64,
    pub channel_steps: usize,
    pub channel_residual_m3: f64,
    pub total_gw_to_river_m3: f64,
    pub total_river_to_gw_m3: f64,
    pub total_tributary_exfiltration_m3: f64,
    pub final_cells: Vec<ReachCellOutput>,
}

/// Runs an optional subsurface spin-up followed by a coupled 1D Saint-Venant + 2D Darcy aquifer simulation.
pub fn run_river_aquifer_reach(spec: &RiverReachAquiferSpec) -> Result<RiverReachAquiferReport> {
    let grid = spec.terrain.grid();
    let n_2d = spec.terrain.cells().len();
    let m_1d = spec.cells.len();
    if m_1d == 0 {
        return Err(ModelError::InvalidInput(
            "river reach must contain at least one cell".to_owned(),
        ));
    }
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

    if !spec.spin_up_infiltration_m.is_empty() {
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

    let aquifer = build_aq(&gw)?;
    let capacity_m: Vec<f64> = domain
        .bed()
        .iter()
        .zip(&gw.aquifer_bottom_m)
        .zip(&gw.specific_yield)
        .map(|((&bed, &zb), &sy)| (sy * (bed - zb)).max(0.0))
        .collect();
    let links: Vec<RiverAquiferLink> = spec
        .cells
        .iter()
        .enumerate()
        .map(|(i, c)| RiverAquiferLink {
            id: format!("link-{}", c.id),
            aquifer_cell: c.aquifer_cell,
            reach_index: 0,
            channel_cell: i,
            riverbed_elevation_m: c.bed_elevation_m,
            conductance_m2_per_s: c.conductance_m2_per_s,
        })
        .collect();
    let mut coupler = RiverAquiferCoupler::new(
        aquifer,
        grid.dx_m * grid.dy_m,
        capacity_m,
        links,
    )
    .map_err(|e| ModelError::InvalidInput(e.to_string()))?;

    let mut rect_cells = Vec::with_capacity(m_1d);
    let mut bindings = Vec::with_capacity(2 * m_1d);
    let mut init_vol = Vec::with_capacity(m_1d);
    for c in &spec.cells {
        rect_cells.push(RectangularChannelCell {
            id: c.id.clone(),
            length_m: c.length_m,
            width_m: c.width_m,
            bed_elevation_m: c.bed_elevation_m,
            maximum_depth_m: c.maximum_depth_m,
            manning_n: c.manning_n,
        });
        bindings.push(ChannelLateralBinding {
            boundary_id: format!("in-{}", c.id),
            cell_id: c.id.clone(),
            direction: ChannelLateralDirection::Inflow,
            ownership_assertion: "coupled runoff and aquifer baseflow inflow".to_owned(),
        });
        bindings.push(ChannelLateralBinding {
            boundary_id: format!("out-{}", c.id),
            cell_id: c.id.clone(),
            direction: ChannelLateralDirection::Withdrawal,
            ownership_assertion: "coupled aquifer losing-reach seepage withdrawal".to_owned(),
        });
        init_vol.push(c.initial_depth_m.max(0.0) * c.width_m * c.length_m);
    }

    let reach_def = ChannelReachDefinition {
        vertical_datum: spec.terrain.reference().vertical_datum.clone(),
        provenance: "coupled 1D reach".to_owned(),
        geometry: ChannelGeometry::Rectangular { cells: rect_cells },
        lateral_bindings: bindings,
        config: ChannelConfig {
            max_step: 300.0,
            ..ChannelConfig::default()
        },
    };
    let mut reach = ChannelReach::<ReferenceRuntime>::new(
        reference_cpu_client(),
        reach_def,
        ChannelInitialState {
            time_s: 0.0,
            volume_m3: init_vol,
            longitudinal_momentum_m4_per_s: vec![0.0; m_1d],
        },
    )
    .map_err(|e| ModelError::Engine(e.to_string()))?;

    let zero_surf = vec![0.0; n_2d];
    let cell_area_m2 = grid.dx_m * grid.dy_m;
    let dt = spec.run_dt_s;
    let mut total_tributary_exfiltration_m3 = 0.0;
    for step_idx in 0..spec.run_infiltration_m.len() {
        let infil = &spec.run_infiltration_m[step_idx];
        let pet = &spec.run_pet_m[step_idx];
        let runoff_q = &spec.run_runoff_q_m3_s[step_idx];

        let gw_step = coupler.step_aquifer(infil, pet, &zero_surf, dt);
        let mut trib_exfil_q = vec![0.0; m_1d];
        if let Some(mapping) = &spec.cell_to_reach {
            for (j, &exfil_m) in gw_step.exfiltrated_m.iter().enumerate() {
                if exfil_m > 0.0 {
                    if let Some(Some(r_idx)) = mapping.get(j) {
                        if *r_idx < m_1d {
                            let vol_m3 = exfil_m * cell_area_m2;
                            total_tributary_exfiltration_m3 += vol_m3;
                            trib_exfil_q[*r_idx] += vol_m3 / dt;
                        }
                    }
                }
            }
        }

        let state = reach
            .state()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        let stages: Vec<f64> = state
            .iter()
            .zip(&spec.cells)
            .map(|(st, c)| st.stage_m.unwrap_or(c.bed_elevation_m))
            .collect();
        // Cap donor volume offered to 1-hour losing-reach seepage so sub-hourly channel
        // drainage cannot exhaust donor storage while preserving exact coupler mass balance.
        let avail_vols: Vec<f64> = state.iter().map(|st| 0.20 * st.volume_m3).collect();
        let transfers = coupler
            .exchange_step(&stages, &avail_vols, dt)
            .map_err(|e| ModelError::Engine(e.to_string()))?;

        let mut lateral_inputs = Vec::with_capacity(2 * m_1d);
        for (i, c) in spec.cells.iter().enumerate() {
            let q_in_raw =
                runoff_q[i].max(0.0) + trib_exfil_q[i] + transfers[i].groundwater_to_river_m3 / dt;
            let q_out_raw = transfers[i].river_to_groundwater_m3 / dt;
            let q_in = if q_in_raw > 1.0e-6 { q_in_raw } else { 0.0 };
            let q_out = if q_out_raw > 1.0e-6 { q_out_raw } else { 0.0 };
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

        let target_s = (step_idx + 1) as f64 * dt;
        let last_bed = spec.cells[m_1d - 1].bed_elevation_m;
        let right_depth_m = (spec.downstream_stage_m - last_bed).max(0.05);
        while reach.time() < target_s - 1e-9 {
            let forcing = ChannelForcingInterval {
                start_s: reach.time(),
                end_s: target_s,
                left: ChannelBoundary::Wall,
                right: ChannelBoundary::Exterior {
                    depth_m: right_depth_m,
                    velocity_m_per_s: 0.0,
                },
                lateral_inputs: lateral_inputs.clone(),
            };
            reach = reach
                .step(target_s, &forcing)
                .map_err(|e| ModelError::Engine(e.to_string()))?
                .next;
        }
    }

    let final_state = reach
        .state()
        .map_err(|e| ModelError::Engine(e.to_string()))?;
    let heads = coupler.aquifer_head_m();
    let ledgers = coupler.link_ledgers();
    let mut total_gw_to_river_m3 = 0.0;
    let mut total_river_to_gw_m3 = 0.0;
    let final_cells: Vec<ReachCellOutput> = spec
        .cells
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let st = &final_state[i];
            let lg = &ledgers[i];
            total_gw_to_river_m3 += lg.groundwater_to_river_m3;
            total_river_to_gw_m3 += lg.river_to_groundwater_m3;
            ReachCellOutput {
                id: c.id.clone(),
                bed_elevation_m: c.bed_elevation_m,
                depth_m: st.depth_m,
                stage_m: st.stage_m.unwrap_or(c.bed_elevation_m),
                discharge_m3_per_s: st.discharge_m3_per_s,
                aquifer_head_m: heads[c.aquifer_cell],
                cumulative_gw_to_river_m3: lg.groundwater_to_river_m3,
                cumulative_river_to_gw_m3: lg.river_to_groundwater_m3,
            }
        })
        .collect();

    Ok(RiverReachAquiferReport {
        accepted_time_s: reach.time(),
        channel_steps: reach.accepted_steps(),
        channel_residual_m3: reach.ledger().residual_m3,
        total_gw_to_river_m3,
        total_river_to_gw_m3,
        total_tributary_exfiltration_m3,
        final_cells,
    })
}

#[cfg(test)]
mod tests {
    use arus_domain::{GridSpec, SpatialReference};
    use arus_geo::TerrainGrid;

    use super::*;
    use crate::spec::RootZoneSpec;

    #[test]
    fn spin_up_and_coupled_reach_conserves_mass_and_sustains_baseflow() {
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: 4,
                rows: 1,
                dx_m: 1_000.0,
                dy_m: 1_000.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "unit-test",
            vec![Some(20.0), Some(18.0), Some(16.0), Some(14.0)],
        )
        .unwrap();

        let cells: Vec<ReachCellSpec> = (0..4)
            .map(|i| ReachCellSpec {
                id: format!("c{i}"),
                length_m: 1_000.0,
                width_m: 30.0,
                bed_elevation_m: 16.0 - 2.0 * i as f64,
                maximum_depth_m: 10.0,
                manning_n: 0.035,
                initial_depth_m: 1.0,
                aquifer_cell: i,
                conductance_m2_per_s: 1.0,
            })
            .collect();

        let spec = RiverReachAquiferSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![4.0, 2.0, 0.0, -2.0],
                specific_yield: vec![0.15; 4],
                hydraulic_conductivity_m_per_s: vec![2e-4; 4],
                surface_leakance_per_s: vec![0.0; 4],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![18.5, 16.5, 14.5, 12.5]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: Some(RootZoneSpec {
                    root_depth_m: vec![1.0; 4],
                    porosity: vec![0.45; 4],
                    field_capacity: vec![0.30; 4],
                    wilting_point: vec![0.12; 4],
                    percolation_k_m_per_s: vec![1e-5; 4],
                    percolation_exponent: 2.0,
                    initial_moisture_m: Some(vec![0.32; 4]),
                }),
            },
            cells,
            downstream_stage_m: 11.0,
            spin_up_infiltration_m: vec![vec![0.015; 4]; 5],
            spin_up_pet_m: vec![vec![0.004; 4]; 5],
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.001; 4]; 6],
            run_pet_m: vec![vec![0.0002; 4]; 6],
            run_runoff_q_m3_s: vec![vec![2.0; 4]; 6],
            run_dt_s: 3_600.0,
            cell_to_reach: None,
        };

        let report = run_river_aquifer_reach(&spec).expect("coupled reach run succeeds");
        assert!((report.accepted_time_s - 6.0 * 3_600.0).abs() < 1e-6);
        assert!(report.channel_residual_m3.abs() < 1e-2);
        assert!(
            report.total_gw_to_river_m3 > 0.0,
            "elevated water table must sustain positive baseflow into the river"
        );
        for cell in &report.final_cells {
            assert!(cell.depth_m > 0.0 && cell.depth_m.is_finite());
            assert!(cell.stage_m >= cell.bed_elevation_m);
        }
    }
}
