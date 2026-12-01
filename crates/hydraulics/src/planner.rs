//! Multi-fidelity execution planner selecting model tier, grid resolution, and compute backend.
//!
//! Decisions are driven by required resolution, active cell count, terrain and drainage
//! complexity, forecast horizon, requested interventions, and available hardware limits rather
//! than domain width alone.

use arus_api_types::{
    ComputeBackend, ExecutionPlanDecision, ExecutionPlanRequest, FidelityLevel,
};

const DEFAULT_MAX_WEBGPU_CELLS: usize = 65_536;
const DEFAULT_MAX_SERVER_CELLS: usize = 16_384;
const DEFAULT_WASM_CPU_CELLS: usize = 4_096;
const WORKSTATION_CUDA_MAX_CELLS: usize = 1_048_576;
const COARSE_CELL_WARNING_DX_M: f64 = 50.0;
const HIGH_RES_DRAINAGE_DX_M: f64 = 15.0;
const CATCHMENT_MIN_SPAN_M: f64 = 20_000.0;
const REGIONAL_SCREENING_MIN_SPAN_M: f64 = 100_000.0;
const LONG_HORIZON_HOURS: f64 = 48.0;

/// Stateless planner mapping a requested simulation envelope and hardware profile to an
/// [`ExecutionPlanDecision`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ExecutionPlanner;

impl ExecutionPlanner {
    /// Plans fidelity level, grid dimensions, compute backend, allowed interventions, and
    /// scientific guardrails for `req`.
    #[must_use]
    pub fn plan(req: &ExecutionPlanRequest) -> ExecutionPlanDecision {
        let width_m = sanitize_positive(req.domain_width_m, 1_000.0);
        let height_m = sanitize_positive(req.domain_height_m, 1_000.0);
        let max_span_m = width_m.max(height_m);
        let horizon_h = if req.forecast_horizon_h.is_finite() && req.forecast_horizon_h > 0.0 {
            req.forecast_horizon_h
        } else {
            24.0
        };
        let max_webgpu_cells = req.max_webgpu_cells.unwrap_or(DEFAULT_MAX_WEBGPU_CELLS);
        let max_server_cells = req.max_server_cells.unwrap_or(DEFAULT_MAX_SERVER_CELLS);
        let allow_prescribed_bed_events = req.allow_prescribed_bed_events.unwrap_or(false);
        let has_cuda = req.has_cuda.unwrap_or(false);

        let is_high_res_drainage = req.has_drainage_network
            && (req
                .target_dx_m
                .is_some_and(|dx| dx.is_finite() && dx > 0.0 && dx <= HIGH_RES_DRAINAGE_DX_M)
                || req
                    .active_cell_count
                    .is_some_and(|cells| cells > max_webgpu_cells));

        // Tier 1: L3 coupled engineering (prescribed breach or high-resolution drainage network).
        if req.has_prescribed_breach || is_high_res_drainage {
            return plan_l3(
                req,
                width_m,
                height_m,
                max_server_cells,
                has_cuda,
                allow_prescribed_bed_events,
            );
        }

        // Tier 2: L1 catchment hydrology (multi-day horizon across a catchment without 2D interventions).
        if horizon_h > LONG_HORIZON_HOURS
            && !req.has_local_interventions
            && max_span_m >= CATCHMENT_MIN_SPAN_M
        {
            return plan_l1(req, width_m, height_m, horizon_h, max_server_cells);
        }

        // Tier 3: L0 regional screening (very wide extent with no interventions and no fine-resolution requirement).
        let requests_fine_dx = req
            .target_dx_m
            .is_some_and(|dx| dx.is_finite() && dx > 0.0 && dx < 250.0);
        if max_span_m >= REGIONAL_SCREENING_MIN_SPAN_M
            && !req.has_local_interventions
            && !req.has_drainage_network
            && !req.has_prescribed_breach
            && !requests_fine_dx
        {
            return plan_l0(req, width_m, height_m, max_server_cells);
        }

        // Tier 4: L2 local 2D shallow-water hydraulics.
        plan_l2(
            req,
            width_m,
            height_m,
            max_webgpu_cells,
            max_server_cells,
            has_cuda,
        )
    }
}

fn sanitize_positive(value: f64, fallback: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn compute_grid_within_budget(
    width_m: f64,
    height_m: f64,
    target_dx_m: Option<f64>,
    max_cells: usize,
) -> (usize, usize, f64, bool) {
    let w = width_m.max(1.0);
    let h = height_m.max(1.0);
    let budget = max_cells.max(16);

    let (mut cols, mut rows) =
        if let Some(dx) = target_dx_m.filter(|d| d.is_finite() && *d > 0.0) {
            (
                (w / dx).ceil().max(4.0) as usize,
                (h / dx).ceil().max(4.0) as usize,
            )
        } else {
            let aspect = w / h;
            let c = ((budget as f64) * aspect).sqrt().floor().max(4.0) as usize;
            let r = ((budget as f64) / aspect).sqrt().floor().max(4.0) as usize;
            (c, r)
        };

    let mut clamped = false;
    if cols.saturating_mul(rows) > budget {
        clamped = true;
        let scale = ((budget as f64) / (cols as f64 * rows as f64)).sqrt();
        cols = ((cols as f64 * scale).floor() as usize).max(4);
        rows = ((rows as f64 * scale).floor() as usize).max(4);
        while cols.saturating_mul(rows) > budget && (cols > 4 || rows > 4) {
            if cols >= rows && cols > 4 {
                cols -= 1;
            } else if rows > 4 {
                rows -= 1;
            } else {
                break;
            }
        }
    }

    let effective_dx_m = (w / cols as f64).max(h / rows as f64);
    (cols, rows, effective_dx_m, clamped)
}

fn plan_l3(
    req: &ExecutionPlanRequest,
    width_m: f64,
    height_m: f64,
    max_server_cells: usize,
    has_cuda: bool,
    allow_prescribed_bed_events: bool,
) -> ExecutionPlanDecision {
    let mut warnings = Vec::new();
    let (recommended_backend, cell_budget, requires_async_job) = if has_cuda {
        let backend = if req.has_prescribed_breach {
            ComputeBackend::WorkstationCudaF64
        } else {
            ComputeBackend::WorkstationCudaF32
        };
        (backend, WORKSTATION_CUDA_MAX_CELLS, true)
    } else {
        warnings.push(
            "Workstation CUDA is unavailable; falling back to async server CPU F64 with clamped cell budget."
                .to_owned(),
        );
        (ComputeBackend::ServerCpuF64, max_server_cells.max(16), true)
    };

    let (cols, rows, effective_dx_m, clamped) =
        compute_grid_within_budget(width_m, height_m, req.target_dx_m, cell_budget);

    if clamped || req.active_cell_count.is_some_and(|c| c > cell_budget) {
        warnings.push(format!(
            "Requested L3 grid exceeded backend cell budget ({cell_budget}) and was clamped to {cols}x{rows} ({effective_dx_m:.1} m)."
        ));
    }
    if effective_dx_m > COARSE_CELL_WARNING_DX_M {
        warnings.push(format!(
            "Effective cell size {effective_dx_m:.1} m exceeds {COARSE_CELL_WARNING_DX_M:.0} m; coupled structures and breach hydraulics are under-resolved."
        ));
    }

    let mut allowed_interventions = vec![
        "raise_levee".to_owned(),
        "excavate_pond".to_owned(),
        "channel_cut".to_owned(),
        "drainage_upgrade".to_owned(),
    ];
    if allow_prescribed_bed_events {
        allowed_interventions.push("prescribed_breach".to_owned());
    } else if req.has_prescribed_breach {
        warnings.push(
            "Prescribed bed/breach events are disabled by server policy (allow_prescribed_bed_events = false)."
                .to_owned(),
        );
    }

    let rationale = if req.has_prescribed_breach {
        "Selected L3 engineering coupled tier for prescribed breach dynamics requiring high-precision momentum and structure coupling."
            .to_owned()
    } else {
        "Selected L3 engineering coupled tier for high-resolution surface-drainage network coupling."
            .to_owned()
    };

    ExecutionPlanDecision {
        fidelity_level: FidelityLevel::L3EngineeringCoupled,
        recommended_backend,
        recommended_cols: cols,
        recommended_rows: rows,
        effective_dx_m,
        requires_async_job,
        allowed_interventions,
        rationale,
        warnings,
    }
}

fn plan_l1(
    req: &ExecutionPlanRequest,
    width_m: f64,
    height_m: f64,
    horizon_h: f64,
    max_server_cells: usize,
) -> ExecutionPlanDecision {
    let budget = max_server_cells.max(16);
    let default_dx = req.target_dx_m.or(Some(500.0));
    let (cols, rows, effective_dx_m, clamped) =
        compute_grid_within_budget(width_m, height_m, default_dx, budget);

    let mut warnings = vec![
        "2D surface interventions (bunds, detention ponds) are not physically valid on 1D catchment routing or HAND projections."
            .to_owned(),
    ];
    if clamped {
        warnings.push(format!(
            "Catchment routing support grid clamped to {cols}x{rows} ({effective_dx_m:.1} m) within server cell budget ({budget})."
        ));
    }

    ExecutionPlanDecision {
        fidelity_level: FidelityLevel::L1CatchmentHydrology,
        recommended_backend: ComputeBackend::ServerCpuF64,
        recommended_cols: cols,
        recommended_rows: rows,
        effective_dx_m,
        requires_async_job: true,
        allowed_interventions: vec![
            "reservoir_release".to_owned(),
            "river_dredging".to_owned(),
            "catchment_land_cover".to_owned(),
            "storm_scale".to_owned(),
        ],
        rationale: format!(
            "Selected L1 catchment hydrology for a {horizon_h:.1} h multi-day horizon across a catchment-scale domain without local 2D surface interventions."
        ),
        warnings,
    }
}

fn plan_l0(
    req: &ExecutionPlanRequest,
    width_m: f64,
    height_m: f64,
    max_server_cells: usize,
) -> ExecutionPlanDecision {
    let budget = max_server_cells.max(16);
    let default_dx = req.target_dx_m.or(Some(1_000.0));
    let (cols, rows, effective_dx_m, _) =
        compute_grid_within_budget(width_m, height_m, default_dx, budget);

    ExecutionPlanDecision {
        fidelity_level: FidelityLevel::L0RegionalScreening,
        recommended_backend: ComputeBackend::ServerCpuF64,
        recommended_cols: cols,
        recommended_rows: rows,
        effective_dx_m,
        requires_async_job: false,
        allowed_interventions: Vec::new(),
        rationale: "Selected L0 regional screening using static HAND terrain-height projection (non-dynamic inundation estimate)."
            .to_owned(),
        warnings: vec![
            "HAND regional screening is a non-dynamic inundation estimate and does not resolve flood-wave momentum, storage attenuation, or local interventions."
                .to_owned(),
        ],
    }
}

fn plan_l2(
    req: &ExecutionPlanRequest,
    width_m: f64,
    height_m: f64,
    max_webgpu_cells: usize,
    max_server_cells: usize,
    has_cuda: bool,
) -> ExecutionPlanDecision {
    let mut warnings = Vec::new();

    let desired_cells = if let Some(active) = req.active_cell_count {
        active
    } else if let Some(dx) = req.target_dx_m.filter(|d| d.is_finite() && *d > 0.0) {
        let c = (width_m / dx).ceil().max(4.0) as usize;
        let r = (height_m / dx).ceil().max(4.0) as usize;
        c.saturating_mul(r)
    } else {
        max_webgpu_cells
    };

    let (recommended_backend, cell_budget, requires_async_job) =
        if has_cuda && desired_cells > max_webgpu_cells {
            (
                ComputeBackend::WorkstationCudaF32,
                WORKSTATION_CUDA_MAX_CELLS,
                true,
            )
        } else if req.has_webgpu && max_webgpu_cells > 0 {
            (ComputeBackend::WebGpuF32, max_webgpu_cells, false)
        } else if max_server_cells > 0 {
            warnings.push(
                "Browser WebGPU is unavailable; falling back to server CPU F64 within max_server_cells budget."
                    .to_owned(),
            );
            (ComputeBackend::ServerCpuF64, max_server_cells, false)
        } else {
            warnings.push(
                "Browser WebGPU and server CPU budgets are unavailable; falling back to WASM CPU F32."
                    .to_owned(),
            );
            (ComputeBackend::WasmCpuF32, DEFAULT_WASM_CPU_CELLS, false)
        };

    let (cols, rows, effective_dx_m, clamped) =
        compute_grid_within_budget(width_m, height_m, req.target_dx_m, cell_budget);

    if clamped || req.active_cell_count.is_some_and(|c| c > cell_budget) {
        warnings.push(format!(
            "Grid clamped to {cols}x{rows} ({effective_dx_m:.1} m) to stay within the {cell_budget}-cell hardware budget."
        ));
    }

    if effective_dx_m > COARSE_CELL_WARNING_DX_M {
        warnings.push(format!(
            "Effective cell size {effective_dx_m:.1} m exceeds {COARSE_CELL_WARNING_DX_M:.0} m; urban drainage channels and thin bunds are under-resolved."
        ));
    }

    let mut allowed_interventions = vec![
        "raise_levee".to_owned(),
        "excavate_pond".to_owned(),
        "channel_cut".to_owned(),
    ];
    if req.has_drainage_network {
        allowed_interventions.push("drainage_upgrade".to_owned());
    }

    ExecutionPlanDecision {
        fidelity_level: FidelityLevel::L2LocalHydraulic2d,
        recommended_backend,
        recommended_cols: cols,
        recommended_rows: rows,
        effective_dx_m,
        requires_async_job,
        allowed_interventions,
        rationale: format!(
            "Selected L2 local 2D shallow-water hydraulics on {cols}x{rows} grid ({effective_dx_m:.1} m cell size)."
        ),
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_l0_regional_screening_with_non_dynamic_hand_warning() {
        let req = ExecutionPlanRequest {
            domain_width_m: 150_000.0,
            domain_height_m: 120_000.0,
            forecast_horizon_h: 24.0,
            has_local_interventions: false,
            has_drainage_network: false,
            has_prescribed_breach: false,
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L0RegionalScreening);
        assert!(decision.allowed_interventions.is_empty());
        assert!(!decision.requires_async_job);
        assert!(
            decision
                .warnings
                .iter()
                .any(|w| w.contains("HAND") && w.contains("non-dynamic")),
            "expected explicit HAND non-dynamic warning, got: {:?}",
            decision.warnings
        );
    }

    #[test]
    fn plans_l1_catchment_hydrology_for_multi_day_catchment() {
        let req = ExecutionPlanRequest {
            domain_width_m: 45_000.0,
            domain_height_m: 30_000.0,
            forecast_horizon_h: 72.0,
            has_local_interventions: false,
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L1CatchmentHydrology);
        assert_eq!(decision.recommended_backend, ComputeBackend::ServerCpuF64);
        assert!(decision.requires_async_job);
        assert!(
            decision
                .allowed_interventions
                .iter()
                .any(|i| i == "reservoir_release")
        );
        assert!(
            !decision
                .allowed_interventions
                .iter()
                .any(|i| i == "raise_levee")
        );
        assert!(
            decision
                .warnings
                .iter()
                .any(|w| w.contains("2D surface interventions") && w.contains("not physically valid")),
            "expected 2D intervention invalidity warning, got: {:?}",
            decision.warnings
        );
    }

    #[test]
    fn plans_l2_local_hydraulic_2d_for_urban_domain() {
        let req = ExecutionPlanRequest {
            domain_width_m: 2_000.0,
            domain_height_m: 2_000.0,
            target_dx_m: Some(10.0),
            forecast_horizon_h: 12.0,
            has_local_interventions: true,
            has_webgpu: true,
            max_webgpu_cells: Some(65_536),
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L2LocalHydraulic2d);
        assert_eq!(decision.recommended_backend, ComputeBackend::WebGpuF32);
        assert_eq!(decision.recommended_cols, 200);
        assert_eq!(decision.recommended_rows, 200);
        assert!((decision.effective_dx_m - 10.0).abs() < 1e-6);
        assert!(!decision.requires_async_job);
        assert!(decision.warnings.is_empty());
        assert!(
            decision
                .allowed_interventions
                .iter()
                .any(|i| i == "raise_levee")
        );
    }

    #[test]
    fn plans_l3_engineering_coupled_for_breach_and_high_res_drainage() {
        let breach_cuda = ExecutionPlanRequest {
            domain_width_m: 3_000.0,
            domain_height_m: 3_000.0,
            target_dx_m: Some(10.0),
            has_prescribed_breach: true,
            has_cuda: Some(true),
            allow_prescribed_bed_events: Some(true),
            ..ExecutionPlanRequest::default()
        };
        let d_cuda = ExecutionPlanner::plan(&breach_cuda);
        assert_eq!(d_cuda.fidelity_level, FidelityLevel::L3EngineeringCoupled);
        assert_eq!(d_cuda.recommended_backend, ComputeBackend::WorkstationCudaF64);
        assert!(
            d_cuda
                .allowed_interventions
                .iter()
                .any(|i| i == "prescribed_breach")
        );

        let drainage_no_cuda = ExecutionPlanRequest {
            domain_width_m: 2_000.0,
            domain_height_m: 2_000.0,
            target_dx_m: Some(5.0),
            has_drainage_network: true,
            has_cuda: Some(false),
            max_server_cells: Some(16_384),
            ..ExecutionPlanRequest::default()
        };
        let d_cpu = ExecutionPlanner::plan(&drainage_no_cuda);
        assert_eq!(d_cpu.fidelity_level, FidelityLevel::L3EngineeringCoupled);
        assert_eq!(d_cpu.recommended_backend, ComputeBackend::ServerCpuF64);
        assert!(d_cpu.requires_async_job);
        assert!(
            d_cpu.warnings.iter().any(|w| w.contains("CUDA is unavailable")),
            "expected CUDA fallback warning, got: {:?}",
            d_cpu.warnings
        );
    }

    #[test]
    fn warns_when_15km_at_256x256_exceeds_50m_cell_size() {
        let req = ExecutionPlanRequest {
            domain_width_m: 15_000.0,
            domain_height_m: 15_000.0,
            target_dx_m: None,
            has_local_interventions: true,
            has_webgpu: true,
            max_webgpu_cells: Some(65_536),
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L2LocalHydraulic2d);
        assert_eq!(decision.recommended_backend, ComputeBackend::WebGpuF32);
        assert_eq!(decision.recommended_cols, 256);
        assert_eq!(decision.recommended_rows, 256);
        assert!((decision.effective_dx_m - (15_000.0 / 256.0)).abs() < 1e-6);
        assert!(decision.effective_dx_m > 50.0);
        assert!(
            decision
                .warnings
                .iter()
                .any(|w| w.contains("58.6 m") && w.contains("exceeds 50 m")),
            "expected coarse-cell warning for 58.6 m > 50 m, got: {:?}",
            decision.warnings
        );
    }

    #[test]
    fn clamps_grid_on_hardware_fallback_without_webgpu_or_cuda() {
        let req = ExecutionPlanRequest {
            domain_width_m: 4_000.0,
            domain_height_m: 4_000.0,
            target_dx_m: Some(10.0),
            has_local_interventions: true,
            has_webgpu: false,
            has_cuda: Some(false),
            max_webgpu_cells: Some(65_536),
            max_server_cells: Some(16_384),
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L2LocalHydraulic2d);
        assert_eq!(decision.recommended_backend, ComputeBackend::ServerCpuF64);
        assert!(decision.recommended_cols * decision.recommended_rows <= 16_384);
        assert_eq!(decision.recommended_cols, 128);
        assert_eq!(decision.recommended_rows, 128);
        assert!(
            decision.warnings.iter().any(|w| w.contains("clamped")),
            "expected hardware clamping warning, got: {:?}",
            decision.warnings
        );
    }

    #[test]
    fn wide_domain_with_local_interventions_is_not_forced_to_l0() {
        let req = ExecutionPlanRequest {
            domain_width_m: 120_000.0,
            domain_height_m: 120_000.0,
            forecast_horizon_h: 24.0,
            has_local_interventions: true,
            has_webgpu: true,
            max_webgpu_cells: Some(65_536),
            ..ExecutionPlanRequest::default()
        };
        let decision = ExecutionPlanner::plan(&req);
        assert_eq!(decision.fidelity_level, FidelityLevel::L2LocalHydraulic2d);
        assert!(decision.effective_dx_m > 50.0);
        assert!(!decision.warnings.is_empty());
    }
}
