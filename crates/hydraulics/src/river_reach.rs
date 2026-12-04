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
use hydr::coupling::{
    RiverAquiferCoupler, RiverAquiferLink, SurfaceChannelBatch, SurfaceChannelConfig,
    SurfaceChannelForcingInterval, SurfaceChannelInitialState, SurfaceChannelLink,
    SurfaceChannelReach, SurfaceChannelReachForcing, SurfaceChannelSetup,
};
use hydr::forcing::WaterAmount;
use hydr::model::{CellState, FlowState};
use hydr::soil::{LandModel, SoilState};
use hydr::solver::{
    BoundaryConditions, ForcingInterval, ForcingSchedule, GroundwaterConfig, InitialState,
    RootZoneConfig, SolverConfig, SolverSetup, UnconfinedAquifer,
};
use hydr::storage::LevelPoolConfig;
use hydr::structures::WeirApplicability;
use serde::{Deserialize, Serialize};

use crate::runtime::{ReferenceRuntime, reference_cpu_client};
use crate::spec::GroundwaterSpec;
use crate::surface::domain_from_terrain;

/// Geometry and riverbed conductance for one ordered 1D channel cell along a river mainstem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReachCellSpec {
    pub id: String,
    pub length_m: f64,
    /// Clear bed bottom width in metres (`> 0`).
    pub width_m: f64,
    /// Symmetric trapezoidal bank side slope `H / V >= 0` (`0.0` = rectangular).
    #[serde(default)]
    pub side_slope_h_per_v: f64,
    pub bed_elevation_m: f64,
    pub maximum_depth_m: f64,
    pub manning_n: f64,
    pub initial_depth_m: f64,
    pub aquifer_cell: usize,
    pub conductance_m2_per_s: f64,
}

impl ReachCellSpec {
    /// Cross-sectional flow area in m² at depth `depth_m >= 0`.
    pub fn section_area_m2(&self, depth_m: f64) -> f64 {
        let h = depth_m.max(0.0);
        let z = self.side_slope_h_per_v.max(0.0);
        (self.width_m + z * h) * h
    }

    /// Exact depth in metres for flow area `area_m2 >= 0` (cancellation-free Citardauq formula).
    pub fn depth_from_area_m(&self, area_m2: f64) -> f64 {
        let a = area_m2.max(0.0);
        let b = self.width_m.max(1e-6);
        let z = self.side_slope_h_per_v.max(0.0);
        2.0 * a / (b + (b * b + 4.0 * z * a).sqrt())
    }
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
    /// When `true`, couples the 1D mainstem to the 2D shallow-water floodplain via broad-crested
    /// bank-overtopping weirs (`SurfaceChannelBatch`) so excess stage spills onto the 2D surface.
    #[serde(default)]
    pub enable_floodplain_spill: bool,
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
    #[serde(default)]
    pub total_channel_to_floodplain_m3: f64,
    #[serde(default)]
    pub total_floodplain_to_channel_m3: f64,
    #[serde(default)]
    pub floodplain_wet_cells: usize,
    #[serde(default)]
    pub floodplain_max_depth_m: f64,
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
    let zero_surf = vec![0.0; n_2d];
    let cell_area_m2 = grid.dx_m * grid.dy_m;
    let dt = spec.run_dt_s;
    let last_bed = spec.cells[m_1d - 1].bed_elevation_m;
    let right_depth_m = (spec.downstream_stage_m - last_bed).max(0.05);
    let mut total_tributary_exfiltration_m3 = 0.0;

    let (
        accepted_time_s,
        channel_steps,
        channel_residual_m3,
        total_channel_to_floodplain_m3,
        total_floodplain_to_channel_m3,
        floodplain_wet_cells,
        floodplain_max_depth_m,
        final_state,
    ) = if spec.enable_floodplain_spill {
        let total_run_s = (spec.run_infiltration_m.len() as f64 * dt).max(dt);
        let active = domain.active();
        let land = LandModel::impervious(&domain);
        let soil =
            SoilState::initialized(&land).map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let flow_cells: Vec<CellState> = active
            .iter()
            .map(|_| CellState {
                h: 0.0,
                qx: 0.0,
                qy: 0.0,
            })
            .collect();
        let flow =
            FlowState::new(&domain, flow_cells).map_err(|e| ModelError::InvalidInput(e.to_string()))?;
        let boundaries = BoundaryConditions::impermeable_walls();
        let surf_forcing = ForcingSchedule::new(
            &domain,
            &boundaries,
            vec![ForcingInterval {
                start: 0.0,
                end: total_run_s,
                rain: vec![0.0; n_2d],
                potential_evaporation: vec![0.0; n_2d],
                withdrawal: vec![0.0; n_2d],
                boundaries: Vec::new(),
            }],
        )
        .map_err(|e| ModelError::InvalidInput(e.to_string()))?;

        let reach_id = "mainstem".to_owned();
        let surf_beds = domain.bed();
        let bank_links: Vec<SurfaceChannelLink> = spec
            .cells
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                if !active.get(c.aquifer_cell).copied().unwrap_or(false) {
                    return false;
                }
                // Attach 2D floodplain bank weirs only on alluvial valley/plain reaches (slope <= 1%),
                // keeping steep mountain bedrock gorges confined to the 1D channel.
                let slope = if *i + 1 < m_1d {
                    ((c.bed_elevation_m - spec.cells[*i + 1].bed_elevation_m)
                        / c.length_m.max(1.0))
                    .abs()
                } else if *i > 0 {
                    ((spec.cells[*i - 1].bed_elevation_m - c.bed_elevation_m)
                        / spec.cells[*i - 1].length_m.max(1.0))
                    .abs()
                } else {
                    0.0
                };
                slope <= 0.01
            })
            .map(|(i, c)| {
                let z_surf = surf_beds[c.aquifer_cell];
                let crest_m = z_surf.max(c.bed_elevation_m + c.initial_depth_m + 0.25);
                SurfaceChannelLink {
                    id: format!("bank-{}", c.id),
                    surface_cell: c.aquifer_cell,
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
                    mapping_evidence: "DEM-colocated mainstem bank link".to_owned(),
                }
            })
            .collect();

        let setup = SurfaceChannelSetup {
            surface: SolverSetup {
                domain: domain.clone(),
                land,
                boundaries,
                forcing: surf_forcing,
                config: SolverConfig {
                    max_step: 300.0,
                    ..SolverConfig::default()
                },
            },
            reaches: vec![SurfaceChannelReach {
                id: reach_id.clone(),
                definition: reach_def,
            }],
            links: bank_links,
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
            storage_exclusion_evidence: "incised 1D channel below 2D floodplain bed".to_owned(),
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
            reaches: vec![(
                reach_id.clone(),
                ChannelInitialState {
                    time_s: 0.0,
                    volume_m3: init_vol,
                    longitudinal_momentum_m4_per_s: vec![0.0; m_1d],
                },
            )],
            pools: Vec::new(),
            runoff: Vec::new(),
        };

        let mut batch = SurfaceChannelBatch::<ReferenceRuntime>::new(
            reference_cpu_client(),
            setup,
            initial,
        )
        .map_err(|e| ModelError::Engine(e.to_string()))?;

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

            let state = batch
                .reach(&reach_id)
                .ok_or_else(|| ModelError::Engine("missing mainstem reach".to_owned()))?
                .state()
                .map_err(|e| ModelError::Engine(e.to_string()))?;
            let stages: Vec<f64> = state
                .iter()
                .zip(&spec.cells)
                .map(|(st, c)| st.stage_m.unwrap_or(c.bed_elevation_m))
                .collect();
            let avail_vols: Vec<f64> = state.iter().map(|st| 0.20 * st.volume_m3).collect();
            let transfers = coupler
                .exchange_step(&stages, &avail_vols, dt)
                .map_err(|e| ModelError::Engine(e.to_string()))?;

            let mut lateral_inputs = Vec::with_capacity(2 * m_1d);
            for (i, c) in spec.cells.iter().enumerate() {
                let q_in_raw = runoff_q[i].max(0.0)
                    + trib_exfil_q[i]
                    + transfers[i].groundwater_to_river_m3 / dt;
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
            while batch.time() < target_s - 1e-9 {
                let forcing = SurfaceChannelForcingInterval {
                    start_s: batch.time(),
                    end_s: target_s,
                    reaches: vec![SurfaceChannelReachForcing {
                        reach_id: reach_id.clone(),
                        left: Some(ChannelBoundary::Wall),
                        right: Some(ChannelBoundary::Exterior {
                            depth_m: right_depth_m,
                            velocity_m_per_s: 0.0,
                        }),
                        lateral_inputs: lateral_inputs.clone(),
                    }],
                    pool_sources: None,
                    pool_inflows: Vec::new(),
                    runoff: Vec::new(),
                };
                batch = batch
                    .trial_to(target_s, &forcing)
                    .map_err(|e| ModelError::Engine(e.to_string()))?
                    .into_next();
            }
        }

        let final_state = batch
            .reach(&reach_id)
            .ok_or_else(|| ModelError::Engine("missing mainstem reach".to_owned()))?
            .state()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        let bank_ledgers = batch
            .link_ledgers()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        let ch_to_fp: f64 = bank_ledgers.iter().map(|l| l.channel_to_surface_m3).sum();
        let fp_to_ch: f64 = bank_ledgers.iter().map(|l| l.surface_to_channel_m3).sum();
        let surf_flow = batch
            .surface()
            .state()
            .map_err(|e| ModelError::Engine(e.to_string()))?;
        let mut wet_cells = 0usize;
        let mut max_fp_d = 0.0f64;
        for cell in surf_flow.cells() {
            if cell.h >= 0.05 {
                wet_cells += 1;
            }
            if cell.h > max_fp_d {
                max_fp_d = cell.h;
            }
        }
        let residual = batch
            .ledger()
            .map_err(|e| ModelError::Engine(e.to_string()))?
            .residual_m3;
        (
            batch.time(),
            batch.accepted_steps(),
            residual,
            ch_to_fp,
            fp_to_ch,
            wet_cells,
            max_fp_d,
            final_state,
        )
    } else {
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
                let q_in_raw = runoff_q[i].max(0.0)
                    + trib_exfil_q[i]
                    + transfers[i].groundwater_to_river_m3 / dt;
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
        (
            reach.time(),
            reach.accepted_steps(),
            reach.ledger().residual_m3,
            0.0,
            0.0,
            0,
            0.0,
            final_state,
        )
    };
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
        accepted_time_s,
        channel_steps,
        channel_residual_m3,
        total_gw_to_river_m3,
        total_river_to_gw_m3,
        total_tributary_exfiltration_m3,
        total_channel_to_floodplain_m3,
        total_floodplain_to_channel_m3,
        floodplain_wet_cells,
        floodplain_max_depth_m,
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
                side_slope_h_per_v: 0.0,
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
            enable_floodplain_spill: false,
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

    #[test]
    fn coupled_3way_bank_spill_routes_excess_onto_2d_floodplain_conservatively() {
        // Low-bank floodplain where elevated storm inflow overtops the 1D channel onto the 2D grid.
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: 4,
                rows: 3,
                dx_m: 1_000.0,
                dy_m: 1_000.0,
            },
            SpatialReference {
                projected_crs: "EPSG:3857".to_owned(),
                vertical_datum: "MSL".to_owned(),
                origin_m: [0.0, 0.0],
            },
            "unit-test-3way",
            vec![
                Some(14.0), Some(13.5), Some(13.0), Some(12.5),
                Some(12.0), Some(11.5), Some(11.0), Some(10.5),
                Some(14.0), Some(13.5), Some(13.0), Some(12.5),
            ],
        )
        .unwrap();

        let n_2d = 12;
        let cells: Vec<ReachCellSpec> = (0..4)
            .map(|i| ReachCellSpec {
                id: format!("c{i}"),
                length_m: 1_000.0,
                width_m: 25.0,
                side_slope_h_per_v: 0.0,
                bed_elevation_m: 10.0 - 0.5 * i as f64,
                maximum_depth_m: 12.0,
                manning_n: 0.04,
                initial_depth_m: 1.5,
                aquifer_cell: 4 + i,
                conductance_m2_per_s: 1.0,
            })
            .collect();

        let spec = RiverReachAquiferSpec {
            terrain,
            groundwater: GroundwaterSpec {
                aquifer_bottom_m: vec![0.0; n_2d],
                specific_yield: vec![0.15; n_2d],
                hydraulic_conductivity_m_per_s: vec![2e-4; n_2d],
                surface_leakance_per_s: vec![0.0; n_2d],
                recharge_fraction: 1.0,
                initial_head_m: Some(vec![11.0; n_2d]),
                constant_head_m: None,
                allow_losing_seepage: false,
                step_interval_s: 0.0,
                root_zone: None,
            },
            cells,
            downstream_stage_m: 10.0,
            spin_up_infiltration_m: Vec::new(),
            spin_up_pet_m: Vec::new(),
            spin_up_dt_s: 86_400.0,
            run_infiltration_m: vec![vec![0.0; n_2d]; 3],
            run_pet_m: vec![vec![0.0; n_2d]; 3],
            run_runoff_q_m3_s: vec![vec![120.0; 4]; 3],
            run_dt_s: 3_600.0,
            cell_to_reach: None,
            enable_floodplain_spill: true,
        };

        let report = run_river_aquifer_reach(&spec).expect("3-way coupled run succeeds");
        assert!((report.accepted_time_s - 3.0 * 3_600.0).abs() < 1e-6);
        assert!(report.channel_residual_m3.abs() < 1.0);
        assert!(
            report.total_channel_to_floodplain_m3 > 0.0,
            "overbank stage must spill onto 2D floodplain"
        );
        assert!(
            report.floodplain_max_depth_m > 0.01,
            "2D floodplain must record spilled water depth"
        );
    }
}
