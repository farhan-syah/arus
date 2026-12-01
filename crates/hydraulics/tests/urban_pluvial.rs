use arus_domain::{GridSpec, RunClassification, SpatialReference};
use arus_geo::TerrainGrid;
use arus_hydraulics::{
    LandCoverClass, LandSpec, MM_PER_HR_TO_M_PER_S, RainIntervalSpec, SurfacePhysicsOverrides,
    SurfaceRunSpec, derive_urban_hydraulics,
};
use arus_jobs::StepBudget;

fn synthetic_urban_bowl(cols: usize, rows: usize, dx_m: f64, relief_m: f64) -> TerrainGrid {
    let cx = (cols as f64 - 1.0) * 0.5;
    let cy = (rows as f64 - 1.0) * 0.5;
    let r_max = (cx * cx + cy * cy).sqrt().max(1.0);
    let mut cells = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let dx = col as f64 - cx;
            let dy = row as f64 - cy;
            let r_norm = (dx * dx + dy * dy).sqrt() / r_max;
            cells.push(Some(relief_m * r_norm * r_norm));
        }
    }
    TerrainGrid::new(
        GridSpec {
            columns: cols,
            rows,
            dx_m,
            dy_m: dx_m,
        },
        SpatialReference {
            projected_crs: "EPSG:3857".to_owned(),
            vertical_datum: "local-datum".to_owned(),
            origin_m: [0.0, 0.0],
        },
        "synthetic-urban-bowl",
        cells,
    )
    .unwrap_or_else(|e| unreachable!("valid synthetic urban bowl: {e}"))
}

#[test]
fn routine_rain_below_urban_drain_capacity_produces_zero_ponding() {
    let cols = 8;
    let rows = 8;
    let dx_m = 30.0;
    let n = cols * rows;
    let classes = vec![LandCoverClass::BuiltUp.code(); n];
    let urban = derive_urban_hydraulics(&classes, 30.0);

    let rain_m_per_s = 14.0 / MM_PER_HR_TO_M_PER_S;
    let spec = SurfaceRunSpec {
        run_id: "urban-routine-rain".to_owned(),
        classification: RunClassification::NumericalDemonstration,
        terrain: synthetic_urban_bowl(cols, rows, dx_m, 0.5),
        uniform_manning_n: 0.025,
        land: LandSpec::SpatiallyVaryingModifiedGreenAmpt {
            suction_m: 0.11,
            conductivity_m_per_s: urban.ks_m_per_s.clone(),
            maximum_deficit: 0.25,
        },
        initial_depth_m: 0.0,
        open_faces: Vec::new(),
        forcing: vec![RainIntervalSpec {
            start_s: 0.0,
            end_s: 3600.0,
            uniform_rain_m_per_s: rain_m_per_s,
            boundaries: Vec::new(),
        }],
        target_time_s: 3600.0,
        max_steps: 20_000,
        probes: Vec::new(),
        threshold_m: 0.05,
        hysteresis_m: 0.01,
        recession_persistence_s: 60.0,
        coastal: None,
    };

    let mut engine = spec
        .build_engine_with_overrides(SurfacePhysicsOverrides {
            manning_n_per_cell: Some(&urban.manning_n),
            drainage_capacity_m_per_s: Some(&urban.drainage_capacity_m_per_s),
            ..SurfacePhysicsOverrides::default()
        })
        .unwrap_or_else(|e| unreachable!("build urban engine: {e}"));

    let summary = engine
        .advance_to(3600.0, StepBudget::new(20_000))
        .unwrap_or_else(|e| unreachable!("advance routine rain: {e}"));
    assert!((summary.accepted_time_s - 3600.0).abs() < 1e-6);

    let depths = engine
        .current_depths_m()
        .unwrap_or_else(|e| unreachable!("read depths: {e}"));
    let max_depth = depths.iter().copied().fold(0.0_f64, f64::max);
    assert!(
        max_depth < 1e-12,
        "expected 0.00 m ponding under 14 mm/hr rain with 30 mm/hr drain capacity, got {max_depth}"
    );

    let budget = engine.water_budget();
    assert!(
        budget.residual_m3.abs() < 1e-4,
        "expected mass residual < 1e-4 m^3, got {}",
        budget.residual_m3
    );
    let expected_rain_vol = (n as f64) * dx_m * dx_m * rain_m_per_s * 3600.0;
    assert!(
        (budget.outputs_m3 - expected_rain_vol).abs() < 1e-4,
        "expected storm drains to remove full rainfall volume {expected_rain_vol}, got {}",
        budget.outputs_m3
    );
}

#[test]
fn cloudburst_over_urban_bowl_ponds_then_drains_smoothly() {
    let cols = 15;
    let rows = 15;
    let dx_m = 30.0;
    let n = cols * rows;
    let classes = vec![LandCoverClass::BuiltUp.code(); n];
    let urban = derive_urban_hydraulics(&classes, 30.0);

    let burst_rain_m_per_s = 60.0 / MM_PER_HR_TO_M_PER_S;
    let spec = SurfaceRunSpec {
        run_id: "urban-cloudburst-bowl".to_owned(),
        classification: RunClassification::NumericalDemonstration,
        terrain: synthetic_urban_bowl(cols, rows, dx_m, 2.0),
        uniform_manning_n: 0.025,
        land: LandSpec::SpatiallyVaryingModifiedGreenAmpt {
            suction_m: 0.11,
            conductivity_m_per_s: urban.ks_m_per_s.clone(),
            maximum_deficit: 0.25,
        },
        initial_depth_m: 0.0,
        open_faces: Vec::new(),
        forcing: vec![
            RainIntervalSpec {
                start_s: 0.0,
                end_s: 3600.0,
                uniform_rain_m_per_s: burst_rain_m_per_s,
                boundaries: Vec::new(),
            },
            RainIntervalSpec {
                start_s: 3600.0,
                end_s: 14_400.0,
                uniform_rain_m_per_s: 0.0,
                boundaries: Vec::new(),
            },
        ],
        target_time_s: 14_400.0,
        max_steps: 50_000,
        probes: Vec::new(),
        threshold_m: 0.05,
        hysteresis_m: 0.01,
        recession_persistence_s: 60.0,
        coastal: None,
    };

    let mut engine = spec
        .build_engine_with_overrides(SurfacePhysicsOverrides {
            manning_n_per_cell: Some(&urban.manning_n),
            drainage_capacity_m_per_s: Some(&urban.drainage_capacity_m_per_s),
            ..SurfacePhysicsOverrides::default()
        })
        .unwrap_or_else(|e| unreachable!("build urban bowl engine: {e}"));

    // Phase 1: 1-hour 60 mm/hr cloudburst over 30 mm/hr drains.
    let burst = engine
        .advance_to(3600.0, StepBudget::new(25_000))
        .unwrap_or_else(|e| unreachable!("advance cloudburst: {e}"));
    assert!((burst.accepted_time_s - 3600.0).abs() < 1e-6);

    let center_idx = (rows / 2) * cols + (cols / 2);
    let burst_depths = engine
        .current_depths_m()
        .unwrap_or_else(|e| unreachable!("read burst depths: {e}"));
    let burst_center_h = burst_depths[center_idx];
    let burst_max_h = burst_depths.iter().copied().fold(0.0_f64, f64::max);
    assert!(
        burst_center_h > 0.05 && burst_max_h < 2.0,
        "expected realistic urban bowl ponding during 60 mm/hr burst, got center={burst_center_h} m, max={burst_max_h} m"
    );
    let burst_volume_m3: f64 = burst_depths.iter().sum::<f64>() * dx_m * dx_m;
    let burst_budget = engine.water_budget();
    assert!(
        burst_budget.residual_m3.abs() < 1e-4,
        "burst mass residual {} exceeds 1e-4 m^3",
        burst_budget.residual_m3
    );

    // Phase 2: 3-hour dry recession at 30 mm/hr drain capacity (up to 0.09 m local drawdown).
    let recession = engine
        .advance_to(14_400.0, StepBudget::new(25_000))
        .unwrap_or_else(|e| unreachable!("advance recession: {e}"));
    assert!((recession.accepted_time_s - 14_400.0).abs() < 1e-6);

    let final_depths = engine
        .current_depths_m()
        .unwrap_or_else(|e| unreachable!("read final depths: {e}"));
    let final_center_h = final_depths[center_idx];
    let final_volume_m3: f64 = final_depths.iter().sum::<f64>() * dx_m * dx_m;
    assert!(
        final_center_h < burst_center_h - 0.05,
        "expected bowl center to drain smoothly at ~30 mm/hr after rain stops: burst={burst_center_h} m, final={final_center_h} m"
    );
    assert!(
        final_volume_m3 < burst_volume_m3 * 0.5,
        "expected total ponded volume to drain by >50% during 3 h recession: burst={burst_volume_m3} m^3, final={final_volume_m3} m^3"
    );
    let final_budget = engine.water_budget();
    assert!(
        final_budget.residual_m3.abs() < 1e-4,
        "final mass residual {} exceeds 1e-4 m^3",
        final_budget.residual_m3
    );
}
