use std::path::PathBuf;

use arus_domain::{GridSpec, RunClassification, SpatialReference};
use arus_geo::TerrainGrid;
use arus_hydraulics::{
    CoastalForcing, DrainageControlSpec, DrainageSurchargeSpec, FrameCaptureConfig, LandSpec,
    RainIntervalSpec, SpatialOrderSpec, SurfaceF32RunSpec, SurfaceRunSpec, SwmmDrainageEngine,
    SwmmDrainageSpec, check_volume_conservation,
};
use arus_jobs::{CancellationToken, StepBudget};

#[test]
fn surface_f32_screening_matches_closed_basin_rain_within_f32_envelope() -> Result<(), String> {
    let terrain = TerrainGrid::new(
        GridSpec {
            columns: 3,
            rows: 3,
            dx_m: 10.0,
            dy_m: 10.0,
        },
        SpatialReference {
            projected_crs: "synthetic-metric-plane".to_owned(),
            vertical_datum: "synthetic-datum".to_owned(),
            origin_m: [0.0, 0.0],
        },
        "f32-screening-test",
        vec![Some(0.0); 9],
    )
    .map_err(|e| e.to_string())?;

    let spec = SurfaceF32RunSpec {
        run_id: "f32-rain-1".to_owned(),
        classification: RunClassification::NumericalDemonstration,
        terrain,
        uniform_manning_n: 0.03,
        initial_depth_m: 0.0,
        uniform_rain_m_per_s: 1e-4,
        uniform_evap_m_per_s: 0.0,
        uniform_withdrawal_m_per_s: 0.0,
        target_time_s: 60.0,
        max_steps: 500,
        spatial_order: Default::default(),
    };

    let report = spec.execute().map_err(|e| e.to_string())?;
    assert_eq!(report.precision, "f32-screening");
    assert_eq!(report.accepted_time_s, 60.0);
    assert!(
        (report.max_depth_m - 0.006).abs() < 1e-5,
        "max_depth_m={}",
        report.max_depth_m
    );
    assert!(
        report.residual_m3.abs() < 1e-4,
        "residual_m3={}",
        report.residual_m3
    );
    Ok(())
}

#[test]
fn swmm_drainage_spec_validates_offline_and_reports_missing_worker_binary() -> Result<(), String> {
    let spec = SwmmDrainageSpec {
        inp_content: "[TITLE]\nSynthetic urban drainage test\n[OPTIONS]\nSURCHARGE_METHOD EXTRAN\n"
            .to_owned(),
        vertical_datum: "synthetic-datum".to_owned(),
        surcharge_method: DrainageSurchargeSpec::Extran,
        control_authority: DrainageControlSpec::NativeSwmm,
        worker_binary: PathBuf::from("/nonexistent/swmm-drainage-worker"),
        provenance: "synthetic swmm validation test".to_owned(),
        surcharge_evidence: "EXTRAN surcharge declared in .inp".to_owned(),
    };

    let report = spec.check().map_err(|e| e.to_string())?;
    assert_eq!(report.surcharge_method, "extran");
    assert_eq!(report.control_authority, "native-swmm");
    assert!(!report.worker_binary_exists);
    assert_eq!(report.inp_sha256.len(), 64);

    // Opening with a missing worker binary returns an actionable error without panicking.
    assert!(SwmmDrainageEngine::open(&spec).is_err());

    // Empty .inp is rejected during offline validation.
    let mut bad = spec;
    bad.inp_content = "   ".to_owned();
    assert!(bad.check().is_err());
    Ok(())
}

#[test]
fn f64_vs_f32_conformance_closed_basin_and_sloping_overland_flow() -> Result<(), String> {
    let cases = [
        ("closed-flat", vec![Some(0.0); 36]),
        (
            "sloping-overland",
            (0..6)
                .flat_map(|r| (0..6).map(move |c| Some(1.0 - 0.12 * (c as f64) - 0.04 * (r as f64))))
                .collect(),
        ),
    ];

    for (label, cells) in cases {
        let terrain = TerrainGrid::new(
            GridSpec {
                columns: 6,
                rows: 6,
                dx_m: 10.0,
                dy_m: 10.0,
            },
            SpatialReference {
                projected_crs: "synthetic-metric-plane".to_owned(),
                vertical_datum: "synthetic-datum".to_owned(),
                origin_m: [0.0, 0.0],
            },
            label,
            cells,
        )
        .map_err(|e| e.to_string())?;

        let rain_m_per_s = 1.0e-4;
        let duration_s = 120.0;

        let f64_spec = SurfaceRunSpec {
            run_id: format!("f64-{label}"),
            classification: RunClassification::NumericalDemonstration,
            terrain: terrain.clone(),
            uniform_manning_n: 0.035,
            land: LandSpec::UniformImpervious,
            initial_depth_m: 0.0,
            open_faces: Vec::new(),
            forcing: vec![RainIntervalSpec {
                start_s: 0.0,
                end_s: duration_s,
                uniform_rain_m_per_s: rain_m_per_s,
                boundaries: Vec::new(),
            }],
            target_time_s: duration_s,
            max_steps: 4_000,
            probes: Vec::new(),
            threshold_m: 0.01,
            hysteresis_m: 0.002,
            recession_persistence_s: 5.0,
            coastal: None,
        };
        let mut f64_engine = f64_spec.build_engine().map_err(|e| e.to_string())?;
        f64_engine
            .advance_to(duration_s, StepBudget::new(4_000))
            .map_err(|e| e.to_string())?;
        let f64_budget = f64_engine.water_budget();
        let f64_depths = f64_engine.current_depths_m().map_err(|e| e.to_string())?;
        let f64_max_depth = f64_depths.iter().copied().fold(0.0_f64, f64::max);

        assert!(
            check_volume_conservation(f64_budget.residual_m3, f64_budget.inputs_m3, 1e-6, 1e-9),
            "{label}: F64 conservation failed residual={} inputs={}",
            f64_budget.residual_m3,
            f64_budget.inputs_m3
        );

        let f32_spec = SurfaceF32RunSpec {
            run_id: format!("f32-{label}"),
            classification: RunClassification::NumericalDemonstration,
            terrain,
            uniform_manning_n: 0.035,
            initial_depth_m: 0.0,
            uniform_rain_m_per_s: rain_m_per_s as f32,
            uniform_evap_m_per_s: 0.0,
            uniform_withdrawal_m_per_s: 0.0,
            target_time_s: duration_s,
            max_steps: 4_000,
            spatial_order: SpatialOrderSpec::SecondOrderMuscl,
        };
        let f32_report = f32_spec.execute().map_err(|e| e.to_string())?;

        assert!(
            check_volume_conservation(f32_report.residual_m3, f32_report.rain_m3, 1e-2, 1e-3),
            "{label}: F32 conservation failed residual={} rain={}",
            f32_report.residual_m3,
            f32_report.rain_m3
        );

        let storage_diff = (f64_budget.storage_change_m3 - f32_report.final_storage_m3).abs();
        assert!(
            check_volume_conservation(storage_diff, f64_budget.inputs_m3, 1e-2, 5e-3),
            "{label}: F64 vs F32 storage mismatch f64={} f32={}",
            f64_budget.storage_change_m3,
            f32_report.final_storage_m3
        );
        let depth_diff = (f64_max_depth - f32_report.max_depth_m).abs();
        if label == "closed-flat" {
            assert!(
                depth_diff <= 1e-4,
                "{label}: F64 vs F32 max_depth mismatch f64={f64_max_depth} f32={}",
                f32_report.max_depth_m
            );
        } else {
            let mean_depth = rain_m_per_s * duration_s;
            assert!(
                f64_max_depth > mean_depth * 2.0 && f32_report.max_depth_m > mean_depth * 2.0,
                "{label}: expected downslope accumulation above mean={mean_depth}m, got f64={f64_max_depth}m f32={}m",
                f32_report.max_depth_m
            );
        }
    }
    Ok(())
}

#[test]
fn surface_engine_set_coastal_forcing_and_wind_shift_segments_no_duplicate_frames()
-> Result<(), String> {
    let terrain = TerrainGrid::new(
        GridSpec {
            columns: 6,
            rows: 4,
            dx_m: 20.0,
            dy_m: 20.0,
        },
        SpatialReference {
            projected_crs: "synthetic-metric-plane".to_owned(),
            vertical_datum: "synthetic-datum".to_owned(),
            origin_m: [0.0, 0.0],
        },
        "wind-shift-test",
        vec![Some(0.0); 24],
    )
    .map_err(|e| e.to_string())?;

    let spec = SurfaceRunSpec {
        run_id: "wind-shift-1".to_owned(),
        classification: RunClassification::NumericalDemonstration,
        terrain,
        uniform_manning_n: 0.025,
        land: LandSpec::UniformImpervious,
        initial_depth_m: 0.5,
        open_faces: Vec::new(),
        forcing: vec![RainIntervalSpec {
            start_s: 0.0,
            end_s: 120.0,
            uniform_rain_m_per_s: 0.0,
            boundaries: Vec::new(),
        }],
        target_time_s: 120.0,
        max_steps: 4_000,
        probes: Vec::new(),
        threshold_m: 0.1,
        hysteresis_m: 0.01,
        recession_persistence_s: 5.0,
        coastal: None,
    };

    let mut engine = spec.build_engine().map_err(|e| e.to_string())?;
    let east_wind = CoastalForcing {
        wind_x_m_per_s: 20.0,
        wind_y_m_per_s: 0.0,
        ..CoastalForcing::default()
    };
    let west_wind = CoastalForcing {
        wind_x_m_per_s: -20.0,
        wind_y_m_per_s: 0.0,
        ..CoastalForcing::default()
    };
    engine
        .set_coastal_forcing(east_wind)
        .map_err(|e| e.to_string())?;
    assert_eq!(engine.coastal_forcing().wind_x_m_per_s, 20.0);

    let token = CancellationToken::new();
    let (summary, series) = engine
        .advance_segments_with_frames_and_progress(
            &[(60.0, east_wind), (120.0, west_wind)],
            StepBudget::new(4_000),
            &token,
            FrameCaptureConfig {
                frame_interval_s: 20.0,
                max_frames: 24,
                threshold_m: 0.1,
                wgs84_bounds: [0.0, 0.0, 0.01, 0.01],
                terrain_provenance: "wind-shift-test".to_owned(),
            },
            |_, _| {},
        )
        .map_err(|e| e.to_string())?;

    assert!((summary.accepted_time_s - 120.0).abs() < 1e-6);
    assert_eq!(engine.coastal_forcing().wind_x_m_per_s, -20.0);
    assert!(series.frames.len() >= 4);
    for pair in series.frames.windows(2) {
        assert!(
            pair[1].time_s > pair[0].time_s + 1e-5,
            "duplicate or non-monotonic boundary frame: t0={}, t1={}",
            pair[0].time_s,
            pair[1].time_s
        );
    }
    Ok(())
}
